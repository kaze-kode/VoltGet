# Persistence, and why it is still a JSON document

The A+B program's B1.1 asked for a decision from evidence: keep the job
store, or move to an embedded database (SQLite with WAL) only if the store
is demonstrably insufficient. This is that decision, the measurements it
rests on, and what the store is now.

## What is on disk

| File (under the state folder) | What | Written |
|---|---|---|
| `voltget-jobs.json` | The Vault: every download, settings, queues, schedule, categories, quotas, watches, rules, tags and saved filters; sealed secrets | whole, on every change |
| `voltget-analytics.json` | The analytics roll-up, one row per day | when a download finishes, fails or is cancelled |
| `journal/events-YYYYMMDD.jsonl` | The event journal, append-only | by its own task, batched |
| `local-api.token` | The local API's token | once |
| `downloads/<id>/resume.json` (and `resume.bak`) | Committed byte ranges of a download in progress | on durable checkpoints: `fsync` of the data, then the manifest |
| `downloads/<id>/written.json` | Ranges written since the last checkpoint, for this boot of Windows | up to ten times a second while at least 1 MiB more has been written; no `fsync` |
| `staging/<id>.part` | The payload of an unfinished download whose destination is on this volume (others stage on their own volume) | by the engine, as it downloads |
| `staging-roots.json` | The staging folders this data folder has used on other volumes, for clean-up | when one is first used |
| `torrents/<key>.torrent` | Each torrent's metadata, kept so a magnet is resolved once: a cleaned copy, without tracker or web seed addresses that may carry a secret (`TORRENT.md`) | when the metadata is first known |
| `torrent/lt/<key>.resume` (and `.meta.json`) | libtorrent's resume data, without any tracker or web seed address | on pause, completion, shutdown and every few minutes |

No file here holds a secret in plain text: cookies, logins, `Authorization`
values, custom headers and torrent addresses that may carry a secret (tracker
passkeys, signed web seeds) are in the job store only sealed with DPAPI for
the current Windows user (`HTTP-AUTH.md`, `TORRENT.md`).

The resume manifests are the engine's; `PARTIAL-FILES.md` says where each
download's data is staged, when each file is written and what a crash costs.
Downloads started by earlier builds kept these files beside the destination
and are moved here at start.

## How the job store is written

* **Atomically:** a temporary file, flushed to disk, renamed over the old
  one. A crash leaves the old store or the new one, never half of one.
* **Read part by part** (`recovery`): a damaged record costs itself, not the
  store; an unreadable store is copied aside before anything replaces it;
  fields written by a newer VoltGet are kept and written back.
* **Serialised:** one write at a time, the snapshot taken inside the lock,
  so a slow write holding an old snapshot can never land after a newer one.
* **Coalesced** (B1.1): every caller changes the state first and saves
  after, so a write whose snapshot was taken after a caller's change already
  holds it. A caller whose change a finished write covers returns at once.
  Twenty changes at once are two or three writes, not twenty, and every one
  of them is on disk when its call returns (`a_burst_of_changes_is_all_on_disk_although_saves_coalesce`).
* **Compact, serialised once:** the store is for VoltGet, not for reading;
  indentation cost a third of its size. Fields from a newer build are merged
  through a JSON value only when there are some.

## The measurements

`cargo test --release -p voltget-app-api --test scale -- --ignored --nocapture --test-threads=1`:
10,000 downloads, nine in ten finished history with hash, size, times and
adapter, created through the Core's batch path and then aged on disk.
Release build, Windows 11, NVMe SSD.

| | Before B1.1 | After |
|---|---|---|
| Store size | 17.5 MiB | 12.0 MiB |
| Start (read, repair, restore every record) | 439 ms | 454 ms |
| Full snapshot (what the desktop reads) | 8 ms | 8 ms |
| One save | 220 ms | **60 ms** |
| Twenty changes at once, all on disk | about 4.4 s (twenty writes) | **181 ms** |
| Memory for the loaded library | +23 MiB | +24 MiB |

## The decision: keep the document store

Against each need the program named:

| Need | The document store | Verdict |
|---|---|---|
| Indexing, search | The library is in memory; a search over 10,000 records is a scan measured in milliseconds (`PERFORMANCE.md`, B17) | enough |
| History | Outcomes live in the records and in the roll-up, which outlives them; the full story is in the journal while retention keeps it | enough |
| Analytics | The daily roll-up is a few kilobytes a day, kept for ten years | enough |
| Atomic multi-entity updates | Every write is the whole state, atomically: stronger than row-level transactions for this size | enough |
| Migration | Additive fields with defaults (contract 3 does not change for them), unknown fields kept, damaged parts repaired; tested from pre-Stage B stores (`MIGRATION.md`) | enough |
| Corruption recovery | Part-by-part reading, copies aside, atomic writes | enough |
| Scale | 10,000 downloads: 0.45 s to start, 60 ms a write. Linear; 50,000 would be about 2.3 s and 0.3 s | enough for the realistic range |
| Concurrency | One process owns the store; writes serialised and coalesced | enough |

SQLite would add a migration nobody needs, a second format to recover from,
and a native dependency, for no measured gain in this range. The two kinds
of data that do not fit one document — the unbounded, append-only journal
and the per-day roll-up — are in files of their own. If a library ever grows
past what these numbers allow, the store's single-writer design moves to a
database without changing anything above it; that is a change for then,
with numbers.

## Recovery strategy, in one place

| Situation | What happens |
|---|---|
| A crash mid-write | The old store is intact (atomic rename) |
| A crash between a completion and what follows it | The record says Completed with `post_pending`, written in the same update. The next start runs what follows a completion (scan, archive detection, extraction, planned exports) once, skipping each step that already happened: a scan that exists, an archive already known, an export already made. Until it has run, nothing of that download, or of an archive it is a volume of, is deleted. Records from before the field have none and are not run again (MP3 Phase L, IR-3; `tests/scan.rs`, `tests/cloud_export.rs`) |
| A damaged record | That record is repaired or left out; the rest loads; a copy of the store is kept aside |
| An unreadable store | Copied aside, VoltGet starts empty and says so |
| A store from a newer VoltGet | Read as far as understood; its unknown fields kept and written back; copied aside once |
| A restore | Staged, validated, applied at the next start after the current store (and the analytics, when the backup has some) are copied aside (`BACKUP.md`) |
| A damaged journal line or segment | That line is skipped, also one torn inside a character; a segment that cannot be read at all is skipped |
| A damaged analytics file | Rows with a malformed day are dropped; the rest kept |
