# Data quotas

Implementation: `crates/voltget-app-api/src/quota.rs` (the book, periods,
enforcement), the dispatcher in `power.rs` (holding back), `choose_adapters`
in `lib.rs` (leaving a spent adapter out).

A quota is how much VoltGet may download in a period, over one scope:

| Scope | Covers |
|---|---|
| Everything | every download |
| A queue | the downloads in that queue |
| An adapter | the bytes that adapter carries, by the name Windows shows ("Cellular", "Wi-Fi") |
| Metered networks | the bytes every adapter Windows marks as metered carries (a phone's hotspot, a cellular modem, a network set as metered), whichever it is |

| Period | Starts |
|---|---|
| Hourly | on the hour, local time |
| Daily | at local midnight |
| Weekly | Monday 00:00 (ISO weeks) |
| Monthly | 00:00 on a chosen day, 1–28 |

## What happens when one is used up

What the quota's **action** says (`QuotaAction`):

* **Hold** (the default): what it covers waits, as below.
* **Only warn**: nothing waits; the user is told once when the limit is
  reached (a toast in the main window, `CoreEvent::QuotaWarning`), and the
  Quotas page shows it past its warning level.

Either kind can also **warn at a share** of its limit (`warn_percent`,
1-99): told once when that share is passed. Every warning is given once per
quota and period (`QuotaBook::due_warnings`; the count of warnings given is
kept with the period's usage, so a restart does not repeat one), and a new
period, limit or share can warn again.

Nothing fails. With **Hold**, every download it covers **waits** — Queued,
with the reason *a data quota is used up* and the time it resets
(`WaitReason::Quota`, `waiting_until_unix_ms`):

* A download that is running stops the way a stopped queue stops it (its
  progress kept) and waits.
* A download that wants to start is held back before it sends anything.
* An **adapter's** quota takes only that adapter away. A download that has
  another adapter carries on over it — the running session drops the spent
  adapter at the next tick — and one that may use only the spent adapter
  waits rather than failing for want of one.
* The **metered-networks** quota, used up, takes **every metered adapter**
  away (`quota::spent_adapters`), the same way: downloads carry on over
  unmetered adapters, and one that has only metered ones waits. This is the
  "stop using cellular once its allowance is spent" case, whatever the
  adapter is called.
* **Torrents.** A torrent's network-verified bytes are charged to the global
  and queue quotas, and to the adapter quota of the adapter that carried
  them: a Multi-WAN torrent's by what each of its adapters carried, any other
  torrent's to the adapter Windows routes it over (`TORRENT.md`, Adapters). A
  Multi-WAN torrent stops using an adapter whose quota (or the metered quota)
  is spent, like a multi-link download. A torrent on the standard session
  follows Windows' route: a spent global or queue quota holds it, but a spent
  adapter quota does **not** take Windows' route away from it (only the
  adapter rules do: `excluded_route`).

When the period resets, or the user chooses **Allow more this period**, what
waited starts again by itself. An allowance lasts until the period ends; the
next period counts from zero with none.

## What is counted

**Network traffic, at the socket** (104, `voltget_core::net::traffic`).
Every connection a file or a stream is fetched over — HTTP/1.1, HTTP/2,
HTTP/3, FTP, through a proxy or not, yt-dlp's and FFmpeg's through the
per-job helper proxy — counts what it takes from the network below TLS, in
three parts that stay apart:

| Part | What | How |
|---|---|---|
| `read` | Bytes read from the socket: bodies kept or not, heads, TLS | Measured |
| `unread` | Received by the system and never read: what was waiting when the connection closed | Measured (`SIO_TCP_INFO`; `TCP_INFO` on Linux and Android) |
| `in_air` | On its way when this end closed the connection | Estimated: one loaded round trip's worth of what was coming in, held to the receive window and to what the response still owed |

A quota counts all three. `QuotaStatus::estimated_bytes` says how much of
its count is the third; expert diagnostics have the same split for a running
download (`WireTraffic::network_bytes`, `network_estimated_bytes`). Nothing
is estimated for a connection the server ended, or one to this computer.

Each download has one book for all its runs and adapters, so a pause and a
resume in the same second, a removal, and bytes that arrive after a close
all count; an adapter's quota, and the metered one, count the same three
parts of what that adapter carried. What was already on disk when a download
resumed is not traffic. The last count is taken as the app closes.

**A torrent** counts the pieces it fetched and verified, from its own
engine. **MMST** (plain TCP that FFmpeg opens itself) counts what was
recorded.

Read once a second and charged to every quota that covers the download. Not
counted: TCP/IP and UDP headers (about 3 % of full packets), segments TCP
sent twice, name lookups, a torrent's protocol overhead and its upload, and
what the Add dialog reads before a download exists. So a quota meant to
match a provider's cap should still leave a little room.

Measured against a link that counts what crosses it (`tests/quota_truth.rs`,
30 ms, 6 MiB/s), counted beside crossed, before 104 and after:

| | Before | After |
|---|---|---|
| One download | −0.7 … +0.3 % | −0.9 … +1.3 % |
| Paused and resumed | about −13 % | −0.8 … +4.7 % |
| Resumed at once on a fast line | −25 … −28 % | +3.5 … +4.2 % |
| Removed while running | −3 … +5 %, its adapter's quota −8 … −14 % | +0.5 … +4.7 %, both |
| Four at once | −0.5 … −1.4 % | +3.0 … +5.0 % |
| Two adapters | −2 %, one adapter's quota −6 … −8 % | +1.3 … +3.2 %, each adapter 0 … +6 % |
| The app closed while it ran | −53 % | +0.8 … +1.1 % |

The estimate errs upwards on purpose: a data cap is not the place to guess
low. On a starved processor a round trip is measured with the wait for it,
and the estimate grows with it (+11.5 % once, eight such lines at a time).

**Overshoot.** Enforcement runs on the retry ticker (once a second), so up
to a second's worth of transfer can land after a quota is reached, plus what
is in flight when the download stops. Measured (`tests/quotas.rs`, a 50 ms
test tick): 32–48 KiB past a 2 MiB quota at 1 MiB/s; an adapter quota of
1 MiB stopped at 1.3–1.4 MiB while the other adapter carried the rest.

## Periods and clocks

A period is named by its local start (`2026-09-25`, `2026-W39`, `2026-09`,
`2026-09-25T14+0300`), and a count belongs to the period it was made in:

* **Restart** in the same period keeps the count (it is in the job store,
  written at most every 30 s while it changes, and at once when a quota is
  used up or freed).
* **A new period** — including one that begins because the clock or the time
  zone changed — resets the count once.
* **Daylight saving**: a day is a day (23 or 25 hours on the change days);
  the repeated hour in autumn is two hourly periods (the key carries the UTC
  offset).

## Limits

At most 32 quotas; at least 1 MB each; one per scope and period; a warning
share from 1 to 99 %. A queue's quotas go with the queue.

## Tests

Unit (`quota.rs`): period boundaries (hour, day, ISO week, month from a day,
across a year), Berlin's 23- and 25-hour days and the repeated hour, a
restart keeping the count, a time-zone change resetting once, scopes, the
allowance, refused input; a quota that only warns never holds and warns at
its share and its limit once per period; a holding quota warns at its share
and then holds; the metered quota counts only metered adapters and, used up,
spends all of them. Integration (`tests/quotas.rs`): a used-up global
quota holds a running and a new download without failing either and nothing
held reaches the origin; the allowance finishes both intact; a restart keeps
it used up; a queue quota holds only its queue; an adapter quota moves the
download to the other adapter, and one pinned to the spent adapter waits;
the metered-networks quota takes a metered hotspot away while Ethernet
finishes the file; a quota that only warns holds nothing and sends its share
and limit warnings once each; network traffic is what is counted, and a
server's thinking time is not. `tests/quota_truth.rs`: the count beside what
crossed a measured link, over everything and per adapter. The engine's side:
`voltget-core/tests/traffic_accounting.rs`. Renderer
(`test/smartQueue.test.tsx`): the metered scope, the action and the share in
the form; a quota past its warning level; the warning toast.
