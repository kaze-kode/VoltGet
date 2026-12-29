# Volt Boost 2.0

Volt Boost is VoltGet's download engine for segmented HTTP(S): how many
connections each link runs, measured and adjusted continuously. It is not a
mode and has no switch (see docs/MULTILINK.md for links and adapters). This
page covers what changed in 2.0 and what was measured. The controller itself
is documented at the top of `crates/voltget-core/src/scheduler/boost.rs`.

## What changed

**One link may use the whole budget (8.1).** The per-link ceiling was 32. It
is now the per-download ceiling, 64 by default and never more. A link still
has to *earn* every level: the controller only climbs when a level buys at
least 10 % more useful throughput. With several links the per-download budget
is shared by measured useful throughput, not evenly (`allocate_budget`; an
80/20 pair gets about 51/13 of 64).

**Connections are reused (8.7).** The per-adapter pool kept at most four
connections per origin, and the list included connections still streaming a
body. At any level above four, most connections were dropped after one request,
so every later lease paid for a new TCP and TLS handshake. Measured at a fixed
16 connections on a 32 MiB file: **99 connections for 124 requests before, 18–22
connections for about 120 requests after.** The pool now holds up to 64.
`BoostReport` counts `connections_opened` and `requests`, and
`connections_are_reused_across_leases_at_high_levels` guards it.

**Faster convergence (8.3).** Before 2.0, every level was judged on a 2-second
window, and the climb above 16 went in +50 % steps. On an origin that pays for
every connection, a 128 MiB download finished before Auto got past 8. Now, while
a link is still **ramping** (no failed probe, throttling, errors or shedding
yet), a level is judged after 1 s. That applies only if the sample carried at
least 1 MiB; a slow link keeps the full window. Measurement still starts only
once every connection of the level is carrying a request. While gains stay near
proportional (at least 60 % of the ideal), the level keeps doubling, past 16
too. A smaller real gain ends the ramp, and from there the ladder and full
window apply as before. The oscillation guarantees are unchanged; the existing
controller tests (saturation, contention, noise, throttling) all still pass.

**Bounded learning (8.4, 8.5).** After an Automatic download completes, each
link's controller reports the fewest connections that came within 5 % of the
best level it judged (`ConnectionController::learned`). The Core keeps that per
origin and **link class** (wired, Wi-Fi, mobile/metered, other) in
`state/volt-boost-profile.json`, and the next download from that origin over
that kind of link starts there. Wired history never starts a phone tether.

* Only `scheme://host:port` is used, stored as a salted SHA-256. The file does
  not list sites. It does not stop someone holding the file from testing a site
  they already suspect. Paths, queries, user names, passwords, cookies and
  tokens never enter it.
* Stored per record: connection count, a coarse throughput band (log2),
  whether the origin throttled, how many downloads agreed, and when.
* A hint, never a rule. It only chooses where a link *starts*; the controller
  judges every level from there and probes down as readily as up. A hint is
  capped by what the remaining bytes can use, is ignored for small files, and
  is never above 64.
* Records count for half after a week, are dropped after 30 days, and the file
  holds at most 1,000 (oldest first). A second download moves a fresh record
  halfway rather than replacing it. A controller that judged only one level
  records nothing.
* Options › Connections › Learned starting points shows the count, never the
  sites, and **Forget** clears it (new salt included).

Only completed downloads teach it; a paused or failed one does not.

## Speeds and bytes (throughput stability sprint)

Every byte of a transfer is counted once, from monotonic counters, and the
speeds are rates over those counters. Payload bytes only: HTTP headers, TLS
and TCP are not in them.

| Name | What it is | Where |
|---|---|---|
| Wire bytes | Every payload byte read from a socket, kept or not | `WireStats::received_bytes`, per link `bytes_received` |
| Useful (committed) bytes | Bytes the ledger accepted into the file, after the disk acknowledged them | `committed_bytes`, per link `bytes_committed`, `WireStats::useful_bytes` |
| Redundant bytes | Read and not kept: another connection had already written them | `WireStats::redundant_bytes` (`received − useful`) |
| Abandoned | Sent by the origin and never read, because a response was cut short (a split lease, a connection stood down): what had arrived is measured, what was on its way is estimated | `WireStats::abandoned_estimate_bytes` |
| Network | Everything the attempt's sockets took, heads and TLS included: what data quotas count (`QUOTAS.md`) | `WireStats::network` |
| **Current speed** | Useful bytes over the last **3 s** (`SPEED_WINDOW`) | `aggregate_bps`; per link `rate_bps`; the Core's `speed_bps` and `useful_bps` |
| Wire speed | Wire bytes over the same 3 s | `wire_bps` |
| Instant speed | Useful bytes over the last progress interval alone (250 ms in the Core) | `instant_bps`; diagnostics only |
| Efficiency | `useful / received` for the attempt | from `WireTraffic` |

The **current speed** is the one number every surface shows (the list, the
progress window, the tray, Properties, Network) and the time left is based
on. It is computed once, in the engine (`telemetry::RateWindow`): a
difference of the useful-byte counter over the real time between two
samples. A late sample, a pause or a huge counter cannot produce a spike; a
counter that restarts (a new attempt) restarts the window instead of going
negative; a young download reads its real rate, never an extrapolation;
three seconds after a stall it reads zero. The links' current speeds add up
exactly to the download's, so Multi-WAN rows reconcile. Quotas count bytes,
never speeds, so the estimate cannot change what a quota charges. Torrents
(libtorrent's own rate) and segmented streams (the media job's) keep their
route's estimator.

**Why three seconds.** Measured with `tests/throughput_timeline.rs`, on an
origin whose rate moves by ±35 % every 250 ms (as flows on the Internet
do) and a steady 8 MiB/s mean: a raw 250 ms reading — what the list showed
before — swung between 4.6 and 11.5 MiB/s (p10–p90; coefficient of variation
0.34); over 1 s, 5.3–10.1; over 3 s, 7.1–9.7. On a smooth origin 3 s changes
nothing (CV 0.002). This is the difference a user saw between VoltGet's
number and Task Manager's (which samples once a second).

**Expert telemetry.** The Core's `VoltBoostTelemetry` also carries
`wire_bps`, `WireTraffic` (useful, received, redundant, abandoned, lease
splits, tail steals), `target_connections`, and `last_change` (the most
recent level change: from, to, reason, how long ago). The engine's
`BoostSnapshot::disk` (`DiskTiming`) adds the writer's time spent writing
and syncing and its longest single write.

## Noise-aware judgments (throughput stability sprint)

A level used to be judged on one measured span (about 1.5 s) against a
10 % bar. On a smooth origin that is exact; on the Internet one span can
move by more than 10 % from noise alone, and the controller acted on it.
Reproduced (`noisy_timeline_diagnostic`, `noise_is_not_taken_for_a_gain_or_a_loss`):
one noisy window at 48 connections read as a >10 % *loss*, the contention
rule halved straight to 16, and 16 really did carry a third less for four
seconds before the level came back — 16 to 64 connections and real dips,
from noise. Over five simulated minutes the old rules spent 24 ticks
starved below 18 connections (the origin needs 23).

Now:

* **Noise is measured, not assumed.** Each level's throughput is taken in
  blocks of at least 0.5 s (`NOISE_BLOCK`). How much blocks vary is a
  property of the path, not the level, so the relative variance is pooled
  over every window the link has measured (a quarter weight per window). A
  window of *k* blocks has a standard error of √(variance / *k*). (Each
  window's own three blocks were tried first and measured too unsteady:
  they let noise through as gains.)
* **A gain must beat the noise.** An increase is kept only when it bought
  at least 10 % *and* more than two combined standard errors (`noise_z`).
  The contention halving needs a loss beyond the noise too.
* **A saving must be certain.** A decrease is kept only when the loss is
  within 5 % *and* certainly under 10 % (loss plus noise): a real loss
  hidden by noise must not cost the transfer until the next probe.
* **Inconclusive means measure longer.** When the noise is material (half
  the bar or more) and neither answer stands out, the window runs on, to at
  most twice its span; then the cautious choice is taken (back to the
  known-good level).
* **A settled link reopens its search only on a real change:** its
  throughput moved by more than 25 % beyond the noise, in the same direction,
  in two consecutive windows. Otherwise the doubling holds (30 s up to
  4 min) keep probes rare, and rarer as the same answer repeats.

On a steady origin the variance is nil and every rule reduces to the plain
means, exactly as before: all 26 earlier controller tests pass unchanged.
Fast failure responses are untouched: 429/503/`Retry-After` still halve and
freeze at once (since the hold sprint, a quarter per event: see *Ramp fast,
hold hard* below), errors still shed a quarter, disk pressure still blocks or
sheds.

Measured: the same noisy five minutes, the new rules spent **no** tick below
18 connections and delivered 8.92 MiB/s (8.88 before); in the real engine
on the jittery origin the level ramps to 32, stays there, probes 48 once
and returns, with no halving. The **Volt Boost 2 benchmark** is unchanged
(every Auto row within run-to-run noise of 2026-09-25; `PERFORMANCE.md`).

## Ramp fast, hold hard (maximum throughput hold sprint)

Adaptive has to mean *finding* the fastest stable operating point and then
protecting it, not changing the level all download long. Traced in the
engine before changing it (`tests/hold_benchmark.rs`, on an origin shaped
like an 80 Mbps line reached over the Internet: a 10 MB/s capacity shared by
every connection, 0.75 MB/s per connection, ±25 % jitter every 250 ms, a
40 ms request round trip, a 120 ms handshake charged once per new
connection, and TCP slow start per connection, restarted after idling):

**The loop, as it was.** Every 250 ms the supervisor samples each link's
committed bytes; `ConnectionController::tick` judges the level after a 2 s
window (1 s while ramping) and then probes: up if no ceiling blocks it,
otherwise **down** by a quarter, kept if it costs under 5 %. Workers above a
lowered level left mid-response, which closes an HTTP/1.1 connection, so
the next rise paid DNS, TCP and TLS again.

**What that did.** On the 80 Mbps line the steady rate was good, but a
level that had *earned* its place (16, after 8 → 16 paid) was probed down
to 12 at 7 s and carried 8.1 MB/s for two seconds before the probe failed;
the level changed 17 times and 43 connections were opened. The tail shed
16 → 8 → 4 → 2 → 1 on `remaining / 1 MiB`, and with 0.75 MB/s per
connection the last ~15 MB crawled for about 5 s — 10 % of the download.
On an origin refusing more than 8 concurrent responses (429), the first
halving from 16 was followed by more 429s from responses the origin still
counted, down to 3 and 4 connections, where the download stayed at
3.7 MB/s of a possible 8 for 40 s. On a knee between the ladder's levels
(best at 6) the search went 8 → 16 → 4 → 8 and never tried 6.

### The state model

`ControlState` (in `BoostReport::decisions` and the debug log):

* **Discovery** — climb while every step pays (unchanged: doubling on 1 s
  windows while gains stay near proportional, then the ladder on 2 s
  windows). Near the knee, a gain seen on a short ramp window is measured on
  to the full window before it is kept: on a jittery line a saturated level
  can look 10 % better than the one before by chance. Below a level nothing
  has vouched for yet — the size-based start, or a hint from an earlier
  download — the search may go down: a step that costs nothing is kept, a
  step up that hurts jumps to half and **bisects** back toward the level it
  left — unless the step down lost at least in proportion to the
  connections it removed: then every one was pulling its share, the levels
  between can only be worse, and the level above is the answer at once
  (since `5b6fe51`) — and a level fallen back to that then measures clearly worse than the
  lower one just turned down hands over to it (`Why::Remeasured`), so one
  lucky reference sample cannot hide the knee.
* **Hold** — a level is **proven** once a step up earned it, a failed step
  down confirmed it, or pressure chose it. A proven level is **never probed
  downward**. A dip with no pressure signal is logged (`IgnoreDip`) and
  held: noise or the path, not the level, and removing connections would not
  undo it. Two materially lower windows move only what counts as normal
  (`ReAnchor`). `best_stable` fades 1 % a window so one lucky window does not
  become the standard. The only probe is a **headroom** step up when the
  ceiling's hold expires (30 s, doubling to 4 min as the answer repeats); if
  it buys nothing the link returns to the proven level.
* **Recovery** — after pressure (the freeze and ceiling expired), the
  highest proven level (`high_water`) comes back in **one step**, and is
  kept unless it costs: it does not have to earn its place again.
* **Backoff** — pressure overrides everything, immediately, only downward.
  A **refusal** (429, or 503 with `Retry-After`) is the origin's answer to
  how many connections it takes (since `5b6fe51`). A 503 *without*
  `Retry-After` is a temporary overload, not a refusal (ENG-010): the link
  backs off 2 s and growth freezes, but nothing is cut and requests do not
  grow longer, unless three such overloads come within 60 s, which is then
  taken as the refusal it is. Answering a step up, the
  level the step left, which was served; otherwise as many as it is still
  serving, and at least a quarter fewer. Only a *new* refusal cuts, at most
  once per settle period: refusals of requests already sent at the old
  level are the same answer, and a `Retry-After` still running only freezes
  growth, since it already parks the link until its deadline. Each cut sets
  a ceiling and a freeze on growth. Rising errors: a quarter fewer. A
  saturated disk: one fewer. A budget from outside is now held as a ceiling too, so a
  link does not probe back above it every window.
* **Tail** — fewer connections only when there is less than
  `TAIL_SEGMENT` (256 KiB) left for each; growth still needs a full
  1 MiB segment each, so a small file never climbs.

The *50 % cut* rule: nothing proven is ever halved. The only jump to half
left is the contention search below an unproven start, after a window
showed a step up hurting beyond the noise — exploration with a fallback,
not a backoff.

### Transfers are not sockets

The controller decides how many **range transfers** run; the ledger decides
which bytes; the transport decides which connection carries them.
`BoostSnapshot::transport` (`TransportSnapshot`) reports the sockets beside
the transfers: open, **warm** (open, ready, nothing streaming), opened,
requests, and warm connections retired.

* **Warm stand-down.** How connections above a lowered level leave
  (`StandDown`) follows the reason: a failed headroom probe, the tail and a
  budget let them **finish their response**, so the connection returns to the
  pool warm and the level can rise again with no handshake; pressure, and a
  step down that is about to be measured, still cut them at once (the
  measurement fix from the 2-vs-4 audit depends on it).
* **Warm pool.** A warm connection unused for 15 s (`idle_timeout`) is
  closed, and a request takes the **most recently used** ready connection,
  so connections a lowered level no longer needs age out instead of all
  staying warm by taking turns. No duplicate pool: this is the per-adapter
  pool that already existed, never shared across adapters.
* **HTTP/2** is unchanged on purpose: one transfer per connection
  (`BodyInFlight`), because two transfers on one TCP connection share one
  congestion window and were measured to behave as one (8 requests over
  4 connections before that fix). The transfer/socket split in telemetry
  is what makes the difference visible if that ever changes.
* **Work-conserving.** Measured, not assumed: a worker goes from one
  finished response to its next request in 7–9 µs on average (worst
  126 µs over a whole download); permit waits 0; idle polls (nothing free
  and nothing worth splitting because the rest is in flight) only in the
  tail. The existing split rule stands: a live lease is split only when the
  thief takes at least twice what is in flight to the victim, and never a
  committed byte.

### Observability

Every decision is logged with its state, reason (`Why`: `RampUp`,
`MarginalGain`, `KneeFound`, `Contention`, `EfficiencyStep`, `Bisect`,
`FloorFound`, `Remeasured`, `HoldNearBest`, `IgnoreDip`, `ReAnchor`,
`HeadroomProbe`, `HeadroomFound`, `HeadroomNone`, `Recover`, `Recovered`,
`RecoveryFailed`, `Throttled`, `Errors`, `DiskPressure`, `LittleRemaining`,
`Budget`), from, to, the mean it was based on, the best a held level has
shown, the high-water level, transfers in flight and errors. The controller
keeps the last 64; the download's `BoostReport::decisions` keeps the first
512 (with `idle_polls`, `permit_waits` and the assignment gap); each is also
a `tracing::debug!` event, `volt boost decision`. Counts and rates only:
no URL, header or credential. `ChangeReason`, which crosses the app API, is
unchanged.

### Measured

`hold_benchmark` (release; before = `52a592b`, the pre-sprint engine; after
= this sprint; same machine, same origin shapes; steady = from 90 % of the
ceiling to 90 % of the file, 1 s committed rate):

| Scenario | Completion | Average | Steady mean / p10 / min (MB/s) | Dips ≥25 % | Level changes after 90 % | Unnecessary backoffs | Connections / requests |
|---|---|---|---|---|---|---|---|
| 80 Mbps line, before | 47.03 s | 8.92 | 9.89 / 8.82 / 7.88 | 0 | 6 | (down-probes from a proven level) | 43 / 320 |
| 80 Mbps line, after | **42.71 s** | **9.82** | 10.00 / 9.12 / 8.27 | 0 | 3 | 0 | 39 / 286 |
| 20 Mbps line, before | 48.03 s | 1.97 | 2.47 / 2.26 / 2.09 | 0 | 10 | | 26 / 97 |
| 20 Mbps line, after | **40.73 s** | **2.32** | 2.40 / 2.24 / 2.06 | 0 | 3 | 0 | 19 / 78 |
| 80 Mbps, no per-connection limit, before | 32.07 s | 9.81 | 9.98 / 9.30 / 8.82 | 0 | 4 | | 17 / 152 |
| 80 Mbps, no per-connection limit, after | 31.92 s | 9.85 | 9.95 / 9.41 / 9.10 | 0 | 4 | 0 | 15 / 131 |
| knee at 6, before | 32.80 s | 9.59 | 9.83 / 7.98 / 7.06 | 3 | 3 | | 19 / 162 |
| knee at 6, after | **30.77 s** | **10.22** | 10.29 / 7.65 / 6.34 | 2 | 5 | 0 | 19 / 138 |
| 429 above 8, before | 56.57 s | 3.71 | 3.74 / 2.96 / 2.72 | 4 | 5 | | 15 / 128 |
| 429 above 8, after | **35.71 s** | **5.87** | 5.99 / 5.52 / 3.82 | 1 | 1 | 0 | 15 / 121 |

The *after* rows are one run of the committed code. The 429 case varies
most from run to run (three runs: 31.1, 36.2 and 35.7 s; steady 6.9, 5.8
and 6.0 MB/s), the others within about 1 %.

Time to 90 % of the ceiling is unchanged (1.3–3.0 s): the ramp was already
fast; what changed is what happens after it. The 80 Mbps line now reads:
ramp 8 → 16, probe 32 (nothing), knee at 16, **hold 16 for 30 s** with
two ignored dips, one headroom probe (24, nothing, back), and a tail that
stays wide until the last half-second. The knee run's low p10 is its
discovery (4 connections for 4 s while the search bisects); it then holds
6, the true optimum, instead of 8. The 20 Mbps steady mean is 3 % lower
(2.40 vs 2.47, inside the jitter; the earlier engine was on up to 24
connections), and the download 15 % shorter.

`volt_boost_2_benchmark` (short downloads, 2–10 s), Auto rows, before →
after: medium 1.98 → 1.98 s; large at 4 MB/s per connection 4.29 → 3.95 s;
large at 1 MB/s per connection **9.73 → 6.37 s** (learned start 6.51 →
2.98 s); **high latency 3.84 → 2.53 s**; origin total 12 MB/s 5.44 → 5.46 s;
knee 2 7.16 → 7.17 s; asymmetric links 9.73 → 9.62 s. One regression: **429
above 4 concurrent, 5.49 → 5.79 s (+5.5 %)** — quarter steps take three
moves (8 → 6 → 5 → 4) where a halving landed on the limit in one; the same
policy is what turned the 429-above-8 case from 56.6 s into 31–36 s.
`multi_wan_aggregation_benchmark`: 13.24 / 14.71 / 15.72 MiB/s (before
13.15 / 14.71 / 15.72), efficiency 99 %.

Accounting is unchanged: wire/useful ≤ 1.0015 in every run, every file
byte-exact, 0 duplicate committed bytes (the ledger property tests and the
stalled-range takeover tests pass unchanged).

**Not validated here:** a real Internet transfer beside the operating
system's own traffic counter, and real multi-WAN hardware. The origins are
local and synthetic (a running VoltGet refuses loopback, so the real app
could not be pointed at them); the handshake and slow-start model is an
approximation of TCP and TLS, not a capture of them.

## Control signals (8.6)

Useful (committed) throughput stays the primary signal. Also acted on:
throttling (429/503, `Retry-After`) steps the level down a quarter per event,
holds a ceiling there and freezes growth (and `Retry-After` itself parks the
link until its deadline); errors
(resets, timeouts, and stalls, which are body inactivity) shed a quarter; disk
pressure blocks growth or sheds; speed limits cap connections to what the limit
can use (`rate_budget`).

Connect time and TTFB are deliberately **not** inputs. They vary with each new
connection's handshake more than with the level, and the throughput sample
already pays for them. The measurement also waits for every connection of a
level to be carrying a request, so handshakes are not mistaken for a loss.

## Benchmark (8.8)

`cargo test --release -p voltget-core --test volt_boost volt_boost_2_benchmark -- --ignored --nocapture`
writes `target/volt-boost-bench/v2.{json,md}`. Modes:

* **conservative (pre-2.0):** 32 per link, a pool of 4, no ramp, no learning;
* **auto:** what ships;
* **auto, learned start:** auto started from what the auto run learned;
* **fixed 4…64:** pinned levels (`pin_connections`, a diagnostics setting that
  ignores throttling by design).

Measured 2026-09-24 in release, on a 24-thread Windows 11 machine, against
the local synthetic origin. Headlines, average useful MiB/s:

| Scenario | conservative | auto | auto, learned | best fixed |
|---|---|---|---|---|
| 128 MiB, 4 MB/s per connection | 23.6 | 30.2 | 37.9 | 145.4 (64) |
| 128 MiB, 1 MB/s per connection | 10.4 | 12.4 | 19.1 (64 connections) | 61.2 (64) |
| high latency 150 ms, 32 MiB | 7.7 | 10.8 | 10.8 | 38.6 (32) |
| origin penalises parallelism (knee 2), 64 MiB | 7.7 | 8.6 | 10.3 | 5.8 (4) |
| origin-total 12 MB/s | 11.0 | 11.0 | 11.0 | 11.8 (64) |
| 429 above 4 concurrent | 8.9 | 8.9 | 8.9 | 11.6 (4); 16–64 fail |
| two links, 12 and 1.5 MB/s | 12.9 | 12.9 | 12.9 | 12.9 |

Churn (connections opened per request) on the 1 MB/s origin: 0.85 before,
0.36 now.

**What this does and does not show.** These results are from loopback against
an origin that models constraints (per-connection limits, a shared cap,
contention, 429s, latency, two links). They are not measurements of any real
server or network. Where every connection pays, a fixed high level still beats
Auto on a download too short for the climb to finish. That cost is
deliberate: Auto never assumes 64 is good, because the same 64 is more than 20× *slower*
on the contention origin and fails outright against the 429 origin. Learning
recovers much of the difference on repeat visits.

The same comparison against a real server is built in (`VOLTGET_REAL_URL`, a
large range-capable file, fetched once per mode over the default adapter). It
has **not been run**: it downloads the file eight times from a third-party
server over the user's connection, which needs the user's go-ahead.

### Wire waste when a lease is split

When a lease is split so an idle connection can take over part of it, the
original response is cut off at the new end. Whatever the origin had already
written past that point is discarded unread: data in flight and in socket
buffers. On a metered or capped connection that is real usage.

The steal-heavy two-link resume test
(`a_two_link_download_resumes_without_refetching_what_it_already_has`)
recorded this as **1.75x the missing bytes** at the closure baseline. Most
of it was not splitting at all: the test aborts the first run to simulate a
crash, and a dropped session's worker tasks kept running, fetching the rest
of the file beside the resumed download. The Core drops a session's future
the same way when it aborts a download that did not stop in time for a
removal or for shutdown, so the leak was real there too: the workers kept
downloading and kept the part file open. A session's workers now stop with
its future (`Workers` in `session/mod.rs`,
`dropping_a_running_download_stops_its_workers`).

What is left is genuine split waste, about one bandwidth-delay product of
the victim's link per split. Two rules keep it small:

* A split must take at least **twice** what is estimated to be in flight to
  the victim (`ChunkLedger::reclaim_measured`). A tail no larger than that
  is already on its way to the victim; stealing it would fetch it twice and
  finish no sooner. The estimate is the victim link's per-connection rate
  times its smoothed response latency (`LinkState::in_flight_estimate`,
  16 KiB to 4 MiB); a link with no estimate yet is split as before.
* The existing minimum steal (512 KiB, 64 KiB in the tail) still applies.

| Two-link resume test | Missing | Origin sent | Ratio |
|---|---|---|---|
| Closure baseline (927a077) | 23,871,488 | 41,236,004 | 1.73x |
| Workers stopped with the session | 23,134,208 | 23,216,128 | 1.0035x |
| And the in-flight rule | 23,068,672 | 23,085,056 | 1.0007x |

The test now fails above 1.05x. Aggregation in the synthetic Multi-WAN
benchmark is unchanged (13.22 / 14.73 / 15.71 MiB/s before, 13.24 / 14.78 /
15.72 after, release, `--test-threads=1`).

**Telemetry.** Every progress update and the finished summary carry
`WireStats` (`boost.wire`): useful bytes, received bytes, redundant bytes
(read, not kept), an estimate of bytes abandoned unread when a response was
cut short (per cut, the link's in-flight estimate, at most what the response
still owed), lease splits and other takeovers (`tail_steals`). In the test
above: 16,322 bytes redundant plus 49,152 estimated abandoned, against
65,474 actually over-sent.

### Full results


| Scenario | Mode | Time (s) | Avg (MiB/s) | Peak (MiB/s) | Time to peak (s) | Peak conns | Opened / requests | Churn | Errors | 429s | CPU (s) | Peak handles | Learned |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| medium file, per-connection 4 MB/s | conservative (pre-2.0) | 2.17 | 14.77 | 16.34 | 0.4 | 4 | 4 / 33 | 0.12 | 0 | 0 | 0.22 | 204 | [] |
| medium file, per-connection 4 MB/s | auto | 2.16 | 14.80 | 17.11 | 0.8 | 4 | 7 / 38 | 0.18 | 0 | 0 | 0.08 | 208 | [4] |
| medium file, per-connection 4 MB/s | auto, learned start | 2.17 | 14.77 | 16.25 | 0.4 | 4 | 8 / 39 | 0.21 | 0 | 0 | 0.08 | 208 | [4] |
| medium file, per-connection 4 MB/s | fixed 4 | 2.14 | 14.92 | 16.58 | 0.4 | 4 | 4 / 33 | 0.12 | 0 | 0 | 0.00 | 204 | [] |
| medium file, per-connection 4 MB/s | fixed 8 | 1.31 | 24.35 | 32.52 | 0.4 | 8 | 8 / 33 | 0.24 | 0 | 0 | 0.12 | 212 | [] |
| medium file, per-connection 4 MB/s | fixed 16 | 0.89 | 36.08 | 59.69 | 0.4 | 16 | 16 / 33 | 0.48 | 0 | 0 | 0.05 | 229 | [] |
| medium file, per-connection 4 MB/s | fixed 32 | 0.44 | 73.53 | 78.32 | 0.4 | 0 | 32 / 33 | 0.97 | 0 | 0 | 0.08 | 263 | [] |
| medium file, per-connection 4 MB/s | fixed 64 | 0.44 | 72.97 | 77.76 | 0.4 | 0 | 32 / 33 | 0.97 | 0 | 0 | 0.09 | 264 | [] |
| large file, per-connection 4 MB/s | conservative (pre-2.0) | 5.42 | 23.60 | 55.16 | 4.9 | 16 | 48 / 89 | 0.54 | 0 | 0 | 1.08 | 231 | [8] |
| large file, per-connection 4 MB/s | auto | 4.24 | 30.18 | 63.43 | 3.3 | 16 | 16 / 82 | 0.20 | 0 | 0 | 0.94 | 231 | [8] |
| large file, per-connection 4 MB/s | auto, learned start | 3.37 | 37.93 | 63.68 | 2.5 | 16 | 17 / 105 | 0.16 | 0 | 0 | 1.61 | 233 | [8] |
| large file, per-connection 4 MB/s | fixed 4 | 8.33 | 15.37 | 16.36 | 0.4 | 4 | 5 / 60 | 0.08 | 0 | 0 | 0.94 | 208 | [] |
| large file, per-connection 4 MB/s | fixed 8 | 4.14 | 30.91 | 32.22 | 0.4 | 8 | 10 / 85 | 0.12 | 0 | 0 | 1.39 | 216 | [] |
| large file, per-connection 4 MB/s | fixed 16 | 2.59 | 49.47 | 63.72 | 0.4 | 16 | 20 / 121 | 0.17 | 0 | 0 | 0.78 | 233 | [] |
| large file, per-connection 4 MB/s | fixed 32 | 1.34 | 95.76 | 129.56 | 0.4 | 32 | 32 / 129 | 0.25 | 0 | 0 | 0.70 | 266 | [] |
| large file, per-connection 4 MB/s | fixed 64 | 0.88 | 145.40 | 248.72 | 0.4 | 64 | 64 / 129 | 0.50 | 0 | 0 | 0.66 | 332 | [] |
| origin-total throttle 12 MB/s | conservative (pre-2.0) | 5.81 | 11.02 | 12.13 | 0.4 | 8 | 18 / 51 | 0.35 | 0 | 0 | 1.17 | 216 | [4] |
| origin-total throttle 12 MB/s | auto | 5.82 | 11.00 | 12.45 | 0.4 | 8 | 8 / 57 | 0.14 | 0 | 0 | 0.55 | 216 | [4] |
| origin-total throttle 12 MB/s | auto, learned start | 5.83 | 10.97 | 12.22 | 0.4 | 8 | 8 / 56 | 0.14 | 0 | 0 | 0.89 | 216 | [4] |
| origin-total throttle 12 MB/s | fixed 4 | 5.85 | 10.93 | 12.06 | 0.4 | 4 | 4 / 48 | 0.08 | 0 | 0 | 0.42 | 208 | [] |
| origin-total throttle 12 MB/s | fixed 8 | 5.82 | 10.99 | 12.44 | 0.4 | 8 | 8 / 62 | 0.13 | 0 | 0 | 0.75 | 216 | [] |
| origin-total throttle 12 MB/s | fixed 16 | 5.48 | 11.69 | 12.30 | 0.4 | 16 | 16 / 67 | 0.24 | 0 | 0 | 1.05 | 233 | [] |
| origin-total throttle 12 MB/s | fixed 32 | 5.75 | 11.14 | 12.76 | 0.4 | 32 | 32 / 68 | 0.47 | 0 | 0 | 1.50 | 266 | [] |
| origin-total throttle 12 MB/s | fixed 64 | 5.41 | 11.83 | 13.98 | 0.4 | 64 | 64 / 65 | 0.98 | 0 | 0 | 0.61 | 332 | [] |
| origin penalises parallelism (knee 2) | conservative (pre-2.0) | 8.27 | 7.74 | 12.39 | 5.3 | 8 | 8 / 51 | 0.16 | 0 | 0 | 0.53 | 216 | [2] |
| origin penalises parallelism (knee 2) | auto | 7.48 | 8.55 | 12.35 | 3.7 | 8 | 8 / 46 | 0.17 | 0 | 0 | 0.61 | 216 | [2] |
| origin penalises parallelism (knee 2) | auto, learned start | 6.21 | 10.30 | 12.17 | 0.4 | 4 | 4 / 33 | 0.12 | 0 | 0 | 0.38 | 208 | [1] |
| origin penalises parallelism (knee 2) | fixed 4 | 11.11 | 5.76 | 6.20 | 0.4 | 4 | 4 / 48 | 0.08 | 0 | 0 | 1.05 | 208 | [] |
| origin penalises parallelism (knee 2) | fixed 8 | 21.74 | 2.94 | 3.28 | 0.4 | 8 | 8 / 59 | 0.14 | 0 | 0 | 1.17 | 214 | [] |
| origin penalises parallelism (knee 2) | fixed 16 | 42.68 | 1.50 | 2.08 | 0.4 | 16 | 16 / 65 | 0.25 | 0 | 0 | 1.62 | 231 | [] |
| origin penalises parallelism (knee 2) | fixed 32 | 84.91 | 0.75 | 2.26 | 0.4 | 32 | 32 / 65 | 0.49 | 0 | 0 | 1.70 | 264 | [] |
| origin penalises parallelism (knee 2) | fixed 64 | 168.15 | 0.38 | 3.44 | 0.4 | 64 | 64 / 65 | 0.98 | 0 | 0 | 3.05 | 333 | [] |
| high latency 150 ms, per-connection 4 MB/s | conservative (pre-2.0) | 4.15 | 7.72 | 16.14 | 2.8 | 8 | 8 / 37 | 0.22 | 0 | 0 | 0.33 | 214 | [4] |
| high latency 150 ms, per-connection 4 MB/s | auto | 2.96 | 10.82 | 19.29 | 2.0 | 8 | 8 / 33 | 0.24 | 0 | 0 | 0.05 | 214 | [4] |
| high latency 150 ms, per-connection 4 MB/s | auto, learned start | 2.97 | 10.78 | 19.40 | 2.0 | 8 | 8 / 34 | 0.24 | 0 | 0 | 0.00 | 214 | [4] |
| high latency 150 ms, per-connection 4 MB/s | fixed 4 | 3.71 | 8.63 | 10.11 | 0.4 | 4 | 4 / 34 | 0.12 | 0 | 0 | 0.19 | 206 | [] |
| high latency 150 ms, per-connection 4 MB/s | fixed 8 | 2.08 | 15.41 | 19.76 | 0.4 | 8 | 8 / 33 | 0.24 | 0 | 0 | 0.00 | 214 | [] |
| high latency 150 ms, per-connection 4 MB/s | fixed 16 | 1.32 | 24.16 | 39.52 | 0.4 | 16 | 16 / 33 | 0.48 | 0 | 0 | 0.17 | 234 | [] |
| high latency 150 ms, per-connection 4 MB/s | fixed 32 | 0.83 | 38.58 | 74.05 | 0.4 | 32 | 32 / 33 | 0.97 | 0 | 0 | 1.34 | 267 | [] |
| high latency 150 ms, per-connection 4 MB/s | fixed 64 | 0.83 | 38.55 | 75.31 | 0.4 | 32 | 32 / 33 | 0.97 | 0 | 0 | 0.02 | 267 | [] |
| 429 above 4 concurrent, per-connection 3 MB/s | conservative (pre-2.0) | 5.42 | 8.86 | 12.10 | 0.4 | 4 | 8 / 52 | 0.15 | 4 | 4 | 0.17 | 209 | [4] |
| 429 above 4 concurrent, per-connection 3 MB/s | auto | 5.37 | 8.93 | 12.16 | 0.4 | 4 | 8 / 50 | 0.16 | 4 | 4 | 0.34 | 217 | [4] |
| 429 above 4 concurrent, per-connection 3 MB/s | auto, learned start | 5.38 | 8.92 | 12.09 | 0.4 | 4 | 8 / 49 | 0.16 | 4 | 4 | 0.19 | 217 | [4] |
| 429 above 4 concurrent, per-connection 3 MB/s | fixed 4 | 4.15 | 11.55 | 12.11 | 0.4 | 4 | 4 / 45 | 0.09 | 0 | 0 | 0.00 | 209 | [] |
| 429 above 4 concurrent, per-connection 3 MB/s | fixed 8 | 11.92 | 4.03 | 12.26 | 0.4 | 5 | 8 / 70 | 0.11 | 18 | 18 | 0.88 | 217 | [] |
| 429 above 4 concurrent, per-connection 3 MB/s | fixed 16 (failed) | 0.00 | 0.00 | 0.00 | – | 0 | 0 / 0 | 0.00 | 0 | 0 | – | – | [] |
| 429 above 4 concurrent, per-connection 3 MB/s | fixed 32 (failed) | 0.00 | 0.00 | 0.00 | – | 0 | 0 / 0 | 0.00 | 0 | 0 | – | – | [] |
| 429 above 4 concurrent, per-connection 3 MB/s | fixed 64 (failed) | 0.00 | 0.00 | 0.00 | – | 0 | 0 / 0 | 0.00 | 0 | 0 | – | – | [] |
| two asymmetric links, 12 MB/s and 1.5 MB/s | conservative (pre-2.0) | 9.89 | 12.94 | 13.55 | 0.4 | 6 | 6 / 66 | 0.09 | 0 | 0 | 1.00 | 211 | [1, 2] |
| two asymmetric links, 12 MB/s and 1.5 MB/s | auto | 9.90 | 12.93 | 13.62 | 0.4 | 8 | 8 / 56 | 0.14 | 0 | 0 | 0.73 | 215 | [1, 1] |
| two asymmetric links, 12 MB/s and 1.5 MB/s | auto, learned start | 9.93 | 12.89 | 13.53 | 0.4 | 4 | 4 / 41 | 0.10 | 0 | 0 | 0.48 | 207 | [1, 1] |
| two asymmetric links, 12 MB/s and 1.5 MB/s | fixed 4 | 9.89 | 12.94 | 14.00 | 0.4 | 8 | 8 / 79 | 0.10 | 0 | 0 | 0.44 | 215 | [] |
| two asymmetric links, 12 MB/s and 1.5 MB/s | fixed 8 | 9.90 | 12.93 | 14.00 | 0.4 | 16 | 16 / 111 | 0.14 | 0 | 0 | 0.72 | 232 | [] |
| two asymmetric links, 12 MB/s and 1.5 MB/s | fixed 16 | 10.40 | 12.30 | 14.21 | 0.4 | 32 | 32 / 146 | 0.22 | 0 | 0 | 0.89 | 274 | [] |
| two asymmetric links, 12 MB/s and 1.5 MB/s | fixed 32 | 9.97 | 12.84 | 15.41 | 0.4 | 64 | 64 / 163 | 0.39 | 0 | 0 | 1.12 | 331 | [] |
| two asymmetric links, 12 MB/s and 1.5 MB/s | fixed 64 | 9.96 | 12.85 | 15.40 | 0.4 | 64 | 128 / 225 | 0.57 | 0 | 0 | 1.31 | 333 | [] |
| large file, per-connection 1 MB/s | conservative (pre-2.0) | 12.32 | 10.39 | 32.16 | 6.9 | 32 | 110 / 129 | 0.85 | 0 | 0 | 3.39 | 267 | [16] |
| large file, per-connection 1 MB/s | auto | 10.30 | 12.42 | 51.51 | 5.7 | 55 | 55 / 154 | 0.36 | 0 | 0 | 2.06 | 313 | [32] |
| large file, per-connection 1 MB/s | auto, learned start | 6.70 | 19.11 | 55.79 | 2.0 | 64 | 64 / 192 | 0.33 | 0 | 0 | 0.61 | 332 | [32] |
| large file, per-connection 1 MB/s | fixed 4 | 32.25 | 3.97 | 4.18 | 0.4 | 4 | 4 / 77 | 0.05 | 0 | 0 | 1.48 | 208 | [] |
| large file, per-connection 1 MB/s | fixed 8 | 16.32 | 7.84 | 8.12 | 0.4 | 8 | 11 / 87 | 0.13 | 0 | 0 | 2.80 | 214 | [] |
| large file, per-connection 1 MB/s | fixed 16 | 8.26 | 15.49 | 16.18 | 0.4 | 16 | 20 / 121 | 0.17 | 0 | 0 | 0.78 | 231 | [] |
| large file, per-connection 1 MB/s | fixed 32 | 4.24 | 30.17 | 32.51 | 0.4 | 32 | 32 / 129 | 0.25 | 0 | 0 | 2.78 | 265 | [] |
| large file, per-connection 1 MB/s | fixed 64 | 2.09 | 61.23 | 64.51 | 0.4 | 64 | 64 / 129 | 0.50 | 0 | 0 | 2.66 | 345 | [] |

## Stage 5: the origin's answer, and no dead searches (2026-10-01)

Measured with continuous streams on (`volt_boost_2_benchmark`, Auto / Auto
learned, MiB/s). Every source matched or beat the pre-streams numbers but
one: an origin answering 429 above four concurrent responses fell from
9.2 to 7.0. Its decision log showed the climb 4 → 8 refused, then a quarter
cut on every tick the throttle signal stayed on: 8 → 6 → 5 → 4 → 3. Some of
those ticks fell while a `Retry-After` it had already obeyed was running,
some while requests sent at 8 were still being refused.

| Source | Before | After `5b6fe51` |
|---|---|---|
| 429 above 4 concurrent | 7.02 / 7.09 | **8.92 / 8.91** |
| 32 MiB, 4 MB/s per connection | 16.52 / 16.60 | 16.65 / 16.77 |
| 128 MiB, 4 MB/s per connection | 33.00 / 44.23 | 33.18 / 44.21 |
| 128 MiB, 1 MB/s per connection | 18.09 / 38.54 | 20.16 / 44.22 |
| origin cap 12 MB/s | 11.92 / 11.89 | 11.95 / 11.96 |
| knee at 2 | 9.04 / 10.75 | 9.05 / 10.73 |
| 150 ms latency | 12.03 / 11.95 | 11.93 / 11.82 |
| two links, 12 + 1.5 MB/s | 12.82 / 12.76 | 12.81 / 12.74 |

The second change removes the bisect after a step down that lost in
proportion. On `knee8` (a line full at 8 connections) the search had gone
8 → 6 → 7 → 8, about 3.5 s at 7. It now goes 8 → 6 → 8, and completion is
unchanged within noise. The primary scenario is unchanged too: 32.75 s,
10 pairs.

## Advanced program: the start, remembered refusals, learning alone (2026-10-02)

Measured with `tests/advanced_benchmark.rs`, through a real 120 ms round
trip (`LatencyProxy`). Reports and raw runs are in
`VoltGet-experiment-results/21-…` (E), `22-…` (F) and `23-…` (G).

**The start (`initial_connections`, `2109d6d`).**
- Above 2 MiB a download starts at one connection per whole 1 MiB segment,
  up to eight (`START_MAX`). It was 2 under 16 MiB and 4 under 256 MiB.
- Under 2 MiB it is still one, and a remembered start still overrides the
  rule.
- A short download is over before Volt Boost has judged a level, so its
  start is the download.
- Measured against the old start, at 650 KB/s per connection on a 10.5 MB/s
  line:

| 4 MiB | 8 MiB | 32 MiB | 64 MiB | 128 MiB |
|---|---|---|---|---|
| −47 % | −40 % | −20 % | −12 % | −7 % |

- Costs:
  - the first download from an origin that takes fewer is refused;
  - an origin that penalises parallelism: +7 %;
  - fast paths split more, re-sending up to 4 % of a 16 MiB file;
  - on a line- or origin-capped path, the start of the file arrives at an
    eighth of the line, so a mid-size media file is previewable later
    (12 MiB at 2 MiB/s: 4.3 s instead of 1.1 s).

- **A fix this needed (`7080cd0`).** Every request in flight at the old
  level is refused when a step goes too high, and each refusal counted as
  one more link failure in a row. Starting at 8 against an origin that
  takes 2, six at once benched the only link, and the download stopped.
  A refusal that arrives while its link is parked is now the same answer:
  still pressure for the controller, but not another failure. An origin
  that refuses everything is still benched, one back-off at a time.

**Remembered refusals (`717156e`).**
- A 429, or a 503 with `Retry-After`, records the level the origin was
  still serving (`LearnedLevel::refused_above`), even if no level was
  judged.
- The profile keeps it per origin and link class (`Entry::refused_above`)
  until a download runs above it unrefused. A stale record (over 7 days)
  gives no ceiling.
- The next download starts no higher and holds there as a refusal in it
  would (`seed_ceiling`):
  - no step above it for `throttle_hold`;
  - never probed below it;
  - then one step at a time.
- Second download, against one without the memory:
  - `Retry-After: 5`: −45 %;
  - `Retry-After: 1`: −8 to −9 %;
  - refusals 4 → 0.
- The remembered level is the refusal *as observed*. It can sit one above
  the true limit, and it tightens on the next refusal.

**Learning only from what a download had to itself (`f794bb2`).**
- Measured: downloads sharing a line each judge a share of it (4–16 where
  one alone judged 16–32). Downloads sharing an origin that takes four were
  each refused above one.
- A link's levels are recorded only if no other transfer shared, while the
  download ran:
  - its origin, which counts across every link;
  - or that link.
- A download from another origin over another adapter still learns.
- Streams and debrid transfers count as possibly any origin. Torrents count
  as possibly on any link.

## Phase G: the causal pressure rule, attribution and the flight recorder (2026-10-14)

Program 06's D1 (a busy public origin, 200 MB): the level fell 32 → 24 → 18
→ 14 → 11 → 9 → 7 in six seconds while throughput *rose*, and one run took
42 s instead of 19–21 s. Three layers, all in the engine as it stood:

1. **Signal.** A continuous-stream request that delivers nothing for
   `max(3 × latency, 1 s)` is given back whole (`release_stragglers`) and
   recorded on its link as `Error::Timeout`, which `pressure_errors()` hands
   the controller as an error — on a link that was the download's only one
   and was delivering at the line. Above an origin's served width, every
   request beyond the width waits behind a worker and is such a request.
2. **Attribution.** Every level change reset the error count, so the late
   answers to requests the *previous* level had sent reached the threshold
   again at each new level: a cascade on stale evidence.
3. **Recovery.** An error cut held its ceiling for 30 s (doubling), and the
   "path faster" rule cannot lift an error ceiling, so a cut on a transient
   cost half a minute.

The fix tried in Program 06 (`f2d39c3`, absorb errors for one window after a
cut) regressed the protected `deg-watch` by +0.37 s [+0.10, +0.64] and was
reverted: on a link that really degrades, the unanswered requests *are* the
shed signal. Only what the link carries separates the two cases.

### The rule (`ControllerConfig::pressure_rule = Causal`)

* **Classified at the session.** A request given back whole on a link that
  committed bytes within the last second (`LinkState::delivering`) is an
  **unanswered request** (`on_unanswered`): counted, attributed, and never a
  failure of the link — its health, error count and failure streak do not
  move. On a link delivering nothing it is a failure as before (the dead
  adapter of `mw-dead`, the only path gone silent), and so are all hard
  errors (resets, connect and TLS failures, 5xx, stalls mid-body).
* **Attributed to the level that asked.** Each lease carries
  `level_epoch`, the controller's change count when the worker took it;
  whatever the request later says — an error or nothing — is counted
  against that level (`LinkState::pressure_at`). `LinkSignals` carries the
  cumulative `errors` and `unanswered` and, of each, those the current
  level's own requests drew (`hard_at_level`, `unanswered_at_level`).
* **Corroborated cuts.** Pressure is `error_threshold` (3) events since the
  level or its window started. Hard errors the level's own requests drew,
  with no pressure ceiling standing, cut at once — as before. Anything else
  (unanswered requests; late errors from an earlier level; a second cut
  under a standing ceiling) cuts only with a corroborating loss: the link's
  short-term rate (the last ≥ 500 ms, across levels) materially below what
  it carried before the episode (`material_change`, beyond the noise).
  Uncorroborated pressure is absorbed and logged (`Why::PressureIgnored`).
  So D1 holds; `deg-watch` (the link's rate falls eightfold) cuts at the
  same ticks as before; one failing connection among 31 healthy ones costs
  one cut, not one every three seconds.
* **Bounded recovery.** A cut driven by unanswered requests holds
  `throttle_hold` (8 s, doubling when the same answer repeats), not
  `ceiling_hold` (30 s). Any pressure ceiling is lifted early
  (`Why::PressureLifted`) once a whole window at the cut level passes with
  no pressure since the cut and every connection back at its own full rate
  (`per_connection ≥ 0.95 × free_rate`); the high-water level then comes
  back in one step, as after any pressure.
* **Rollback.** `PressureRule::Legacy` is the MP3 rule to the tick: the
  unit tests pin both, and with no unanswered requests the two decide
  identically on refusals, budgets, clamps and a burst of errors.

### The flight recorder

Each link's controller keeps its last 512 inputs and decisions
(`FlightTrace`: every `LinkSignals` tick, every budget, clamp and seeded
ceiling, with the decision and the level after it — about 50 KB a link).
`FlightTrace::replay` builds the same controller and feeds it the same
inputs; `replays_identically` is asserted in tests, and a decision taken in
a real download can be replayed, and judged, offline. `BoostReport::flight`
exports it; `FlightTrace::rows` is numbers, booleans and enum names only —
a test serialises it and asserts no other string can be in it. The test
origin gained `hold_above`: a worker-pool origin whose headers go out at
once and whose body waits for a worker, the shape of D1's origin.

Tests: `scheduler::boost::tests` (late answers, degradation at the new
level, one failing connection, a burst then recovery, the short hold, the
rules' identity, the recorder) and `tests/pressure.rs` (through the real
session: a worker-pool origin; the legacy rule collapsing below the width
and the causal rule holding it). Measurements: PERFORMANCE.md, Phase G.

## RC2: the request economy, and an origin's refusal (2026-10-15)

V2's S2 (`files.hexaqa.com`, 100 MiB on a Cloudflare edge,
`44-v2-restart-full-competitor/diagnostics/s2-voltget`): RC1 sent 40–70
Range requests for the file. The edge answered some of them `429` with
`Retry-After: 10`, every link parked for the whole wait (correctly: that is
what the header says), and with 0.1–27 MiB left nothing moved for 8–10 s in
4 of 5 runs. aria2, IDM and FDM, with fewer and longer requests, drew no 429.

`tests/rate_limit.rs` models that edge (`RateLimitRule`: more than 40
requests within 6 s blocks the client for 10 s) and reproduces RC1 locally:
51 requests, one block, 9.98 s with nothing moving, 16.4 s for the file.
The request pattern came from three places: 16 requests of 4 MiB at once
when the level stepped from 8 to 16; slivers left between placements of
different sizes (218 KiB, 576 KiB, 640 KiB…) fetched alone at the end; and
the tail's equal shares shrinking to 1 MiB and below. Fixed in the existing
scheduler, without a new controller:

* **Requests are sized by time.** `stream_request_size` takes the larger of
  the horizon (32 latencies) and `REQUEST_MIN_SECS` (4 s) of the
  connection's own rate; the equal share and the tail shrink still apply,
  down to `TAIL_REQUEST_SECS` (1 s) of the connection's rate (never below
  `min_chunk`). A near, fast origin used to get a request every 0.64 s per
  connection; now one in four seconds.
* **No slivers.** A request that would leave less than half a request in its
  gap takes the gap (`ledger::whole_if_sliver`).
* **Splits on the same link are worth a request.** `reclaim_economical`
  holds a split of a lease on the thief's own link to a second of one
  connection's time; another link's small lease (the slow-link straggler)
  is judged as before.
* **A refusal teaches.** Each distinct refusal on a link doubles its request
  economy (`LinkState::request_economy`: 1, 2, then 4): an origin that counts
  requests is asked less often from then on, so repeated throttling drives
  the request rate down instead of meeting the same wall.
* **Granted responses finish.** A refusal answers *new* requests: the level
  drops with `StandDown::AfterResponse`, not `Immediate`, and a link under a
  `Retry-After` gives nothing back to `release_stragglers` (its worker could
  not ask for the rest before the deadline). RC1 cut those responses and
  left nothing in flight for the whole wait.
* **Deadlines outlive the session.** `net::deadlines` keeps every deadline an
  origin set, per adapter and origin, for the process: a resumed or later
  session's probe sits a short wait out (up to 15 s, `PROBE_SITS_OUT`, since
  `075f796`) and then asks; a longer wait ends the probe with the time left
  (`ThrottledTooLong`, which the retry layer honours) without a request, and
  its links start parked. RC1 forgot it with the session: a download paused
  and resumed inside a `Retry-After` probed the origin early.
* **The UI says why.** While every link is parked, Volt Boost's reason is
  "The server asked VoltGet to wait N s before asking again.", not "Using a
  single connection."

Nothing here sends a request during a `Retry-After`, shortens one, or moves
a refused network's work onto another to get round it: each adapter honours
what the origin told its address (`each_network_honours_its_own_retry_after`).

Measured locally (one run each, production settings): the S2 edge model,
51 → 30–32 requests, no block, longest stall 9.98 → 0.41 s, 16.4 → 6.6 s;
a limit that will be hit whatever the client does (6 requests in 2 s),
36 → 19–22 requests, every `Retry-After` honoured, mean request 512 KiB
before the first block and 1.8 MiB after. Tests: `tests/rate_limit.rs`,
`scheduler::policy::tests` (time floor, tail floor, economy),
`scheduler::ledger::tests` (slivers), `net::deadlines::tests`.

## c9: request pressure is paced, not cut (perf/v2-speed-recovery, 2026-10-24)

**What was wrong.** Every `429` was read as the origin's answer to *how many connections* it takes. An origin that
limits the *request rate* (a reverse proxy's leaky bucket: a few requests at once, then one every few seconds, `429`
with no `Retry-After`) refused six of the eight requests a 100 MB download sent at first contact; the controller cut to
the two being served, the next two requests (sent together once the 2 s back-off passed) drew one more refusal and a cut
to one, and `refused_above = 1` was remembered for a week. Every later download from the origin, a resume included, ran
one connection (c8: B1 23.4 s and B4 29.1 s against 11–14 s for clients running three). The CLI traces are in
`65-perf-c6-resources/09-hetzner-ab`; the diagnosis in `66-perf-c9-request-pacing/DIAGNOSIS.md`.

**The split.** *How many connections* stays the controller's question. *When a new request may start* is a second
knob, `net::pacing`: one gate per origin and network for the whole process, shared by every download.

* **Opening.** An origin that has not refused is opened by acknowledgement: at most two requests await their response
  head at once, each `206` widens the window by one (`OPENING_WINDOW`, `OPENING_MAX`). Eight connections take about
  three round trips instead of two milliseconds, and a refusal while opening stops the opening there.
* **A refusal is classified** by the session where it lands (`RefusalKind`): one of ≥ 2 requests started within a
  second, while the origin kept serving, is **`Rate`**; a lone request refused while others are served is
  **`Connections`**; a lone request with nothing served is **`Cooldown`**. The burst travels with the request's gate
  ticket; what is served is the link's other responses in flight.
* **`Rate`**: the gate goes paced for that origin and network: a token bucket whose capacity is the burst the origin
  served, refilling one request per `INITIAL_INTERVAL` (2 s) when no wait was named; a further header-less refusal
  doubles the interval and empties the bucket; a `Retry-After` is the next admission time. The controller holds the
  level at the connections being served (`Why::Paced`; nothing is cut, `refused_at` is **not** set), freezes for
  `rate_hold` (2 s) instead of the throttle hold, and climbs **one connection per step** from then on, each new request
  admitted by the gate. The request economy applies (long requests). A paced gate is never loosened in the process.
* **`Connections`**: exactly the c8 behaviour (`quarter.min(served)`, `refused_at`, throttle hold, re-ask cadence,
  coordinator share), and it ends a paced climb: it is the stronger answer.
* **`Cooldown`**: freeze, no level change, nothing learned (c8 set `refused_at = 1` here).
* **Memory** (`perf_history`): `refused_above` only comes from `Connections` refusals. A paced origin's pace
  (`PaceEntry`: interval, burst, when first set) is kept beside the useful level and applied for `PACE_FRESH_SECS`
  (6 h) from when it was first set, then dropped, so the origin is approached as an unknown one again. A remembered
  pace seeds the gate with a full bucket (the next download opens the served burst at once, then paces) and the
  controller's one-step climb (`seed_paced`); it never imposes a connection ceiling.
* **Pause/resume**: the gate is process-wide, so a resume inherits the live bucket; the pause's `SessionLearning`
  carries the pace for the app's hint as well.

**Instrumentation.** `BoostReport` gains `pace_waits`, `pace_wait_total`, `rate_refusals`, `conn_refusals` and `pace`;
the debug log gains `refusal classified` (kind, burst, status, Retry-After) and the gate's `request pace set /
tightened / seeded` events (counts and durations only). The flight recorder records `seed_paced` and the refusal kind
(`FlightRow::refusal`), so a decision taken in a download still replays.

**Deterministic reproduction.** The test server gains `Behaviour::limit_req` (`LimitReqRule`: a leaky bucket, status
and optional `Retry-After`), beside the fixed-window `rate_limit` (blocks for a period) and `max_concurrent` (a true
connection limit). `tests/request_pacing.rs` holds the engine to: first contact with a rate limiter keeps the served
connections, learns a pace and no ceiling; a remembered pace opens the burst at once and provokes nothing; a connection
limit is still told apart and learned as `refused_above`; an origin that never refuses is opened within a few round
trips and never paced; two downloads share one origin's pace; a paused download resumes under the same pace.

## c10: a wait named is a cooldown, and a lone refusal on a paced origin tightens the pace first (2026-10-24)

**What c9 measured.** With the gate on, B1 (the leaky-bucket origin) came down from 23.4 s to 16.1 s and B3 improved,
but **B2 went from 8.7 s to 21.2 s and B4 from 29.1 s to 36.8 s** (`66-perf-c9-request-pacing/SCOREBOARD-c9.md`,
traces in `07-cli-diag`). Three readings were wrong, each visible in the engine's own trace:

* **B2.** The edge counts requests in a window and answers the probe's burst (8 → 16 at 1.75 s) with three `429`s
  naming `Retry-After: 10`. c8 waited the 10 s and came back at full width (8.7 s in all). c9 read the burst as `Rate`:
  after the wait it ran the gate's 2 s pace at seven connections, and the next download remembered the pace for six
  hours (22 s). An origin that names a wait has answered *when*, not *how often*.
* **B1.** After the opening (8 → 3) and three one-step climbs, a lone probe was refused at 9.4 s. c9 read a lone refusal
  as `Connections` whatever the gate's state: the gate dropped its pace, the next two requests went together, were
  refused as a burst, and the level fell 4 → 1 for the last seven seconds. On an origin already paced, a lone refusal
  means the pace is still too fast.
* **B4.** The resume's probe and its two verification windows (`verify_on_disk`, ENG-062) spent the paced origin's
  burst before any worker ran, so the resume opened at one connection. The resume then checks every committed block
  against its record anyway (`restored_checked`); the two sampled windows add nothing to that.

**The rules.**

* **`Cooldown` for a wait named.** One of a burst of requests refused with `Retry-After` while the origin served is
  `RefusalKind::Cooldown` the first time on the link, and for the refusals inside that wait. The gate
  (`Ticket::cooled_down`) admits nothing to the origin before the wait and then opens it again by acknowledgement
  (two requests per round trip until eight are served), at whatever level the download has; **no pace is set and
  nothing is remembered**. The controller's `Cooldown` branch is unchanged (freeze, no level change). A later burst
  with a wait named, once the first wait has passed, is `Rate` as in c9. An origin already paced keeps its pace, the
  wait becoming its next admission time (as before).
* **A lone refusal on a paced origin is `Rate` once.** The request's ticket carries whether the origin was paced when
  it was admitted (`Ticket::paced`). The first lone refusal on a paced origin doubles the gate's interval and holds the
  level (`Rate`); the second is `Connections`, as c9 read the first. `LinkState::lone_paced_refusals` counts them.
* **A resume checked block by block skips the verification windows.** When the resume state carries a block record
  this build reads, `verify_on_disk`'s two windows are not fetched (`Verdict::Unverifiable("block_record_checked")`):
  `restored_checked` compares every committed byte with what was written there, which is the stronger check, and the
  resume's workers get the origin's burst. *Corrected after c12:* only when a strong validator matches and the source
  was never found serving two versions under one identity (the Hybrid Integrity ladder). The block record proves the
  bytes are what was written, not that they are what the probe's path serves now: on weak evidence the windows are
  what tells two edges' versions apart (`tests/hybrid_integrity.rs`, *a single stream resumed over the other path
  starts over*, failing since c10 and first run in c12's whole suite). B4's Hetzner resume matches on a strong ETag
  and still skips them.

**Report.** `BoostReport::cooldown_refusals`; the debug log gains `request cooldown`. `tests/request_pacing.rs` gains
*a burst refused with a wait named is waited out and the level kept* (the fixed-window `rate_limit` rule with its
`Retry-After`), and the connection-limit scenario now expects the cooldown first, then the pace, then the ceiling
from the second lone refusal; `net::pacing` gains a unit test for the cooldown.

## c11: a lone refusal at the pace slows it and keeps the burst (2026-10-24)

**What c10 measured.** B2 came back to 8.9 s, but **B1 stayed at 15.7 s and B4 at 37.0 s**
(`66-perf-c9-request-pacing/SCOREBOARD-c10.md`). The benchmark profile held the leaky-bucket origin at a pace of
**4000 ms with a burst of one**. In B1's first round a lone, paced request was refused well after the opening; c10's
rule doubled the interval (as meant) and the gate also cut the burst to the requests served in the three seconds
around the refusal, less one. Under a pace those are the pace's own, one an interval, so the burst became one. The
pace lives in the process gate and in the profile for six hours: the next downloads from the origin (B1's second
round and both halves of B4, in the same app) had their probe spend the whole burst, and their first worker waited a
full interval behind it — 5.0–5.2 s to the first byte against about 1 s — and climbed one connection per 4.4 s.

**The rule.** `net::pacing` now learns which request was refused (`Ticket::burst`). On an origin already paced:

* a **lone** request refused (burst 1) says the pace is too fast: the interval doubles and the count is full, as in
  c10, and **the burst is kept** — it says nothing about how many requests the origin takes at once;
* a request refused **inside a burst** (burst ≥ 2) still lowers the burst to what was served around it, as before.

The first refusal (the opening) and the session's classification (`RefusalKind`; the first lone paced refusal is
`Rate`, the second `Connections`) are unchanged, and so are the cooldown for a wait named (c10) and the six-hour
expiry. Nothing is loosened: the interval only grows, and the burst only falls on a refused burst.

**Tests.** `voltget-testserver` gains `Behaviour::limit_req_sustained`, a second leaky-bucket rule judged with
`limit_req` (served only if every rule takes the request, counted in each only then, as a proxy applies two request
rules). `tests/request_pacing.rs` gains *a lone refusal on a paced origin keeps the served burst and the next download
opens it at once*: the `rate_limited` origin behind a sustained rule of one request per four seconds refuses a lone,
paced request about 7 s in; c10 learned `4 s, burst 1` and held the next download's first worker 4366 ms behind its
probe (`66-…/tests/c11-repro-on-c10.log`). `net::pacing` gains a unit test for the rule.

## c12: the probe's request is the first worker's, and one request per connection (2026-10-24)

**What the audit found** (`67-perf-audit/AUDIT.md` §5.1 item 1). VoltGet asked an origin far more often than IDM:
a separate one-byte probe, then horizon-sized pieces before any refusal (31–66 requests per CDN download, 10–17 per
48 MiB at first contact with a limiter), where IDM's first request is data from byte 0 and each connection asks
once. On a paced origin every request waits for the pace, and the probe spent one of the remembered burst's two
tokens, so one data connection ran for the first 4.4 s of B1's second round and of each B4 half.

**A. The probe's request is the first worker's.** A segmented download's probe asks for the first bytes it needs:
`bytes=0-` for a new download, the first gap of its resume record (`bytes=X-Y`) for a resume, so no byte it has is
sent again. The answer is checked as the one-byte answer was (status, identity, validators, coding) and as any range
response is (`validate_partial_response`: start, end, length). A `206` comes back with its body unread
(`probe::http::HeldResponse`). The run leases it before any worker asks (`ChunkLedger::acquire_at`, `stage_head`):
a resume's gap whole, a new download's first request its share. The link's first worker reads it in `fetch_range`
through every check a range response gets, and stops at its lease's end like a split victim. The probe passed the
origin's gate, so nothing is asked twice; it holds one connection of the global and per-origin caps from the probe
on (only taken when the caps have room at once, else the one-byte probe), and `set_origin_permits` moves that to the
host a redirect landed on, or lets the response go. An answer other than a part from that byte (`200`, `416`) is
asked again with the one-byte probe, so an origin is classified exactly as before. The Add dialog's probe
(`probe_http_at_once`) and a preparation over its connection (`prepare_over`, which may start from its prefetched
prefix) keep the one-byte probe; FTP too. A held response is let go unread when the run starts more than 10 s later,
its first byte is already written, or the volume cannot hold the rest of the file (then the origin sends no more
than that response had in flight: about 0.75 MiB on loopback, never the file).

**B. One request per connection from the first request** (`next_request_size`). On a download that runs on one link,
each connection asks once for its share of what is free (`RequestSizing::Share`), as only a refused origin did before.
Whole shares tile the free space from its start (no midpoint placement); an origin that never refused still holds no
request past `max_chunk` (32 MiB: a 100 MB file's shares are well under it), and a share cut to it is placed as before,
so its connection goes straight on through its own part (boundary witnesses included). Idle workers are counted by
open leases, so the staged first request counts. On a paced origin a request that is not the first of its burst
(`Ticket::burst`) shares what is free only with the burst's requests still to come. Two or more links keep the
horizon, each link's requests sized by its own rate.

**E2. Splits at their cost** (`split_terms`, `policy::SPLIT_TURNAROUNDS`). With one request per connection the end of
the download is all splits. On an origin that never refused a same-link split is worth three of the link's request
turnarounds of the victim's time, never more than the half second it was. Refused origins keep their economy.

**INFO summary.** Every finished segmented download logs one `download summary` line at INFO: requests, connections,
protocols, how each request was left (`TransferReport::ends`: exact, short, tail taken, above the level, lease lost,
stopping, commit refused, failed), splits, releases, redundant bytes, tail, idle connection time, pace waits,
refusals and the disk's timing. The app's log file keeps it.

**Measured locally** (`66-perf-c9-request-pacing/tests/c12-measure-c11engine.log` against `c12-c12d-full.log`):

| Scenario (`tests/request_economy.rs`, `tests/request_pacing.rs`) | c11 | c12 |
|---|---|---|
| CDN, 64 MiB, 8 connections | 32 requests, 5.94 s, tail 724 ms | 8 requests, 5.71 s, tail 492 ms |
| Flows that wander, 80 MiB | 32 requests, 4.72 s, tail 703 ms | 10 requests, 4.51 s, tail 485 ms |
| First contact with a request limiter, 48 MiB | 11 requests (2 refused), 13.58 s | 8 requests (1 refused), 8.08 s |
| Resume under a 4 s / burst-2 pace (B4's half), 33 MiB missing | one-byte probe + 1 worker, then +1 per 4.4 s; 11.50 s | the first gap + 1 worker at once; 6.36 s |
| Next download after a lone refusal (pace 4 s / burst 3) | 11.02 s | 4.92 s |

**Tests.** `voltget-testserver` records each request's `Range` and connection (`RequestRecord::{range, conn}`), makes
virtual bodies a piece at a time (a probe to the end of a 5 GiB one asked for all of it), and its
`omit_validators_on_ranges` counts `bytes=N-` as a probe's request. New `tests/request_economy.rs`, written first and
failing on c11's engine (`tests/c12-measure-c11engine.log`). Tests that took "the probe" to be a one-byte span count
the preparation's request by its `Range`; tests that timed a resume from after its preparation time it from before;
tests whose mechanism needs several requests per connection (pool reuse, Windows sign-in reuse, boundary witnesses
on a segmented restart) cap `max_chunk`; the window-cooldown fixture trips at c12's own opening.

## c13: a slow flow on the only link keeps its work, and a step down that cuts nothing measures nothing (2026-10-26)

**What B5 showed.** Since c12 each connection on one link asks once for its whole share. B5 (cdn.kernel.org, 134 MB,
HTTP/2, 16-32 connections) then ran 41-95 requests a download with 11-47 straggler releases and 6-30 splits, and
received 1.10-1.17 times the file where IDM received 1.05-1.07 (`66-perf-c9-request-pacing/SCOREBOARD-c12*.md`, the
GUI logs' `download summary`). The merged build's one valid B5 under competing traffic on the line made 141 requests:
66 releases, 33 splits, a peak of 32 connections over 12 level changes, a 12.3 s tail (`00-isolation-mrg`).

**1. On the only link, nothing is released for its rate** (`boost_tick`). With whole shares a request's future is
about the download's remaining time at its own rate, so any flow at under half the others' rate was a straggler. Its
future was given back, and its own worker, at the end of its lease, continued from there (`Placement::Continued`), on
the same connection: a cut, what was on the wire thrown away, a request, and the same flow. ENG-044 had stopped this
for one connection; c13 stops it for every level while only one link takes work. A slow flow's work moves to a
worker that has none, by the end's splits and tail takeovers, priced at what they cost. A silent request is still
given back, a preview's start is judged as before (it needs a second link to be outpaced), and with two links
everything is as before: there the future goes to the other link.

**2. A crowded window decides nothing upward** (`ConnectionController::crowded`). A level lowered "after the
response" keeps its connections until their responses end, and a whole-share response often ends with the download.
The level fallen back to was then measured with the rejected level's connections, and the two samples differed only by
the noise between them; a lucky window took the rejected level back (`Remeasured`) and the next step went higher:
8 -> 16 -> 24 -> 36 -> 54 on a 1 MiB/s link (`66-.../TEST-FIXES.md`, source_refresh j). A measurement during which more
connections were running than the level now never takes a step up (`Remeasured` up, `PathFaster`), never earns a
probe, never counts as a rise for the drift rule, never lifts a pressure ceiling early and never sets the
per-connection rate. Downward rules are unchanged. Nothing is cut to make the level take effect: on a line-bound path
the extra connections cost nothing that cutting them would not cost more.

**3. A wire kept at a stale rate is cut again** (`reclaim_economical`, F2). A straggler released while its 200 ms
rate window still held the bytes from before its collapse kept a wire priced at that rate (26-33 KiB at 0.7-0.9 MB/s,
where a 10 kB/s flow has 16 KiB). Under two wires a takeover was refused ("at least a socket read past the wire"), and
the rest trickled for 1-1.7 s at the end of one fragmented resume in eleven. A tail takeover now also takes what lies
past the victim's present wire when that part pays for its own request by F2's own rule (at the victim's rate it
would come more than `STRAGGLER_FACTOR` times later than one turnaround and the thief's time for it). A victim keeping
pace keeps it; the size floor still holds wherever the old rule applies.

**Measured locally** (`66-perf-c9-request-pacing/tests/c13-mut2-full.log`; the same binary with each rule turned
off by `perf-scratch/c13-mutate.py` for the baseline):

| `tests/request_economy.rs`, line-bound CDN, 96 MiB at 11 MiB/s, flows uneven for seconds | a2c68a1's rules | c13 |
|---|---|---|
| time | 9.89-9.93 s | 9.77 s |
| requests (connections opened) | 59 (44) | 48 (33) |
| straggler releases | 11-12, 28-31 MB given back | 0 |
| bytes the origin sent | 1.003-1.004 x the file | 1.002 x |

**Tests.** `voltget-testserver` gains `Behaviour::flow_jitter`: each response's own pace varies on its own draws,
over periods of seconds, while the shared capacity stays steady (`rate_jitter` moves both). New:
`request_economy::on_a_line_bound_cdn_slow_flows_keep_their_work_until_a_worker_has_none`, the boost unit test
`a_level_fallen_back_to_while_its_old_connections_run_on_does_not_climb` (a line slowly losing capacity, connections
that never stand down: a2c68a1's rules take the rejected level back three times in 25 s, 8 -> 16 -> 24 -> 32) and the ledger unit test
`in_the_tail_a_wire_kept_at_an_old_rate_is_taken_once_the_rate_shows`. Each fails with its rule turned off.

## c14: on an origin remembered as open, the climb's step starts on room the first requests left; every cut is counted (2026-10-26)

**What a cut costs.** A response left before its end throws away what its origin had already sent past the cut:
the origin's socket buffer and the queue of the line in front of the client. The audit measured 0.4-0.95 MB a cut on
a real line (E4), where the engine prices one at a request's rate times its link's latency (`in_flight_at`, 57-210
KB in the same logs). Since c12 each connection on one link asks once for its whole share, so every byte is leased
from the first requests on, and a level step's new connections take their work by splitting live requests: each a
cut. B5 (HTTP/2, line-bound) received 1.09-1.13 times the file with c13 where IDM and FDM received 1.06-1.08; its
second round, which starts from the level the first one left, 1.12-1.15 in every build of sitting r13, each with a
step back that stopped 8 live requests at once (`above_level=8`).

**1. Room for the climb's next step, on an origin remembered as open** (`ConnectionController::climb_room`,
`LinkState::remembered_open`, `next_request_size`). Where an earlier download from the origin, over the same kind of
link, found its level and was neither refused nor paced (a start hint with no ceiling and no pace), and nothing here
has refused either, a connection asks for its share of all that is left at the level the link may run once the
first climb's next step is taken (the climb doubles the level), and never more than is free. The step's new
connections then start on free bytes: nothing live is cut. A connection whose request ends asks for its share of
what is left then, which also brings the requests' ends together. No room once the climb is over (a level held, a
knee, any pressure), on a paced origin, while frozen, or where the step would not pay back (judged on the link's
measured rate). The price: where no step comes, a connection asks twice.
**Not at first contact:** the room asked for again later doubles the requests a download makes, and an edge that
counts them refuses: `request_pacing`'s window (7 requests a 4 s window, then a 3 s wait) was tripped twice and the
origin paced (10.4 s against 9.0 s) with the room at first contact. B2's origin answers a burst with 429 and a 10 s
`Retry-After` (audit E1). At first contact c14 sizes requests exactly as c13.

**2. Every cut counted, and measured where it can be.** The INFO `download summary` adds `cuts=` (responses left
while they still owed bytes), `cut_estimate_bytes=` (the engine's price for them) and, over HTTP/2, `cuts_measured=`
and `cut_measured_bytes=`. An HTTP/2 response cut short is reset and its connection goes on; everything its origin
had sent of it arrives before the next response's head on the same TCP stream, so what the connection receives in
between, counted below TLS as the adapter counts it (`net::client::CountedIo`), is what the cut threw away
(`BodyInFlight::note_cut`, `InterfaceClient::cut_overshoot`). A cut whose connection carries no other request (most
of the end's) is counted when the connection is let go or the report reads the meter, with what had arrived by then.
A lower bound: bytes read before the cut and not yet taken by the worker are not in it. Over HTTP/1.1 a cut closes
its connection and the rest is never read.

**Measured locally** (`66-perf-c9-request-pacing/tests/c14-*.log`; c13's engine is the same tests with the engine
files put back to 090310a's, `perf-scratch/test-c14-dev.sh BASE=1`). B5's line (96 MiB, 1 MiB/s a response, an 11
MiB/s line, flows uneven for seconds) with a 512 KiB pipe past every response's read point
(`Behaviour::send_ahead`):

| | c13 | c14 |
|---|---|---|
| first contact (8 by size): bytes the origin sent | 1.057-1.059 x the file | unchanged (c13's sizing) |
| from a remembered 8: bytes sent | 1.111 x (22 cuts) | 1.030-1.046 x (7-11 cuts) |
| ... live requests split during the climb (8 -> 16 -> 32) | 8 at 1.69 s, 16 at 2.89 s | none |
| ... time, requests | 10.73 s, 46 | 9.97-10.07 s, 47-52 |
| from a remembered 16: bytes sent | 1.093-1.103 x (21-25 cuts) | 1.032-1.039 x (8-11 cuts) |
| ... live requests split at the 16 -> 32 step | 16 at 1.69 s | none |
| ... time, requests | 9.67-9.70 s, 41-44 | 9.18-9.46 s, 57-59 |
| `request_pacing`'s counting window (7 requests a 4 s window) | 9.00 s, 1 block | 7.27-7.30 s, 1 block |

What is left: the probe's own request, asked open-ended before the size was known, always ends cut where its share
ends (one pipe a download), and the end's splits (each at most what its victim still owed). The end's split rule is
unchanged: pricing it at the measured cost waits for real `cut_measured_bytes`.

**Tests.** `voltget-testserver`: `Behaviour::send_ahead` (bytes counted as sent ahead of what the body hands the
connection, never past the response's end, charged to the shared line when a cut throws them away) and
`ServedSpan::sent_end`. New: `request_economy::from_a_remembered_eight_the_climbs_step_cuts_no_live_request`,
`from_a_remembered_level_the_origin_sends_little_past_what_the_download_keeps`,
`over_http2_what_a_cut_threw_away_is_measured` (with `--features test-trust-roots`), and the boost unit test
`the_climb_leaves_room_for_its_next_step_until_it_ends`; the summary test asks for the new fields. The first two
fail on c13's engine; `request_pacing::a_burst_refused_with_a_wait_named_is_waited_out_and_the_level_kept` fails
with the room at first contact.
