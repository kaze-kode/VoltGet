# Migration: reading data from other builds

Implementation: `read_store`, `load_state` and `StateStore::save` in
`crates/voltget-app-api/src/lib.rs`; `recovery.rs` (reading part by part,
unknown fields); `CONTRACT_VERSION` in `dto.rs`; `load_rollup` in
`vault.rs`; `open_segment` in `journal.rs`.

VoltGet never refuses to start because of its data, and never loses data
without keeping a copy of it. A store written by an older build, a newer
one, or damaged on disk is read as far as it can be; whatever could not be
read is named in a report, and the file as it was is kept beside the store
before VoltGet writes over it.

## The contract version

The job store carries `contract_version`; this build writes **3**
(`CONTRACT_VERSION`). The rule it is written under: **removing a field or
changing its meaning bumps the version; adding a field does not.**

| Version | Change |
|---|---|
| 1 | The first |
| 2 | `max_concurrent_downloads` removed from the settings |
| 3 | Volt Boost's `auto`/`off` became acceleration's `automatic`/`single_connection`; the metered-network policy added |

A store without the field is read as version 1. Older stores still load
and are written back at version 3. One meaning is carried across
explicitly: a store whose adapter defaults had `exclude_metered` set gets
the metered policy `Never` (`load_state`).

## Additive fields

Everything added since, Stage B included, is an optional field with a
default (`#[serde(default)]`): a store from before it is a store with the
field absent, and it reads as empty or as the default. Nothing is converted
and the contract does not change.

## How a store is read

`read_store` parses the file as JSON first, then part by part:

| Part | How | If it cannot be read |
|---|---|---|
| The whole file | JSON object | VoltGet starts empty (below) |
| Each download | `recovery::record` | The failing field is repaired or left out; the record is set aside only if it still cannot be read |
| Settings | `recovery::lenient`, one top-level field at a time | That field takes its default; the rest are kept |
| Queues, schedule, categories, quotas, watches, rules, tag list and filters | `recovery::lenient` | As settings |
| Saved site logins | As a whole | The list is empty, with a note |
| Sealed proxy password, debrid token | As strings | Absent |

**Repairing a download** (`recovery::record`): the failure is located with
`serde_path_to_error`. A field with a listed repair is replaced; the only
one is `state`, which becomes `paused` (a state from a newer build reads as
a download the user can resume or remove, never one that starts by itself
or claims to be finished). Any other failing field is removed, which
succeeds when the field is optional. A failing **entry in a list** is
removed on its own: one bad retry record costs that record, not the
download (commit `da050a1`; before it, the whole download was set aside).
A download that still fails, because a field it cannot do without is
unreadable, is set aside: counted in `unreadable_downloads`, named in the
notes, and kept in the copy of the store. Its id stays taken: the next id
is past every id in the file, readable or not.

**After reading** (`load_state`), nothing is trusted as found: a download
recorded as active is Paused (its progress is on disk); queues are repaired
against the downloads that exist, and the schedule, quotas and watches
against the queues; a download whose category no longer exists gets one
from its name; speed limits, the connection cap and the proxy are validated;
an extraction or scan that was running is recovered, not restarted.

## Fields from a newer build

`recovery::field_names` asks each type's `Deserialize` for the fields it
reads; `recovery::unknown_fields` returns the members of the raw JSON that
are not among them. They are kept for three places: the top level of the
store, the settings, and each download's record. `StateStore::save` writes
them back unchanged (`recovery::restore_unknown`), never over a member this
build wrote, so running an older build in between does not erase what a
newer one added.

They are kept only from a store **at the same contract or newer**. In an
older store an unknown field is one this build removed on purpose (such as
`max_concurrent_downloads`), and it is let go.

Not kept: unknown fields nested deeper (inside a download's request, a
queue, a rule). Serde ignores them and the next save drops them.

## When the store cannot be read, or is newer

| Situation | What happens | Copy kept as |
|---|---|---|
| Not JSON, or not an object | Loaded from the previous save when that reads (`restored_from_previous_save`); otherwise VoltGet starts with an empty list (`unreadable_store`) | `voltget-jobs.json.unreadable-<unix time>.bak`, byte for byte |
| Written by a newer contract | Read as far as understood; `newer_contract`; unknown fields kept and written back | `voltget-jobs.json.from-contract-<N>-<unix time>.bak` |
| A download that does not read | Taken from the previous save when it has it readable (`restored_from_previous_save`); otherwise set aside (`unreadable_downloads`) | `voltget-jobs.json.recovered-<unix time>.bak` |
| Anything repaired, left out or set aside | The rest loads; `notes` | `voltget-jobs.json.recovered-<unix time>.bak` |

**The previous save** (ENG-066). Every save keeps the store it replaces as
`voltget-jobs.json.bak`: a second name for the same file (a hard link; a copy
on a volume without them), taken just before the new store is renamed into
place, so the store itself is never missing. It is read only when something
in the store does not, and it is one save behind, so a download restored
from it may show slightly older progress; the engine's own resume record
decides what is on disk. A store that is *missing* is not brought back from
it: that is a first start, or a store the user removed. A record removed
from the list (a deleted download) stays in `.bak` until the next save. At
start, a save's temp file a crash left (`voltget-jobs.json.<pid>.<n>.tmp`)
is removed once it is a minute old.

In every case the Core then writes the store once in this build's form, so
the next start reads it cleanly and makes no second copy. A newer store is
written back at contract 3 with its unknown fields in it, which is why it is
copied aside only once. The report (`store_recovery`) is shown once, as a
toast in the main window, with one of four sentences (unreadable, set
aside, newer, repaired); the detail is in the notes and the log.

## Data an older VoltGet wrote: a copy before migrating

A store an older contract wrote (1 or 2), and secrets sealed before V1.0
(one protection for every purpose; every build before 2026-10-12, the 0.x
setups among them), are migrated at the first start: the store is written
at contract 3, the secrets sealed again for their own purpose (LEAK-D5),
`cloud-secrets.json` included. Before that first write, the file as the
older build left it is kept beside it, byte for byte and synced
(`keep_pre_migration_copy`, Program 07 MIG-1):

| Migrated | Copy kept as |
|---|---|
| Store from an older contract | `voltget-jobs.json.before-migration-contract-<N>-<unix time>.bak` |
| Store with secrets sealed before V1.0 | `voltget-jobs.json.before-migration-sealed-before-1.0-<unix time>.bak` |
| Cloud credentials sealed before V1.0 | `cloud-secrets.json.before-migration-sealed-before-1.0-<unix time>.bak` |

One copy per kind: a start that finds one already there (an earlier start
was stopped after the copy and before the write) keeps that one, and a store
that is also damaged has the repair's copy (above) instead. It is an upgrade,
not a repair, so no notice is shown. The download data (staging, resume
records, the partial files) is never part of a migration and is not touched.

**Going back to an older build** is not supported in place: an older build
cannot open secrets sealed for a purpose. To go back, put the
`before-migration` copies in place of `voltget-jobs.json` and
`cloud-secrets.json` (VoltGet closed) before starting the older build;
anything changed since the upgrade is in the newer store only.

The job store and `cloud-secrets.json` are both written to a temporary file,
synced and renamed (MIG-2: the cloud file was not synced before), so a
crash mid-write leaves the previous file.

What proves it: `secret_migration_tests` in `lib.rs` (the sealed-before-V1.0
store and cloud file, their copies byte for byte and readable by the older
protection; an older contract, an interrupted start with a torn temp file, an
older and damaged store) and
`a_store_from_an_older_contract_keeps_its_partial_download_and_a_copy_to_go_back_to`
in `tests/migration.rs` (a paused partial download's files byte-identical
across the migration, resumed to the right SHA-256; the copy put back loads).

## Stage B: the Vault

Stage B (rules, tags, search, sources, checksums, history, the journal and
the analytics) added fields and files and changed none:

| Where | Added |
|---|---|
| A download's record | `tags`, `sources`, `started_at_unix`, `history`, `retries`, `rules_applied`, `checksum` |
| The store | `rules`, `organization` |
| The settings | `journal`, `local_api_disabled`, `providers_enabled` |
| New files | `journal/events-YYYYMMDD.jsonl`, `voltget-analytics.json` |

A store from before Stage B has every one of these absent and loads with
nothing to repair: no tags, rules or tag list, a download whose only source
is its address, the default journal retention. The journal and the
analytics **start empty**; nothing is reconstructed from the records, so
earlier history is not in Insights.

Damage to the new files is contained the same way:

* **Analytics** that do not read are copied to
  `voltget-analytics.json.unreadable-<unix time>.bak` and a new roll-up is
  started (commit `3e8a4a6`; before it, the damaged file was replaced
  without a copy). Rows whose day is not a date are dropped.
* **The journal**: a line that does not parse is skipped. A last line cut
  short is ended with a newline before the next event is appended, so that
  event is not lost inside it (commit `120c247`). Lines are read as bytes
  and turned into text leniently, so a line torn inside a character costs
  only that line: not the rest of the file, and not the numbering (which
  would otherwise start again at 1).

What `tests/migration.rs` proves (B18):

* `a_store_from_before_the_vault_keeps_everything_and_gains_the_vault`
  builds a real library with this build: a download completed from a local
  origin, one paused half way with its bytes on disk, one waiting, a queue,
  a category, a quota and a watch. It then takes every Vault field out of
  every record, the store and the settings, and deletes the journal and the
  analytics: what a build before Stage B wrote. On start, nothing is
  reported as unreadable and no copy is made; all three downloads are there
  in their states, the paused one with the same byte count, and the queue,
  category, quota and watch are there. The Vault is empty and works:
  no tags or rules, zero analytics, an empty journal; search finds the
  paused download, advice says Paused, a rule can be added. The paused
  download resumes and finishes with the right SHA-256, and its completion
  reaches the history, the journal and the analytics. A tag and the rule
  survive one more restart.
* `damaged_vault_state_is_left_out_and_never_costs_a_download` damages
  each Vault part differently: tags that are a number, history that is a
  string and a checksum with an unknown algorithm on one download; sources
  that are not a list and a retry with a bad time on the other; rules,
  tag list and journal retention of the wrong type; a journal segment with
  a good line, a line that is not JSON, a second good line and a torn last
  line; an analytics file cut in half; a provider whose manifest does not
  read. On start the repairs are reported, a copy of the store is kept, and
  **both downloads load**: the first without tags, history and checksum,
  the second keeping its tag, with its unreadable retry gone (what is left
  of its damaged sources is not checked). Rules and tag
  list are empty. The journal returns the two good events; the analytics
  are empty and the damaged file is kept byte for byte; the broken provider
  is listed as broken and the built-in one is still there. VoltGet carries
  on: a new download's journal event is numbered after the old ones, and
  the next save writes a clean store with the new tag in it.

The store tests in `tests/core_api.rs`:

* `the_contract_is_version_three_and_still_reads_a_version_one_store`: a
  real store relabelled as version 1, with `max_concurrent_downloads` put
  back, loads with its download; the Core reports contract 3, and the store
  is written back at 3 without the removed field.
* `a_store_from_a_newer_contract_is_read_as_far_as_understood_and_kept`:
  a store marked contract 4 with an unknown top-level section and an
  unknown field on one download loses no download, reports the newer
  contract, keeps a copy holding the section, and after a settings change
  and shutdown the saved store still has the section and the download's
  field, holds the change, and says contract 3.
* `a_store_that_is_not_json_at_all_is_kept_and_voltget_starts_empty`:
  bytes that are not JSON give an empty list, `unreadable_store`, and a
  copy identical to the file.

Beside them: an unknown state reads as Paused and a second start makes no
second copy; one unreadable download is set aside, the other and the
settings load, and its id is not reused; an unknown setting takes its
default and keeps the others; a setting added by a later build survives a
save. Unit tests in `recovery.rs` cover repair, leaving out, a required
field failing the record, one bad list entry, settings, and finding and
putting back unknown fields.

## An earlier product name

There is nothing to migrate from. No build under an earlier name was ever
published, so the one-time move of its app-data folder, job store, sealed
secrets, resume manifests and browser registrations was removed rather than
kept as dead compatibility code. Secrets are sealed and opened with
VoltGet's entropies only (`secret.rs`): one per purpose since V1.0, and the
one entropy earlier VoltGet builds sealed everything with, read and sealed
again for the purpose of the field it is found in (see BACKUP.md).

## Limits

* Unknown fields are kept at three levels only (above).
* The journal and the analytics are not rebuilt from older data.
* A store read part by part is written back in this build's form; the
  only record of what was dropped is the copy and the notes.
* Secrets sealed on another Windows account or another computer cannot be
  migrated.
