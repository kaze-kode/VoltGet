# Analytics

Implementation: `crates/voltget-app-api/src/analytics.rs` (the roll-up, its
rows and the summary), the observer, `load_rollup`, `flush_rollup` and
`analytics` in `vault.rs`; the Insights window in
`apps/desktop/src/renderer/src/windows/InsightsWindow.tsx`.

Analytics answer "what was downloaded, how did it go, where did the time
go" from two sources:

| Source | What it is | Kept |
|---|---|---|
| The **roll-up** (`state/voltget-analytics.json`) | One row per UTC day, changed when a download ends | Up to 3,650 day rows (`MAX_DAYS`), whatever the journal keeps |
| The **Vault** (the downloads still listed) | The job store's records | As long as the download is listed |

The roll-up outlives the downloads it counts: removing a download, or
clearing the list, never changes a day already counted.

## What is counted, and when

The observer (`CoreState::start_observer`) subscribes to the Core's event
stream, the same one the shell listens to, and records an **outcome**:

| Event | Outcome |
|---|---|
| `DownloadCompleted` | Completed |
| `DownloadFailed` | Failed, with its error code (`http_not_found`, ...) |
| A state change to Cancelled | Cancelled |

A failure the retry plan will retry is announced as a wait, not as a
failure (`CoreState::fail`), so it is not counted; only a failure that
retries give up on is. A download that fails, is retried by the user and
then finishes counts once in each. Removing a download is not an outcome.

Each outcome carries (`OutcomeFacts`, filled in `record_outcome`): the
time; the size (the known total, or what was downloaded if larger); the
time spent transferring, summed over its runs (`active_millis`); the kind
(`http`, `ftp`, `media`, `torrent`, `debrid`; `kind_of` checks debrid
first, so a torrent fetched by a debrid service counts as `debrid`, as the
list shows it); the category; the host of
its address (none for a torrent, and none for a download sent from a
private browser window: it is counted, but not which site it was); the
bytes each adapter carried; the
retries on its record at that moment (a record keeps its last 16); and how
long it waited from being added to first starting, to the second.

## A day's row

The day is the **UTC** date of the outcome (`day_key`, `YYYY-MM-DD`).
`DayRow` holds:

* completed, failed and cancelled counts;
* bytes and transfer time of **completed** downloads only;
* retries, and queue waits (sum and count), from every outcome;
* completed downloads that used more than one adapter (`multi_link`);
* bytes by kind and by adapter (completed), counts by category (all);
* failures by error code;
* per host: bytes, transfer time, completed and failed. At most 50 hosts a
  day (`DOMAINS_PER_DAY`); the rest of that day is added to `other`.

A day with no outcome has no row. When there are more than 3,650 rows the
oldest go first.

## Written, and read back

The roll-up lives in memory. The observer writes it when it has changed, at
most every 10 seconds, and the Core writes it at shutdown; each write is a
temporary file, flushed, renamed over the old one. A write that fails is
tried again at the next tick. Nothing is written on a download's path.

At start (`load_rollup`): a missing file is an empty roll-up; a file that
reads has rows whose day is not a date dropped (`Rollup::repaired`); a file
that does not read at all is copied to
`voltget-analytics.json.unreadable-<unix time>.bak` and VoltGet starts a
new roll-up (commit `3e8a4a6`: before it, the damaged file was simply
replaced).

## The questions: `analytics(days)`

`days` is clamped to 1 to 3,650. The range is the last `days` UTC days,
today included; the answer (`Summary`) is:

| Field | Meaning |
|---|---|
| `from`, `to` | The days covered |
| `per_day` | Each day with a row: completed, failed, bytes |
| `completed`, `failed`, `cancelled`, `bytes`, `transfer_millis`, `retries` | Totals |
| `multi_link_downloads` | Completed over more than one adapter |
| `queue_wait_millis`, `queue_waits` | Waiting before first start, and how many waited |
| `success_rate` | Completed over completed plus failed (cancelled left out); none with neither |
| `average_bps` | Bytes of completed downloads per second of their transfer time |
| `average_completion_secs` | Transfer time per completed download (not wall time) |
| `average_queue_wait_secs` | Mean wait before first start |
| `bytes_by_kind`, `by_category`, `bytes_by_adapter` | Breakdowns |
| `top_domains` | The 10 hosts with the most bytes |
| `slowest_domains` | The 10 slowest hosts by average speed, only hosts with at least three completed downloads |
| `top_failures` | The 10 most common error codes |
| `largest` | From the Vault: the 10 largest completed downloads still listed |
| `most_retried` | From the Vault: the 10 with the most retries on record |
| `longest_waiting` | From the Vault: the 10 queued downloads waiting longest since they were added |

The three Vault lists drop entries whose value is zero.

## Where it can be read

* **Insights** window: the **Dashboard** tab shows active, waiting and
  failed downloads and total speed from the live list, quotas, security
  alerts and the five newest failures from the journal, refreshed every 5
  seconds. Its *Completed today* is not from the roll-up: it counts the
  journal's `completed` events since **local** midnight (at most 5,000,
  the journal's largest query). The **Analytics** tab shows the summary
  over 7, 30, 90 or 365 days: the cards, a bar per day, and the tables
  above.
* The local API's `stats` method and `voltget-cli stats [--days N]`
  (default 30 days), over this user's own pipe (`LOCAL-API.md`).
* A backup carries the roll-up (`BACKUP.md`).

## Local only

Nothing is sent anywhere. The roll-up, the journal and the log are read by
the Tauri commands, the local API and the backup, and by nothing else; no
crate in the workspace or the shell is a telemetry or analytics client, the
Core's own network use is downloads, watch probes, the updater's release
check and debrid, none of which reads these files, and the renderer's content
security policy allows connections only to the app itself
(`connect-src 'self' ipc: http://ipc.localhost`).

## Limits, and what is not done

* **Days are UTC.** Every day boundary in the roll-up is the UTC date, not
  the local one; in UTC+3 a download finished at 01:00 local time counts
  on the previous day. Only the Dashboard's *Completed today* uses the
  local day, from the journal.
* *Completed today* follows the journal: a completion whose event the
  journal dropped (`OBSERVABILITY.md`) is not counted.
* **Outcomes only.** Bytes of a download that failed or was cancelled are
  not in `bytes`; speeds are over transfer time, not wall time.
* **Up to 10 seconds** of outcomes can be lost from the roll-up if VoltGet
  is killed; a normal exit writes it.
* **Not rebuilt.** The roll-up is not reconstructed from the job store or
  the journal: history from before the Vault (and a damaged file set aside)
  starts from zero.
* A record keeps its last 16 retries, so a download retried more often
  counts 16.
* Restoring a backup that carries a roll-up replaces the current one,
  after the current file is copied to
  `voltget-analytics.json.before-restore-<unix time>.bak` (`BACKUP.md`).

## Performance

Measured in the B17 scale test, release build:
`cargo test --release -p voltget-app-api --test scale the_vault_at_ten_thousand_downloads -- --ignored --nocapture --test-threads=1`
(`tests/scale.rs`). 10,000 downloads and 1,095 days of roll-up, sixty
outcomes a day over fifty hosts:

| Question | Time |
|---|---|
| `analytics(30)` | 3.2 ms |
| `analytics(1095)` | 10.1 ms |

## Tests

Unit (`analytics.rs`): a day counts outcomes, bytes and failures, and the
rates follow; slow hosts need three downloads to be judged; a day keeps at
most fifty hosts and puts the rest in `other`; multi-link and adapter bytes;
ten years is the most kept; the Vault lists order and drop zeroes.
Integration (`tests/vault.rs`): a finished download is in the roll-up with
its bytes and host, the roll-up outlives a restart, and removing the
download does not change it; a download retried after 503s and then
finished counts as completed only, a 404 counts as a failure with its code,
and the retried one is in `most_retried`. `tests/migration.rs`: a store
from before the Vault starts with empty analytics that then count, and a
damaged roll-up is set aside byte for byte.
