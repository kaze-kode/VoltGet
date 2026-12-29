# Observability: the journal and the log

Implementation: `crates/voltget-app-api/src/journal.rs` (the event
journal), the observer in `vault.rs` and the other `journal.record` calls in
`lib.rs` and `scan_job.rs` (what is recorded), `logfile.rs` (the log file),
set up in `apps/desktop/src-tauri/src/lib.rs` (`run` and `setup`).

VoltGet keeps two records of what happened, both on this computer only:

| | The journal | The log |
|---|---|---|
| For | The user: what happened to downloads | Diagnosis: what the program did |
| Where | `state/journal/events-YYYYMMDD.jsonl` | `logs/voltget-YYYYMMDD.log` |
| Format | One `JournalEvent` per line | One JSON object per line |
| Days | UTC | UTC |
| Kept | 90 days and 64 MiB by default, set in Options | 14 days and 50 MiB; one day's file at most 25 MiB |
| Read by | Insights, the local API, the CLI | People |

Neither is sent anywhere, and nothing else is: see *No telemetry* below.

## The journal

### What an event holds

```json
{"seq":1042,"at_ms":1758792000123,"download":17,"kind":"failed","code":"http_not_found","detail":"https://cdn.example.com/… said 404"}
```

* `seq`: one sequence for the whole journal, strictly increasing,
  assigned by the writer in the order events are written. At open the
  writer carries on from the last event it can read in the newest segment
  that has one, so a restart continues the sequence.
* `at_ms`: when it was recorded (Unix milliseconds); its UTC date decides
  the segment.
* `download`: the download's id, when the event is about one.
* `code`: a stable error or reason code, at most 64 characters.
* `detail`: a short explanation, with every URL cut to its host by
  `voltget_core::redact::urls` (user name, password, path and query gone,
  `/…` in their place), control characters removed and cut to 300
  characters (`DETAIL_MAX`, then `…`).

No event carries a password, a cookie, a token, a header value or a full
address. For a download sent from a private browser window, `failed`,
`verification_failed` and `source_changed` carry no detail at all, so the
journal does not name the site.

### The kinds

`EventKind` names 24 kinds. These are recorded today:

| Kind | Recorded when |
|---|---|
| `created` | A download is added |
| `started`, `resumed` | A run begins (probing or downloading), after nothing or after Paused |
| `paused`, `cancelled` | The state changes to it |
| `retry_scheduled` | A failure becomes a wait for a retry |
| `verification_started`, `verification_failed` | A checksum is checked; the file does not match |
| `completed`, `failed` | The download ends; `failed` with its error code and message |
| `removed` | The record is removed |
| `source_changed` | The download moves to another source, by the user or by failover |
| `scan_state_changed` | The malware scan's state changes |
| `extraction_started`, `extraction_completed`, `extraction_failed` | An archive is extracted |
| `rule_applied` | Rules set something at creation; the detail names them, each name once |
| `provider_used` | A URL provider resolved the address |
| `dropped` | Events were lost (below) |

`waiting`, `retry_started`, `network_changed`, `quota_blocked` and
`schedule_blocked` exist in the enum, but nothing records them yet (and
the Insights filter leaves them out): a download held by a quota or the
schedule is not in the journal.

### Written without blocking a download

Recording is a `try_send` on a bounded channel of 8,192 messages; a task of
its own writes batches of up to 1,024 events. If the channel is full the
event is counted, not waited for, and the next event written is preceded by
a `dropped` event saying how many were lost. The count since start is in
`journal_stats().dropped`. The state-change observer can itself fall
behind the Core's broadcast channel (1,024 events); what it missed is
recorded as a `dropped` event too.

A segment is opened for appending. If its last line was cut short
(VoltGet stopped while writing it), a newline is written first so the next
event starts a line of its own (commit `120c247`; before, the first event
after a torn line was lost with it). A line that does not parse is skipped
when reading; the rest of the segment is kept.

Lines are read as bytes and turned into text leniently (invalid UTF-8
becomes a replacement character), both in `query` and in `last_seq`. So a
line torn inside a multi-byte character (`…` in a redacted detail, a
non-Latin file name) costs only itself: the rest of the segment is read,
and the sequence carries on after the last event that parses. A segment
that cannot be read at all is skipped and the next older one is tried.

`flush()` waits until everything recorded so far is on disk; queries,
shutdown and the tests use it.

### Retention

`Retention { max_days, max_bytes }`, default 90 days and 64 MiB, set in
Options, Data and backup, *History kept*, and stored with the settings.
Validated to 1 to 3,650 days and 1 MiB to 4 GiB. Enforced:

1. segments whose day is older than `max_days` go;
2. then the oldest segments while the total is over `max_bytes`;
3. today's segment is never removed, whatever its size.

It runs when the journal opens, whenever a new day's segment is opened,
and at once when the retention changes (commit `120c247`: a shorter
retention used to wait for the next day's segment). A segment is removed
whole, so `max_bytes` is met to the nearest segment. The analytics
roll-up is not affected by it (`ANALYTICS.md`).

### Queries

`journal(JournalQuery { download, since_ms, kinds, limit })` returns
events newest first: at most `limit` (default 200, never above 5,000),
optionally of one download, since a time and of some kinds. Segments are
read newest first and reading stops once the limit is reached or a segment
is older than `since_ms`. For one download each line is first tested as
text for `"download":<id>,` and only matching lines are parsed.

`journal_stats()`: segments, bytes, the oldest day kept, events dropped
since start.

Read by the Insights window (the **Journal** tab: the 300 newest events,
filtered by kind; the **Dashboard**'s five newest failures and its
*Completed today*, the `completed` events since local midnight, at most
5,000; the **Security** tab's scan, checksum and extraction failures), by
the local API's `journal` method and `voltget-cli journal [<id>] [--limit
N]`, and by Options (its size).

## The log

Everything the program logs through `tracing` goes to two places, set up
in `run()` in the shell's `lib.rs`: the console (a debug build; a release
build has no console) and the log file. The level comes from `VOLTGET_LOG`
(an `EnvFilter`), default `info`.

Each line of the file:

```json
{"ts":"2026-09-25T10:31:02.114Z","level":"WARN","subsystem":"voltget_app_api","message":"...","fields":{"id":"17","attempt":3}}
```

* **Redacted before it is written:** every string field, and the
  message, has every URL cut to its host (`redact::urls`); a field whose
  name contains `cookie`, `authorization`, `password`, `passwd`, `token`,
  `secret` or `credential` is replaced by `[redacted]`. The console layer is
  not redacted.
* **Files:** `logs/voltget-YYYYMMDD.log` (UTC day) in the app's data
  folder. Nothing is written until setup knows that folder; events before it
  are not in the file.
* **Pruned** when the folder is set at start and when a new day's file is
  opened: files older than 14 days go, then the oldest while the folder is
  over 50 MiB (`MAX_BYTES`). Today's file is never removed. Only files named
  `voltget-<8 digits>.log` are touched.
* Every line is flushed as it is written.
* **One day's file is capped** at 25 MiB (`MAX_DAY_BYTES`, half of
  `MAX_BYTES`), counted from the file's size when it was opened. The line
  that would reach the cap is replaced by one warning line (*the log file
  is full for today; nothing more is written until tomorrow*), and nothing
  more is written to the file that UTC day.

Limits: the folder bound is checked only at those two moments, so during
a day the folder can hold up to 50 MiB of earlier files plus today's 25
MiB. The 14 days are fixed by the shell (`set_dir(..., 14)`); there is no
setting for them. A field whose name does not say it is secret is redacted
only for URLs.

## No telemetry

Nothing in VoltGet sends the journal, the log or the analytics anywhere,
and there is no other reporting: no crate in the workspace or the shell is
a telemetry client, and the renderer's content security policy allows
connections only to the app itself. To share a problem, a user sends a
log file or a journal segment by hand; both are already redacted.

## Performance

Measured in the B17 scale test, release build:
`cargo test --release -p voltget-app-api --test scale the_vault_at_ten_thousand_downloads -- --ignored --nocapture --test-threads=1`.
A journal of 480,000 events, 34.4 MiB over 60 daily segments:

| Operation | Time |
|---|---|
| Newest 200 events | 3.0 ms |
| One download's events, across all segments | 57.8 ms |
| `journal_stats` | 0.2 ms |
| Retention from 60 days to 7, until the writer had pruned | 76.2 ms |

## Tests

Unit (`journal.rs`): events come back newest first, filtered by download
and kind, with URLs cut to the host; the sequence carries on across a
restart; old and oversized segments go but not today's; a shorter retention
drops old segments at once; an event after a torn last line is kept; a
line torn inside a character costs only itself and the numbering carries
on; a damaged line costs only itself; a long detail is cut. `logfile.rs`: lines
are JSON with no secret and no full address, nothing is written before the
folder is set; old logs go and unrelated files stay (the day cap has no
test). Integration
(`tests/vault.rs`): a finished download's events run from `created` to
`completed` in strictly decreasing `seq`, and `removed` comes after them
following a restart. `tests/migration.rs`: a journal with a damaged line
and a torn last line keeps its good events and numbers the next one after
them.
