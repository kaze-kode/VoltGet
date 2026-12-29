# Retrying failures that may pass

Implementation: `crates/voltget-app-api/src/retry.rs` (the Core's retry
layer), `voltget_core::interfaces::network_available` (the offline probe),
`map_engine_error` in `crates/voltget-app-api/src/lib.rs` (what is retryable).

There are two layers, and they do different jobs:

* **Inside one attempt** the engine's workers retry a dropped range, a reset
  connection or a short `Retry-After` themselves (`session/mod.rs`,
  `retry_backoff`, spread a quarter either way so workers that failed together
  do not ask again in the same instant, ENG-011), switching links where there
  are several. The user sees
  "Retrying" on a row that is still downloading.
* **Between attempts** — this document — the Core decides what happens after
  an attempt has ended in Failed, the same way for every route (HTTP, debrid,
  media, torrent).

## What is retried

A failure is retried when it may pass by itself:

| Failure | Retried |
| --- | --- |
| DNS failure, timeout, stalled body, reset, refused connection, proxy unreachable, a cut-short body | yes |
| HTTP 408, 425, 429, 500–599 | yes |
| A `200` with the whole file where a range was asked (the origin stopped answering ranges mid-download, `http_protocol`) | yes: the next attempt runs it as one stream |
| A page where the file was (`source_unresolved`), or every link turned away or gone (reported as that failure: `http_forbidden`, `http_gone`, `http_not_found` …) | as that failure: no |
| `Retry-After` longer than a session waits for (`ThrottledTooLong`) | yes, never before the time asked; not at all past 24 h |
| Debrid provider rate limit or outage | yes (`debrid::map_error` marks it) |
| Any other HTTP 4xx (404, 410, 403, 401…) | no |
| Login refused (401, FTP 530) or proxy sign-in refused | no — it **waits for a login** instead of failing (`docs/HTTP-AUTH.md`) |
| Disk full, folder refused, unreadable resume state (Storage) | no |
| Certificate refused, HTTPS→HTTP redirect, a page pointing at this computer | no (security) |
| Integrity failure, resource changed | no |

A failure that is not retried stays **Failed** with its reason, as before.

## How a retry waits

A retried download is not Failed: it goes back to its queue as **Queued**
with a wait reason, and its row says so.

* `retrying`: waiting for a time. The wait doubles from 5 s up to 5 min and
  is moved by up to a fifth either way, so a queue that failed together does
  not return together. A `Retry-After` is obeyed exactly, plus up to a tenth
  and a quarter second.
  That holds for the first request too: a 429 or 503 with `Retry-After` on
  the probe or a single stream carries the wait to this layer
  (`session::throttled`); it used to be dropped there, and the retry came on
  the ordinary backoff instead.
* `offline`: the failure was a network failure while Windows reported no
  network at all (`GetNetworkConnectivityHint` = None). It waits for a network
  instead of a time, and **spends no attempts** while waiting. Local-only
  access still counts as a network (a NAS works without the Internet), and an
  unknown answer is taken as available. The network is looked at once a
  second, and only while something waits for it.

The row shows *Waiting to retry* or *Waiting for network*; its tooltip and
Properties show which retry comes next and when, and the last error.

## Limits and the user

* Options › Connections › Retries: on or off, and up to 3/5/10/20/50/100
  attempts or until it succeeds. Default: on, 10.
* An attempt that got further than the last one starts the count again, so a
  long download over a flaky link is not given up on for failing often.
* **Retry Now** (row menu, Downloads menu) tries a waiting download at once;
  the count is kept.
* Pausing a waiting download cancels its retry. Resuming by hand, and a
  completed download, start a fresh count. Turning retries off returns every
  waiting download to Failed with its error.

## Evidence

`tests/retry.rs`: every passing answer (408, 429, 500, 502, 503, 504) waits
as Queued and then completes; `Retry-After` on the first request is obeyed;
a name that does not resolve waits to retry; waiting for the network and a
scheduled retry both survive a restart; 401/403/404/410 are never asked
again.

## Persistence

The retry (attempt, when, bytes at the last failure) is part of the job
record. After a restart a download that was waiting is waiting again —
`retrying` if it had a time, `offline` otherwise — and the retry ticker takes
it from there.
