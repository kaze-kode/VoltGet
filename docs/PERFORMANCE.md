# Performance and resources

What VoltGet was measured to do, and under which conditions. Every number
here was measured; nothing is extrapolated. Where a measurement needs
hardware or a network this work did not have, it says so instead.

## A+B program, B17 and B20 (2026-09-25): the Vault at scale, and before and after Stage B

### B17: the Vault at 10,000 downloads

`cargo test --release -p voltget-app-api --test scale -- --ignored --nocapture --test-threads=1`.
The library of the B1.1 test (10,000 downloads, nine in ten finished) with
two tags on every download from 1,000 distinct ones, 200 rules, 500 watched
addresses (the most VoltGet keeps), three years of analytics and a journal
of 480,000 events (34.4 MiB over 60 daily segments). Release build, this
machine.

| Operation | Time |
|---|---|
| Start, with all of it | 548 ms |
| Search by words (median of 10) | 17.6 ms |
| Search by tag (median of 10) | 15.0 ms |
| Everything grouped by tag | 19.9 ms |
| By domain, grouped by month | 13.6 ms |
| Duplicates of one address | 18.6 ms |
| Tag 1,000 downloads at once | 76.6 ms |
| Test 200 rules on one address (median of 20) | 0.1 ms |
| Analytics over 30 days / 1,095 days | 3.2 ms / 10.1 ms |
| Journal: newest 200 events | 3.0 ms |
| Journal: one download's events, every segment read | 57.8 ms |
| Journal: size and span | 0.2 ms |
| Retention cut from 60 days to 7, pruned | 76.2 ms |
| A save (median of 5) | 80.4 ms |
| Private memory, from start to end of the run | +51.8 MiB |

**What it found.** The first run failed its own check: a shorter journal
retention was adopted but applied only when the next day's segment opened,
so cutting 60 days to 7 dropped nothing (30 s timeout, 60 segments left).
It is applied at once now (`journal.rs`, with a unit test that fails
without the fix). The migration test found two more (`MIGRATION.md`).

**MP3 Phase P (2026-10-13), P-35.** The same test, in rotated rounds
against the MP3 starting engine (`f0bccb6`), found the integrated V1.0
source slower:
* Vault start +3.2 %;
* +10.6 MiB held;
* the library 7–10 % slower to build.

A download record had grown to 3,416 bytes inline: the Torrent program's
torrent state (688 bytes) and a media output (232) were inline in every
HTTP download. Every save clones every record.

They are boxed (`ebfd5fd`), which makes the record 2,512 bytes; the store on
disk is unchanged. After the fix, against `f0bccb6`:
* Vault start 568.4 against 568.3 ms;
* a save 80.0 against 80.5 ms;
* memory 34.0 against 31.8 MiB.

the development records has the method.

Still open, and the same at Phase N: adding downloads to a large library
grows quadratically (5,000 / 10,000 / 20,000: about 1.8 / 6.5 / 25.8 s). A
name-collision check collects every destination for each new download.

### B20: before and after Stage B

The same two measurements as at the Stage A gate, on the same machine,
the same day.

**The download path** (`test-support/bench/competitive.mjs`, VoltGet's
release CLI against `bench_origin` on the LAN address; medians of three;
SHA-256 right every time). Stage B changed the engine only to add checksum
algorithms and source identity, and the numbers stay within the spread
between runs:

| Scenario | Stage A gate (MiB/s) | After Stage B (MiB/s) |
|---|---|---|
| large (256 MiB, 4 MiB/s per connection) | 42.8 | 40.1 (runs 37.6 to 43.0; before, 36.7 to 43.2) |
| latency (64 MiB, 150 ms per response) | 9.0 | 8.8 |
| capped (128 MiB, 12 MiB/s at the origin) | 11.2 | 11.1 |
| cuts (64 MiB, every response cut at 2 MiB) | 13.5 | 13.4 |
| single (32 MiB, no ranges) | 3.7 | 3.7 |

Peak working set stayed at 17 to 24 MiB, as before.

**The Core under a long mixed load** (the A12 soak: 30 rounds of five HTTP
downloads, one FTP download and fifty watch looks, with 300 watches and a
quota; debug build). Stage B adds the Vault's observer, the journal and the
roll-up to every download:

| Measure (rounds 8 to 30) | Stage A gate | After Stage B |
|---|---|---|
| Round time | 5.9 to 6.1 s | 5.6 to 5.8 s |
| Handles | 275 to 279 | 289 to 291 |
| Private bytes | 32.9 to 34.9 MiB | 26.0 to 28.7 MiB |

Level through the run in both: a dozen more handles, held flat from the
first quarter to the end (the journal's open segment and writer are part of
it; the rest were not traced one by one), and less memory, most likely the
compact store (B1.1). Round time did not grow.

**The store** (B1.1, 10,000 downloads, release): a save went from 220 ms to
60 ms with the compact store and coalesced saves, and is 80 ms with the
Vault's fields in every record; start is 548 ms with the whole Vault
(`PERSISTENCE.md`).

## A+B program, A5 (2026-09-25): after the engine fixes

Release build, same machine and synthetic origin as below, run one
benchmark at a time (`--test-threads=1`; running them together skews every
number). Average useful MiB/s.

`cargo test --release -p voltget-core --features test-trust-roots --test volt_boost protocol_and_failure_benchmark -- --ignored --nocapture --test-threads=1`

| Scenario | 1 | 4 | 8 | 16 | 32 | 64 | Auto | Auto: peak conns, churn, errors, peak working set |
|---|---|---|---|---|---|---|---|---|
| tiny files, 20 x 256 KiB, 4 MB/s per connection | 2.2 | 2.2 | 2.2 | 2.2 | 2.3 | 2.3 | 2.2 | 0, 0.50, 0, 14 MiB |
| HTTP/1.1, 64 MiB, 4 MB/s per connection | 3.9 | 15.2 | 27.6 | 52.9 | 93.8 | 133.6 | 19.4 | 8, 0.15, 0, 83 MiB |
| HTTP/2 over TLS, 64 MiB, 4 MB/s per stream | 3.9 | 14.9 | 27.5 | 51.7 | 92.7 | 134.9 | 18.8 | 8, 0.14, 0, 89 MiB |
| through an HTTP proxy, 64 MiB, 4 MB/s per connection | 3.9 | 15.1 | 28.0 | 51.5 | 93.6 | 135.3 | 19.6 | 8, 0.15, 0, 89 MiB |
| 503 above 4 concurrent, 3 MB/s per connection | 2.9 | 11.3 | 3.7 | 3.4 | 3.2 | 3.5 | 8.8 | 4, 0.16, 4, 72 MiB |
| loss: 6 connections stall, 4 MB/s per connection | 0.5 | 2.4 | 9.9 | 9.9 | 10.0 | 9.8 | 3.1 | 16, 0.22, 4, 92 MiB |
| every response cut at 1 MiB, 4 MB/s per connection | 3.5 | 14.2 | 27.4 | 51.6 | 92.4 | 138.5 | 19.4 | 8, 0.39, 21, 90 MiB |

Full rows (time to peak, churn, CPU, working set, handles) are in
`target/volt-boost-bench/a5.md`.

`volt_boost_2_benchmark`, re-run after the same fixes:

| Scenario | 1 | 4 | 8 | 16 | 32 | 64 | Auto | Auto, learned | pre-2.0 |
|---|---|---|---|---|---|---|---|---|---|
| 32 MiB, 4 MB/s per connection | 4.0 | 15.6 | 28.8 | 58.2 | 104.6 | 103.6 | 15.4 | 15.7 | 14.3 |
| 128 MiB, 4 MB/s per connection | 4.0 | 15.5 | 31.3 | 58.5 | 113.5 | 213.4 | 31.7 | 40.7 | 24.8 |
| 128 MiB, 1 MB/s per connection | 1.0 | 4.0 | 8.0 | 15.9 | 31.6 | 62.0 | 13.0 | 19.8 | 10.8 |
| origin-total cap 12 MB/s | 11.9 | 11.7 | 11.8 | 11.8 | 11.8 | 11.7 | 11.7 | 11.8 | 11.8 |
| origin slower above 2 connections | 11.8 | 5.9 | 3.0 | 1.5 | 0.8 | 0.4 | 8.9 | 10.6 | 7.9 |
| 150 ms latency, 4 MB/s per connection | 2.7 | 9.5 | 19.1 | 36.0 | 68.3 | 69.1 | 7.9 | 8.7 | 7.8 |
| 429 above 4 concurrent, 3 MB/s per connection | 3.0 | 11.7 | 4.0 | 3.7 | 3.2 | 3.2 | 8.9 | 9.0 | 8.6 |
| two links, 12 and 1.5 MB/s | 13.4 | 13.3 | 13.1 | 12.3 | 12.8 | 12.9 | 13.2 | 13.4 | 13.3 |

Multi-WAN aggregation (synthetic, loopback aliases): 99.0 % (12 + 1.5 MiB/s),
99.2 % (10 + 5), 99.2 % (8 + 8).

What changed, and why:

* **Tiny files: 440 ms → 110 ms each.** The supervisor used to sleep a whole
  400 ms tick before noticing a download had finished; it is now woken by
  the last commit (`8e7e128`). 20 files of 256 KiB: 8.8–9.2 s before, 2.2 s
  now, at every level.
* **Cut responses: Auto 4.5 → 19.4 MiB/s.** Responses that broke after
  delivering 64 KiB or more were counted as overload and made Auto step
  down; they no longer are, and are followed at once (`47a2287`, `8e7e128`).
* **Pinned above a 429/503 limit no longer fails.** A link that is still
  delivering is not benched by an error streak, so 16–64 pinned connections
  against an origin allowing 4 now finish (3.2–3.7 MiB/s) where they failed.
  Auto keeps 76 % of the best level against it.
* **A weakness this run shows:** when the *first* responses stall (the
  "loss" row: six stall in a row), Auto spends ~20 s where 8 or more pinned
  connections spend 6 s — it has few connections open while each stall
  waits out the 6-second lease takeover. Pinned levels meet the same six
  stalls in parallel. Not changed in this program; recorded as open.
* **Where more connections always pay** (every connection throttled,
  nothing pushing back), a pinned 32 or 64 still beats Auto on a short
  download — the climb has a cost, deliberately (see below). HTTP/2 and a
  proxy cost nothing measurable over HTTP/1.1 at these rates; HTTP/2 used
  about three times the CPU at 32–64 streams (1.05–1.11 s).

## A+B program, A12–A13 (2026-09-25): mixed long run, black-box baseline

### Mixed long run on the Core

`VOLTGET_SOAK_ROUNDS=30 cargo test -p voltget-app-api --test soak mixed -- --ignored --nocapture`
(debug build): 300 watched addresses, a 1 TiB monthly quota counting every
byte, and each round five 8 MiB HTTP downloads, one FTP download, and fifty
watches looked at again. Each round is forgotten and its files deleted.

| Measure | Rounds 8–30 |
|---|---|
| Round time | 5.9–6.1 s |
| Handles | 275–279 |
| Private bytes | 32.9–34.9 MiB |
| Failed looks | 0 of 1,500 |
| Versions fetched for an unchanged file | 0 (300 first versions, none after) |
| Quota counted | 1,278.8 MiB: every byte of 150 HTTP and 30 FTP downloads, plus the looks |

**What the first run found.** The first 30 rounds passed, but grew by about
one handle and 2 MiB of private memory a round (270 → 306 handles, 33 → 96
MiB). Taking the parts away one at a time (`VOLTGET_SOAK_SKIP=ftp,looks,
quota,watches`) left the growth with nothing but the HTTP downloads, and in
all of them the test still started an FTP test server each round.
`TestFtp` (and `TestMmsh`) dropped their listener's JoinHandle, which only
detaches the task: every one stayed listening with its file in memory. Both
stop on drop now. The Core itself was level throughout; the test's limits are
tighter now (16 handles, 16 MiB after warm-up) so a growth that size fails.

### Black-box baseline

`test-support/bench/competitive.mjs`: VoltGet's release CLI against
`bench_origin` on the machine's LAN address, measured from outside. Results,
protocol and an engine fix it found (a small last lease held by a link that
cannot reach the origin): the development records. No other download
manager has been run.

## Throughput stability sprint (2026-09-26)

`cargo test --release -p voltget-core --test throughput_timeline -- --ignored --nocapture --test-threads=1`
prints aligned timelines (origin sent, wire, committed, displayed,
connections, disk) for three origin shapes, at production settings. Before
and after the speed estimator and the noise-aware controller:

| Origin | Displayed speed before (p10–p90, CV) | After | Mean useful before | After |
|---|---|---|---|---|
| total capacity 10 MiB/s | 9.65–10.38, 0.031 | 9.97–10.02, 0.002 | 9.99 | 9.99 |
| 0.4 MiB/s per connection, total 9 MiB/s | 5.96–9.22, 0.258 | 7.11–9.04, 0.181 | 8.17 | 8.12 |
| the same, ±35 % every 250 ms | 5.77–11.51, 0.324 | 7.40–9.75, 0.206 | 8.18 | 8.22 |

(The "after" spread still includes the ramp and the controller's rare
probes; the middle 80 % of each run is measured.) In every run wire and
useful bytes matched to four decimals (wire/useful 1.0000): no redundant
traffic, no accounting gap, and commits kept pace with receives (durable
syncs 70–390 ms in total over 45 s runs, worst single write 6–52 ms).

`volt_boost_2_benchmark`, same machine, after both changes (MiB/s, Auto and
Auto learned; before in brackets from 2026-09-25): 32 MiB 4 MB/s per
connection 16.2 / 16.2 (15.4 / 15.7); 128 MiB 4 MB/s 32.3 / 39.8 (31.7 /
40.7); 128 MiB 1 MB/s 13.1 / 19.7 (13.0 / 19.8); origin cap 12 MB/s 11.7 /
11.8 (11.7 / 11.8); slower above 2 connections 8.9 / 10.7 (8.9 / 10.6);
150 ms latency 9.4 / 8.1 (7.9 / 8.7); 429 above 4 concurrent 9.2 / 9.1
(8.9 / 9.0); two links 13.1 / 13.3 (13.2 / 13.4). One run each: the 150 ms
row moved +19 % and −6 % in opposite directions, the rest within 3 %.
Multi-WAN aggregation (same day, earlier in the sprint): 13.20 / 14.84 /
15.75 MiB/s (13.24 / 14.78 / 15.72).

## Volt Boost: connection counts (closure Phase 27)

`cargo test --release -p voltget-core --test volt_boost volt_boost_2_benchmark -- --ignored --nocapture`

Release build, 24-thread Windows 11 machine, 2026-09-25, against the local
synthetic origin (`voltget-testserver`), which models one constraint per
scenario. Average useful throughput in MiB/s (file size over wall time);
"1…64" pin that many connections (a diagnostics setting that ignores
throttling by design); "Auto" is what ships; "learned" starts from what
the Auto run learned; "pre-2.0" is the engine before Volt Boost 2.0.

| Scenario | 1 | 4 | 8 | 16 | 32 | 64 | Auto | Auto, learned | pre-2.0 |
|---|---|---|---|---|---|---|---|---|---|
| 32 MiB, 4 MB/s per connection | 3.9 | 15.4 | 24.0 | 35.9 | 74.1 | 73.6 | 15.4 | 15.4 | 15.4 |
| 128 MiB, 4 MB/s per connection | 3.9 | 15.4 | 30.2 | 49.4 | 96.0 | 145.5 | 30.2 | 41.9 | 23.3 |
| 128 MiB, 1 MB/s per connection | 1.0 | 4.0 | 7.9 | 15.3 | 30.4 | 60.9 | 12.8 | 19.0 | 10.7 |
| origin-total cap 12 MB/s | 11.7 | 10.9 | 10.9 | 11.0 | 11.0 | 11.7 | 11.0 | 11.8 | 11.0 |
| origin slower above 2 connections | 11.1 | 5.7 | 2.9 | 1.5 | 0.8 | 0.4 | 8.6 | 10.2 | 7.7 |
| 150 ms latency, 4 MB/s per connection | 2.7 | 8.5 | 14.9 | 25.4 | 38.1 | 38.1 | 8.5 | 7.6 | 6.9 |
| 429 above 4 concurrent, 3 MB/s per connection | 2.9 | 11.5 | 3.6 | failed | failed | failed | 9.5 | 8.3 | 9.6 |
| two links, 12 and 1.5 MB/s | 12.8 | 12.8 | 12.8 | 12.3 | 12.8 | 12.8 | 12.9 | 12.9 | 12.9 |

Full rows (time, peak, time to peak, connections opened per request, churn,
errors, 429s, CPU, handles) are written to `target/volt-boost-bench/v2.md`;
the 2026-09-24 run is in `VOLT-BOOST.md`.

What this shows:

* **Against one connection**, Auto is 3.9× faster where every connection is
  capped (4 MB/s), 12.8× on the 1 MB/s origin (19× once learned), and 3.1×
  at 150 ms latency. Where the origin caps the total, every level ties.
* **Where more connections hurt**, Auto does not follow the fixed levels
  down: on the origin that slows above 2 connections it keeps 78 % of the
  best (92 % learned) while 64 connections get 4 %; on the 429 origin it
  keeps 83 % of the best while 16 or more connections fail outright.
* **The cost of Auto** is the climb: on a short download from an origin
  that rewards every connection, a pinned 64 finishes far sooner (145 vs 30
  MiB/s on 128 MiB). Auto never assumes that 64 is safe, for the reason in
  the row above; learning recovers part of the gap on the next visit to the
  same site.
* **Two links, one slow:** every mode lands at 12.3–12.9 MiB/s of a 13.5
  MiB/s total: the links are the limit, not the connection count.

The bench found one defect: a link benched for repeated 429s could end the
download with "integrity check failed" instead of the origin's refusal.
Fixed in `b911e6b`, with a regression test.

Against a real server: built in (`VOLTGET_REAL_URL`), **not run**. It
downloads a large file from a third-party server once per mode, which needs
the user's go-ahead.

## Multi-WAN aggregation (closure Phase 27)

`cargo test --release -p voltget-core --test volt_boost multi_wan_aggregation_benchmark -- --ignored --nocapture`

Two loopback aliases stand in for two links, each with a hard capacity at
the origin (`link_capacity_by_source`: more connections cannot exceed it).
The same 96 MiB file, Automatic mode, link A alone, link B alone, then both.
Efficiency is the combined rate over the sum of the two alone rates.

| Links | A alone | B alone | Both | Efficiency | Bytes A / B | Peak connections A / B |
|---|---|---|---|---|---|---|
| 12 + 1.5 MiB/s | 11.57 | 1.49 | 12.73 | 97.5 % | 85.3 / 10.7 MiB | 4 / 2 |
| 10 + 5 MiB/s | 9.67 | 4.96 | 14.46 | 98.8 % | 64.0 / 32.0 MiB | 4 / 4 |
| 8 + 8 MiB/s | 7.76 | 7.76 | 15.40 | 99.2 % | 48.0 / 48.0 MiB | 4 / 4 |

All three files SHA-identical. The work is split in proportion to each
link's capacity. The most uneven pair is the least efficient (97.5 %); the
cause of that 2.5 % was not isolated.

**What this is not:** a measurement of real links. Real uplinks add
different RTTs, NAT, ISP shaping, Wi-Fi retransmits and a mirror that may
treat two source addresses differently. The physical run (closure Phase 26)
is pending: see `MULTILINK.md`, *Physical validation of the current
engine*.

## Resources and long runs (closure Phase 28)

Measured on the running desktop app (debug build) by
`test-support/app-qa/full-app.mjs` (`APP-QA.md`): the app process's working
set, private bytes, handles, threads, CPU time and TCP sockets, and its
child processes.

### Start, stop, and the protocol run

| | |
|---|---|
| Start to a usable main window | 0.9–1.9 s |
| Quit (`app_exit`) to process gone | 0.1–1.1 s |
| Idle after start | 48–57 MiB working set, 10–12 MiB private, about 480 handles, 42 threads |
| 20 downloads running | 85 MiB, 40 MiB private, 818 handles, 53 threads, 33 TCP sockets |
| Child processes | the webview and its console host; FFmpeg only while it records, yt-dlp only while the helpers are checked at start |

### Long run: 1,500 downloads, then an hour idle

`full-app.mjs --only soak --soak 150 --idle 120`, stopped after 60 idle minutes: 150 rounds of ten 32 MiB
downloads (4 MiB/s per connection), each round forgotten and its files
deleted, a sample after 10 s idle; then samples every 2 minutes with nothing
to do. Every one of the 1,500 files was SHA-256 checked.

| Measure | Rounds 20–150 | Trend (least squares) |
|---|---|---|
| Handles | 696–710 | +1.5 per 1,000 downloads (noise) |
| Threads | 38–46 | none |
| Private bytes | 32.5–52.9 MiB | +7 MiB per 1,000 downloads, in steps |
| Open webview pages | 1 (the main window) | none |
| TCP sockets at idle | 0 | none |

Idle hour after the soak (samples every 2 minutes): working set 92.8–92.9 MiB, private 52.3–52.4 MiB, handles 687 falling to 678, threads 34 falling to 31, no TCP sockets, one page, and 8.6 s of CPU in 58 minutes (about 0.25 % of one core). Nothing grows while VoltGet waits.

**Where the memory goes.** The same rounds against the Core alone
(`voltget-app-api/tests/soak.rs`, an ignored test; a fresh test origin each
round) show private memory stepping from about 50 to 62 MiB by round 80 and
then holding at 62–63 MiB to round 150, with 250–252 handles throughout. That
is the shape of heap reuse settling, not of something kept per download; it
does not rule out a slow leak over many thousands of downloads, which a
longer run would.

**What the first long run found.** An earlier attempt showed 105 windows and
handles climbing by about 40 a round. The dev server had gone away; every
completion window opened after that showed an error page and could not close
itself. That was a harness fault (fixed in `ac2fb6a`), and it exposed a real
gap: the shell never closed a download's windows itself when the download
was removed. It does now (`eb3e1e4`); the page count above is the check.

Not run: an 8-hour run (the two and a half hours above were what the
program's timetable allowed), and the same in a release build.

## Continuous worker streams: the Stage 1 foundation (2026-09-30 – 2026-10-01)

**Status: activated together with Stage 2 (next section).** The
foundation is committed in `ad1aad5` on `perf/volt-boost-fast-start`,
behind `SessionConfig::continuous_streams`. It was off by default until
Stage 2 fixed the degradation case below, and has been on by default
since `4873071`. The app and the CLI use the default.

What it changes, with Volt Boost untouched: each worker keeps its
connection productive. A request is one reservation, sized by a latency
horizon (per-connection rate × 32 × request latency, 4–32 MiB by
default), and a request never crosses the next reservation. The next one
continues contiguously, takes over a neighbour that has delivered nothing
and been cleared to write nothing, or starts at the midpoint of the
largest free gap (the gap's start when nothing live runs into it). A
split never cuts below bytes a worker has been cleared to write. Parked
workers wake on events, not polls (1 s fallback).

`cargo test --release -p voltget-core --test stage1_benchmark -- --ignored --nocapture --test-threads=1`
with `S1_SCEN`, `S1_TRIALS` and `S1_ARMS` (see the file). Release build,
this machine, against `voltget-testserver` modelling one path per
scenario. Paired trials, base (the production loop) against stream, arm
order rotated from trial to trial; 95 % t intervals on the paired
difference. Every download was checked byte for byte.

### Primary: `user-rtt120-ttfb200`, 20 pairs

300 MiB, one link: 10.5 MB/s shared line, 0.65 MB/s per connection
±30 % every 250 ms, 120 ms RTT, 200 ms to the first byte.

| | Base | Stream | Paired Δ [95 % CI] |
|---|---|---|---|
| Completion, mean (sd) | 33.96 s (2.47) | 32.34 s (0.91) | −1.62 s [−2.67, −0.57] |
| Completion p50 / p95 | 32.55 / 36.88 s | 32.51 / 33.48 s | |
| Useful bytes in the first 10 s | 87.4 MB | 90.1 MB | +2.78 MB [+1.36, +4.19] |
| Range requests per download | 238.6 | 99.7 | −58 % |
| Idle connection-seconds | 66.6 | 19.2 | −71 % |
| Mean request span | 1.34 MB | 3.56 MB | |
| Useful rate when Volt Boost holds at 16 | 8.97 MB/s | 10.14 MB/s | +13 % |
| Completion when held at 16 | 36.57 s (9 runs) | 33.17 s (9 runs) | ranges do not overlap |
| Useful / origin-sent | 0.9996 | 0.9999 | |
| Process CPU | 4.08 s | 4.17 s | +0.09 s [−0.47, +0.64] |

A/A (base against itself, 10 pairs): +1.23 s [−1.47, +3.93], paired sd
3.77 s. Base completion is bimodal (Volt Boost holding at 16 or not), so
the mean gain is of the order of that noise. The gain is where the
connections are held: the held-at-16 cost falls from −14.6 % to −3.4 % of
the line. Not held, stream changes nothing (+0.17 s over 11 pairs).
Volt Boost held at 16 equally often in both arms (9 of 20).

### Secondary set, 5 pairs each

| Scenario | Completion Δ [95 % CI] | What it showed |
|---|---|---|
| `user-rtt40` (40 ms RTT, no first-byte delay) | −0.63 s [−1.64, +0.37] | requests −50 %; neutral to positive |
| `knee8` (1.4 MB/s per connection, line full at 8; 10 pairs) | −0.38 s [−2.87, +2.12] | 9.00 → 10.30 MB/s at 8 connections; no damage at the true knee |
| `hc-uncapped` (800 MiB, 1 MB/s per connection, no line cap) | −3.33 s [−5.67, −1.00] | level 64 reached in both arms (no 16-connection ceiling); +104 MB in the first 10 s |
| `mw-healthy` (two healthy links) | −0.75 s [−3.59, +2.09] | per-link useful bytes and rate per connection-second unchanged |
| `mw-dead` (second link never delivers) | −7.85 s [−23.2, +7.5] | 6.6 takeovers per run move 20.7 MB off the dead link; its reserved MB·s 1391 → 895 |
| `deg-live` (links swap speed at 1.5 s, in flight too) | −0.07 s [−0.13, −0.02] | per-link outcome equal to base |
| **`deg-watch`** (the same swap, new requests only) | **+0.91 s [+0.53, +1.28], slower in 5 of 5** | **the regression below** |

### The open regression: work already owned when a link slows

`deg-watch` is `volt_boost::f_allocation_follows_a_link_that_degrades`
as a benchmark: 40 MiB over two links, Ethernet 8 MiB/s and Wi-Fi 2; at
1.5 s they swap to 1 and 8, and only requests sent after the swap see it.
With streams, Ethernet holds 8.77 MB of reservations at the swap (base
2.16 MB), takes 3.70 s instead of 0.76 s to get down to one second of its
own work, and delivers 8.89 MB more than its capacity share (base 2.39 MB).
Completion is 1.36 s behind ideal instead of 0.44 s.

A bounded fix inside Stage 1 was tried once and **failed**: cap each
request at 6 s of its link's current per-connection useful rate.

| (6 s cap) | Result |
|---|---|
| `deg-watch`, 10 pairs | +1.04 s [+0.91, +1.18], slower in 10 of 10: no better |
| primary, 10 pairs | requests only −25 % and idle only −30 % against base (uncapped: −58 % / −71 %); mean request 1.87 MB (uncapped 3.56) |
| `deg-live` / `hc-uncapped` / `knee8` | pass / level 64 kept / neutral |

Why, from the rate and size recorded for each measured request:

* **deg-watch.** After the swap Ethernet sent only two newly sized
  requests. The rate sizing them still read 1.9–2.1 MB/s per connection
  (the link was now at about 0.26) because responses already in flight
  kept delivering at the old speed. The cap never bound. The loss is in
  work the link owned **before** the swap, which no rule for sizing new
  requests can reach.
* **Primary.** On a shared line a connection's useful rate is the line
  divided by the connections (0.46 MB/s here), so 6 s of it is about
  2.75 MB. The cap decided 41 % of requests and gave back most of the
  request and idle reduction.

The cap was removed. The open item is the **redistribution of future,
not-yet-received work already assigned to a path whose productivity has
changed**: that is Stage 2, not another sizing constant.

### Removed as inert: the continuation grace

A 1 s hold on the bytes after a request that ended exactly, so its worker
could continue into them. Across the primary and every secondary
scenario it protected 4,995 ends and deflected no placement, saved no
continuation, protected no byte and made no worker wait (workers come
back about 20 µs after their last commit). Removed; contiguous
continuation itself is unchanged and needs no wait.

**What this is not:** a measurement of real links. The paths are modelled on loopback. Raw logs, analyses, the
code as each run measured it, and the mutation results are kept outside
the repository in `VoltGet-experiment-results/05-stage1-continuous-streams`,
`06-stage1-closure` and `07-stage1-foundation-checkpoint`.

## Stage 2: future work leaves a request that falls behind (2026-10-01)

**Status: on by default.** Committed in `4873071` on
`perf/volt-boost-fast-start`, with `SessionConfig::continuous_streams` now
`true`. The Stage 1 foundation and this stage are the transfer path;
`false` is the earlier production loop, kept as the way back.

**The earlier loop is diagnostics only** (ENG-006, 2026-10-16). No
production or app path selects it: the desktop app, the CLI and every
app-api route use `SessionConfig::default()` (or a clone of the Core's,
which is that default), and nothing outside tests sets
`continuous_streams: false`. So the stream-mode rate pricing (F1/F2) is the
only pricing a user's download gets; the earlier loop's link-average pricing
is reachable only from an engine test that asks for it, to compare against.
Guarded by `session::tests::production_runs_continuous_streams` and app-api's
`the_core_runs_continuous_streams`.

The mechanism (`ChunkLedger::observe_rates`, `release_stragglers`):
* Each live request's own useful delivery rate is measured over windows of
  two Volt Boost ticks (800 ms by default). The first window after its
  first byte is not used: a response spends it ramping up.
* At each tick the download's expected end is its outstanding bytes over
  its aggregate useful rate. A request whose unclaimed future would take
  more than **twice** that, at its own rate, gives that future back. It
  keeps only what one of its responses has on the wire. Its worker learns
  through `claim` and asks again at once; any worker may take the freed
  bytes. Nothing received or cleared for a write moves, and a release
  smaller than the steal minimum is not made.
* A request that has delivered nothing at all is given back whole once it
  is overdue: three of its link's response latencies, at least 1 s, or
  2 s on a link never measured, and then only while another link
  delivers.
* While no request is moving at all, none counts as behind.
* The existing helper split (a worker with nothing free splits a live
  request) ranks victims by a request's own measured rate where it has
  one.

Why a straggler gives back everything rather than a share in proportion
to its rate: a rate measured under old conditions says nothing about a new
request. Measured on `deg-watch` (3 pairs, diagnostic): keeping a
proportional share, stream took 5.29 s against base 4.72 s; giving the
future back, 3.92–4.30 s.

Same harness and method as Stage 1 (base = the production loop; stream =
Stage 1 + 2). 95 % t intervals on the paired difference.

| Scenario (pairs) | Completion Δ [95 % CI] | What it showed |
|---|---|---|
| **`deg-watch` (20)** | **−0.68 s [−0.74, −0.61]** (Stage 1 alone: +0.91) | Ethernet down to ≤ 1 s of its own work in 1.55 s (Stage 1 3.70); its last byte 2.49 s after the swap (base 3.07); 10.9 releases, 13.9 MB per run; peak connections 18, as base |
| `deg-watch`, final code (10) | −0.74 s [−0.78, −0.69] | |
| `deg-live` (5) | −0.10 s [−0.14, −0.05] | Ethernet's excess over its capacity share 0.38 MB (base 0.50) |
| primary `user-rtt120-ttfb200` (20) | −1.44 s [−2.64, −0.24] | requests 233.5 → 89.1; idle connection-s 65.2 → 18.0; at 16 connections 8.90 → 10.17 MB/s; 0.8 releases per run |
| primary, final code (10) | +0.10 s [−1.14, +1.34] | requests −61 %; idle −70 %; process CPU +0.71 s [+0.07, +1.34] (first 20: +0.03) |
| primary, all 30 runs | mean 33.53 → 32.60 s; p50 32.31 → 32.62; p95 37.31 → 33.71 | Volt Boost held at 16 in 17 of 30 stream runs, 10 of 30 base |
| `hc-uncapped` (5 + 3 final) | −8.24 s [−21.9, +5.5]; final −4.32 [−7.86, −0.78] | **64 connections reached in every run**; at 64: 59.25 MB/s against 49.62; abandoned 21.7 → 2.9 MB |
| `mw-healthy` (5) | −2.22 s [−5.96, +1.53] | per-link contribution 169 / 146 MB (base 157 / 157) |
| `mw-dead`, final code (5) | −2.58 s [−6.15, +0.98] | dead link's reserved MB·s 1167 → 285; 47.6 never-delivered requests given back per run; sockets 43.6 → 84 (its workers retry) |
| `knee8` (5) | −3.37 s [−7.75, +1.01] | at the knee (8): 8.91 → 10.32 MB/s; no releases |

**Costs.** Each release closes its response's connection. On `deg-watch`:
+8.6 sockets per run, useful/sent efficiency 0.9963 → 0.9902, abandoned
+0.16 MB. On `mw-dead`: +40 sockets per run from the dead link's retries.

**Activation.** With streams on by default, the whole `voltget-core`
suite passed: 527 passed, 0 failed. The Multi-WAN tests take 16.5 s
instead of 6.4 s and pass. Raw logs, tables and code as measured are in
`VoltGet-experiment-results/08-stage2-dynamic-splitting`.

## Stage 3: transport reuse (2026-10-01)

Measured first, with streams on (Stage 1 + 2). The client's connection
ids and the origin's agree in every run:

| | Primary | High capacity | `deg-watch` |
|---|---|---|---|
| Sockets opened against peak concurrency | 34.95 / 34.8 | 72 / 64 | 29.1 / 18 |
| Reconnects per download (opened − peak) | 0.1 | 8.0 (base 3.2) | 11.1 (base 3.1) |
| Request end → next request sent | 0.00 ms | 0.00 ms | 0.00 ms |
| Request end → next useful byte | 332 ms | 352 ms | 0.8 ms |

Every connection is reused. The remaining reconnects come from Stage 2
releases and tail splits: an HTTP/1.1 response cut short closes its
connection. The 332 ms is one round trip plus the origin's first byte, the
turnaround HTTP/1.1 cannot avoid; Stage 1 pays it about 60 % less often.

**The 120 s connection age limit** (`ClientConfigOpts::max_connection_age`):
`long-4mb-rtt120-ttfb200` is 600 MiB on a 4 MB/s line at 0.25 MB/s per
connection, about 160 s. It was run with the limit at 120 s and at 1 h,
5 rotated pairs, streams on.

| | 120 s | 1 h | Δ [95 % CI] |
|---|---|---|---|
| Live connections retired for age | 19.2 | 0 | −19.2 [−28.1, −10.3] |
| Request end → next useful byte | 375 ms | 348 ms | −27.7 ms [−54.4, −1.0] |
| Connections opened | 76.2 | 56.6 | −19.6 [−48.5, +9.3] |
| Completion | 162.1 s | 160.1 s | −2.0 s [−6.2, +2.1] |

The limit retired every productive connection once and gained nothing.
Since `e9ad2c6` it is a 30-minute backstop: closure, the 15 s idle limit
and the request timeouts already handle dead or silent connections. On a
line-limited path the lost handshakes did not change completion. They
cost turnaround, and on a real TLS server a handshake each.

No pool redesign was needed. The per-interface, per-origin and
per-identity pool already keeps transports from crossing links, identities
or proxies. Raw logs: `VoltGet-experiment-results/09-stage3-transport-reuse`.

## Stage 4: request sizing by phase (2026-10-01): no change required

The sizing path already has phases. Measured before changing anything.
* **Warm-up** (no rate measured yet): an equal share,
  remaining ÷ (workers × 4), within 1–32 MiB.
* **Steady:** the latency horizon, per-connection rate × 32 × request
  latency, 4 MiB to `max_chunk`, never more than an equal share.
* **Tail:** sizes shrink inside the last 64 MiB.
* **Stage 2** corrects any request that outlives the conditions it was
  sized for.

Short and medium files on the primary's path, base against streams,
10 pairs each (`short-*` scenarios, `e0795d0`):

| File | Completion Δ [95 % CI] | Requests base / streams |
|---|---|---|
| 1 MiB | −0.00 s [−0.15, +0.15] | 1 / 1 |
| 4 MiB | −0.19 s [−0.42, +0.04] | 5 / 5 |
| 16 MiB | −0.09 s [−0.50, +0.33] | 19.2 / 19.7 |
| 64 MiB | −0.31 s [−0.72, +0.10] | 65 / 45 |

No phase showed a sizing loss:
* Small files are not cut up any further than before.
* Startup on a high-capacity source (32 MiB first requests, released later
  by Stage 2) is ahead of base in its first 10 s.
* The primary's mean request stays 3.8 MB, not the old 1.3 MB storm.
* 64 connections are still reached.

What makes a 4 MiB file slow on this path (6.5 s on 2 connections at
0.65 MB/s each) is the governor's size-based start, not request size.

Watch item: process CPU on the 64 MiB file was +0.44 s [+0.13, +0.75]
with streams. Raw logs: `VoltGet-experiment-results/10-stage4-range-sizing`.

## Stage 5: Volt Boost takes the origin's answer (2026-10-01)

Two governor changes, both measured first (`docs/VOLT-BOOST.md`, *Stage 5*,
`5b6fe51`):
* **A refusal is an answer.** On a 429 that answers a step up, return to
  the level the step left. Otherwise go to what the origin still serves.
  Only a new refusal cuts. On the 429 origin, Auto went 7.02 → 8.92 MiB/s.
  The stage harness `c429`, 10 runs per arm, went 6.5 → 5.2 s with streams
  and 6.1 → 5.2 s with base.
* **No bisect below a proportional loss.** The `knee8` search no longer
  spends time at 7, and completion is unchanged within noise.

Primary, 10 pairs, after the change: streams 32.75 s against base 33.80
(−1.05 s [−3.08, +0.97]). Requests −63 %, idle −73 %. At 16 connections,
10.05 against 8.90 MB/s. The other `volt_boost_2_benchmark` sources are
unchanged. Raw logs: `VoltGet-experiment-results/11-stage5-governor`.

## Stage 6: the endgame (2026-10-01): no material change required

Measured from 90 % and 95 % of the file committed to done, against what that
share would take at the rate the download reached it with (`tail90`,
`tail95` and their `_ideal`, `bd995fd`). Streams on, at `5b6fe51`:

| Scenario (pairs) | 90 → 100 % (ideal) | 95 → 100 % (ideal) | 95 %: streams − base |
|---|---|---|---|
| `deg-live` (5) | 0.47 s (0.43) | 0.26 s (0.22) | −0.12 s [−0.18, −0.07] |
| `deg-watch` (5) | 0.52 s (0.38) | 0.32 s (0.19) | −0.07 s [−0.14, +0.01] |
| high capacity (3) | 2.03 s (2.14) | 1.20 s (1.06) | −0.25 s [−0.98, +0.49] |
| two links, 8 + 1.5 MB/s (5) | 3.87 s (3.54) | 2.07 s (1.77) | −0.06 s [−0.53, +0.42] |
| primary (8) | 3.66 s (3.25) | 2.07 s (1.62) | +0.19 s [−0.17, +0.55] |

The end is within about one request turnaround of its ideal everywhere
(0.33 s on the primary's 120 ms / 200 ms path). The slow link of the
asymmetric pair does not hold the end. Streams end no worse than the
production loop, and better on the degrading-link scenarios.

**Measured and rejected: an equal-finish cap.** One primary run ended with
a single 0.65 MB/s connection carrying the last 0.6 s alone: a 1 MiB
request, the tail's floor, sent 1.3 s before the end. The candidate capped
each stream request at its connection's rate × (time until the download is
due − one turnaround), instead of the 1 MiB floor.
* Primary, 10 pairs: 95 → 100 % 2.03 s against 2.07 before. No change.
* `deg-watch`: +0.59 s [+0.40, +0.77] against base, where without it
  streams are −0.71 s [−0.86, −0.56]. On a 4-second download the whole
  transfer is "near the end": every request was cut short, the
  connections kept cycling, and Volt Boost peaked at 8 connections instead
  of 18.

Request size and the governor are coupled. A sizing rule has to be judged
on the scenarios the governor is sensitive to, not only on the one it
targets. The rejected diff is kept with the raw logs in
`VoltGet-experiment-results/12-stage6-endgame`.

## Stage 7: performance history and Instant Resume (2026-10-01)

**Found.** The per-origin profile (`perf_history`) already starts a link
where earlier downloads from that origin, over the same kind of link,
found the useful level. On a 1 MiB/s-per-connection origin a learned start
finished 128 MiB in 3.32 s against 7.08 s cold. A **pause** recorded
nothing, though. It ends the session in `Error::Cancelled`, and the profile
was only written from a finished download's summary. So a download paused
before any other from its origin had finished resumed cold, and climbed
again to a level it had already found.

**Changed (`cb40dc3`).** `SessionHandle::learned()` gives what Volt Boost
learned once a segmented run has stopped, finished or paused. A download
stopped but still wanted (paused, requeued, restarting) records it as a
finished one does: same bar of two judged levels, same salted hashing,
staleness and expiry. A cancelled download records nothing.

`instant_resume_benchmark`, 5 rotated pairs: a 512 MiB download paused 8 s
in, at 1 MiB/s per connection with a 32 MiB/s cap.

| Resume | Cold (before) | From the pause (after) | Δ [95 % CI] |
|---|---|---|---|
| Completion, same 311.8 MB | 11.60 s | 10.37 s | −1.22 s [−1.25, −1.19] |
| Useful MB in the first 3 s | 32.0 | 90.6 | +58.6 |
| 90 % of peak connections at | 4.41 s | 2.01 s | −2.40 s |

Not done: the per-download hint record and the parallel resume flow
proposed in STATUS §27–28. The per-origin record now covers the resume's
start. Raw logs: `VoltGet-experiment-results/13-stage7-instant-resume`.

## Stage 8: Preflight, reuse only (2026-10-01)

Scope chosen by the user: **no new network activity before a download is
confirmed**, only no work done twice.

**Measured first.**
* Preparing a download (resolving and probing its source) takes 0.58 s on a
  path of 120 ms round trips and 200 ms to a first byte. That is 23 % of
  what a 1 MiB download takes, 10 % of a 16 MiB one (`prepare_s`, `1c4e5f8`).
* The Add dialog already probes an address 450 ms after it is typed. Its
  clients were thrown away, and pressing Download probed again over new
  ones.
* A download moved to the category the origin's name implies, or renamed
  off another job's name, was prepared a second time from scratch.
* A dialog probe of an address typed over ran on to its own timeouts.

**Changed.**
* `2a3404e`: re-preparing onto another destination reuses the first
  preparation's answer (`prepare_probed`). A probe is repeated only when a
  partial file at the new destination could have changed how the source
  was resolved. Each of those downloads now probes its origin once.
* `d3912c9`: the dialog's probe keeps its clients for up to the idle
  timeout (15 s), and the download of that address is prepared over them
  (`prepare_over`). It is revalidated with one request, but over the open
  connection. A probe of an address typed over, or of a closed window, is
  stopped and let go.

| 10 pairs, streams on | Cold | From the dialog's probe | Δ [95 % CI] |
|---|---|---|---|
| `prepare` after pressing Download | 0.585 s | 0.331 s | −0.254 s [−0.260, −0.248] |
| Download → done, 1 MiB | 2.54 s | 2.23 s | −0.31 s [−0.40, −0.22] |
| Download → done, 16 MiB | 6.00 s | 5.76 s | −0.24 s [−0.44, −0.04] |

Not done, by choice: throughput probes, prefetched ranges and seeding Volt
Boost while the dialog is open (STATUS §25). Raw logs:
`VoltGet-experiment-results/14-stage8-preflight`.

### V1 (2026-10-17): the dialog prefetches the file's start (ENG-017, owner-approved)

The owner's V1 decision supersedes Stage 8's "no new network activity before
confirmation" for one bounded thing. While the Add dialog is open, after its
probe, the first min(4 MiB, size) of a file served in ranges with a version
(strong ETag or Last-Modified) is fetched into memory over the probe's
connection, inside the origin's connection cap. Never on a link not believed
unmetered, never while the origin holds the address off, never for a link
found on a page; 16 MiB for all dialogs together. Nothing is written or
counted as progress before Download; closing the dialog zeroes and drops it.
On Download the bytes are the download's start only when its own probe
finds the same size and version (`adopt_prefix`); a prefetch still running
gets up to 300 ms. A download that asks as the dialog asked is prepared from
the dialog's answer without asking again (ENG-019).

| 10 pairs, Stage 8 path (120 ms RTT, 200 ms TTFB) | Reuse only | With prefetch | Δ mean [95 % CI] |
|---|---|---|---|
| `prepare` after pressing Download | 0.33 s | 0.34 s | +0.006 to +0.013 s |
| Download → first MiB, 16 MiB / 64 MiB | 1.34 s | 0.34 s | −1.00 s [−1.01, −1.00] |
| Download → done, 1 MiB | 2.29 s | 0.35 s | −1.93 s [−1.98, −1.89] |
| Download → done, 16 MiB | 4.56 s | 4.50 s | −0.72 s [−1.31, −0.14] |
| Download → done, 64 MiB | 8.77 s | 8.53 s | −0.31 s [−0.50, −0.14] |

`stage1_benchmark`, `S1_ARMS=preflight,prefetch`; the prefetch itself ran
while the dialog was open, before the clock. Raw logs:
`VoltGet-experiment-results/47-v1-master-execution/p3-engine/eng017-bench`.

## Stage 9: Smart Multi-WAN (2026-10-01)

**Measured first.** Healthy links aggregate at 99.5–99.9 % of the sum of
their capacities (`multi_wan_aggregation_benchmark`), bytes in proportion.
The gap was an adapter that accepts connections and never answers.
Ethernet with a silent Wi-Fi (`mw-dead`) against Ethernet alone:

* completion +1.06 s;
* 10.7 MB less in the first 10 s, 1.6 s later to 90 % of the line;
* the silent link delivered 0 bytes but held 106 connection-seconds and up
  to 39 MB at once;
* it gave back 47 requests, recorded 0 failures, and was never benched.

**Changed.**
1. `4ea6af7`: a request given back unanswered counts as a link failure, so
   a silent link is benched. On `mw-dead`: 33.71 → 33.01 s (cost 1.06 →
   0.36 s); 19 connection-seconds, 14 requests. The degrading-link
   scenarios are unchanged, with 0 failures recorded.
2. `92d5217`: the adapter that answered the probe starts at the whole
   size-based level; the others keep their share. Paired against the even
   split, 5 pairs:

| Scenario | Completion Δ [95 % CI] | First 10 s | 90 % of the line |
|---|---|---|---|
| 8 + 1.5 MB/s pair | −1.39 s [−2.35, −0.43] | +7.0 MB | −1.20 s |
| `deg-watch` | −0.46 s [−0.55, −0.37] | — | — |
| Silent + live | within noise | +11.0 MB | −1.50 s (= live alone) |
| Healthy pair | within noise | +2.8 MB | −0.70 s |
| `deg-live` | +0.06 s [−0.05, +0.18] | — | — |

**Not changed, on the measurements:**
* per-link request horizons already exist (Stage 1);
* cross-link tail hedging would have at most about one turnaround to win
  (the last 5 % is within 0.2 s of ideal);
* concurrent mirrors would be a new feature: mirrors are failover sources
  today.

Raw logs: `VoltGet-experiment-results/15-stage9-multiwan`.

## Consolidated benchmark: the transfer-engine program (2026-10-01)

The engine before the program (`357ac66`, main) against the finished one
(`c00aff3`). Both run the same harness (`tests/consolidated_benchmark.rs`)
against the same test origin. One download runs per process, and the two
binaries alternate in rotated pairs. Every file was checked exact (280
downloads, 0 failures). Wait from pressing Download to done:

| Scenario (pairs) | Before (`357ac66`) | After | Δ [95 % CI] | Δ % |
|---|---|---|---|---|
| Silent adapter beside a live one (5) | 39.47 s | 31.92 s | **−7.55 s** [−7.68, −7.41] | **−19 %** |
| High capacity, 800 MiB (5) | 24.66 s | 21.49 s | **−3.16 s** [−4.54, −1.78] | **−13 %** |
| Link degrades (`deg-watch`) (10) | 4.70 s | 3.54 s | **−1.16 s** [−1.31, −1.00] | **−25 %** |
| Asymmetric pair 8 + 1.5 MB/s (5) | 36.40 s | 35.42 s | −0.98 s [−1.96, +0.01] | −3 % |
| 429 above 4 concurrent (10) | 6.13 s | 5.48 s | −0.66 s [−1.40, +0.09] | −11 % |
| Primary, 300 MiB on 10.5 MB/s (10) | 32.93 s | 32.30 s | −0.63 s [−1.79, +0.54] | −2 % |
| Healthy pair (5) | 32.08 s | 31.82 s | −0.26 s [−0.42, −0.10] | −1 % |
| Long, 600 MiB at 4 MB/s (3) | 161.03 s | 160.82 s | −0.20 s [−0.29, −0.11] | −0 % |
| Knee at 8 (5) | 31.51 s | 31.31 s | −0.20 s [−0.35, −0.05] | −1 % |
| 4 MiB (10) | 7.30 s | 7.13 s | −0.17 s [−0.31, −0.03] | −2 % |
| 64 MiB (10) | 9.60 s | 9.44 s | −0.16 s [−0.21, −0.11] | −2 % |
| 1 MiB (10) | 2.56 s | 2.56 s | −0.01 s [−0.01, −0.00] | 0 % |
| `deg-live` (10) | 4.48 s | 4.46 s | −0.01 s [−0.07, +0.04] | 0 % |
| 16 MiB (10) | 6.03 s | 6.05 s | +0.03 s [+0.01, +0.04] | +0.5 % |

**Where it comes from:**
* *Silent adapter:* Stage 2 releases, Stage 9 benching and the
  answered-adapter start. First 10 s 68 → 92 MB; 90 % of the line 7.9 →
  3.8 s.
* *High capacity:* streams and Volt Boost. First 10 s +42 MB; 90 % of the
  line 15.5 → 12.5 s.
* *Degrading link:* Stage 2 redistribution and the Stage 9 start.
* *429 origin:* Stage 5.
* *Line-capped paths:* they were already near the line, so the gain is in
  how the engine gets there. Requests −57 % on the primary, −66 % on high
  capacity, −44 % on the long download; 90 % of the line 14 % sooner on
  the primary.

**Costs:**
* Sockets rise where links misbehave: +96 % beside a silent adapter (its
  probation retries), +85 % on `deg-live`, +13 % on high capacity. A Stage 2
  release closes its connection.
* The 16 MiB file is 0.03 s slower (+0.5 %).
* CPU is unchanged within noise.

Not in these numbers: Stage 7 (a resume after a pause, −1.22 s on 512 MiB)
and Stage 8 (a download from the Add dialog, −0.25 s of preparation). This
harness measures one fresh download from the engine; it does not model
pausing or the dialog. Raw logs and tables:
`VoltGet-experiment-results/16-consolidated`.

## Advanced performance program (2026-10-02)

Seven areas, each measured before any change, on the finished
transfer-engine program (`21dd490`). The harness is
`tests/advanced_benchmark.rs`, through `voltget_testserver::LatencyProxy`:
a real round trip, a TCP window cap, a handshake round trip, and source
addresses kept. Runs are rotated pairs, every file is exact, and Δ is the
95 % CI of a paired t-test. Evidence is in
`VoltGet-experiment-results/17-…` to `24-…`.

| Area | Decision | Commit |
|---|---|---|
| A. HTTP/2 / HTTP/3 | **KEEP** HTTP/2 with 16 MiB windows; HTTP/3 **DEFER** | `a26f5d1` |
| B. Verified multi-source | **DEFER**: no measured bottleneck it solves | — |
| C. Disk and write pipeline | **KEEP** a correctness fix; sync beside the writer **REJECTED**; sparse files **DEFER** (product call) | `d529d63`, `cd73b5d` |
| D. CPU / hot paths | **NO CHANGE REQUIRED**; larger HTTP/2 frames **REJECTED**; frame coalescing **DEFER** | — |
| E. Short-file start | **KEEP** one connection per MiB, up to 8, with a fix it needed; costs below | `2109d6d`, `7080cd0` |
| F. Server-behaviour memory | **KEEP** remembered refusal levels | `717156e` |
| G. Multi-download | Learning guard **KEEP**, scoped; global scheduler **DEFER** | `f794bb2` |

**A. HTTP/2 flow control.**
- HTTP/2 used hyper's default windows: 2 MiB per stream, 5 MiB per
  connection. A window caps a connection at one window per round trip:
  about 8 MB/s at 250 ms.
- On a 100 MB/s line at 250 ms, HTTP/2 delivered 32 % less than HTTP/1.1
  in the first 5 s.
- With 16 MiB windows, against the old HTTP/2:
  - wait −0.75 s [−1.28, −0.23];
  - first 5 s +46 %;
  - 90 % of the line −1.66 s.
- No scenario was worse, and memory is bounded by window × connections.
- HTTP/3 is deferred. Nothing measured is limited by TCP; it would be a new
  transport, with its own handshake and its own UDP path through proxies.

**C. Disk.**
- Without the disk, the engine moves 4.2 GB/s over loopback. At 200 MB/s
  the disk costs −0.25 s on 1 GiB (4 %), and at 100 MB/s on 4 GiB the
  engine holds the line.
- **Fixed (`d529d63`):** a checkpoint promoted to durable what was written
  when its sync *returned*, which can include writes that queued behind the
  sync. It now promotes what was written when the sync was *asked for*.
- **Rejected:** syncing from a second handle. Writes took 26–159 % longer,
  because Windows holds writes during a flush, and 90 % of 4 GiB came 1.45 s
  later.
- **Deferred:** sparse files. Write time −48 to −63 % and no zero-fill
  stalls, but the up-front full-disk check would be lost.
- **Slow disk** (40 MB/s): the download follows it. Working set +111–172 MiB,
  bounded.

**D. CPU.** Engine CPU per GiB, at loopback speed:

| Protocol | CPU-s per GiB |
|---|---|
| plain HTTP | 0.48–0.64 |
| HTTP/1.1 over TLS | 1.46–1.94 |
| HTTP/2 over TLS | 3.04–3.54 |

- HTTP/2 hands each 16 KiB DATA frame to the per-chunk path: 65,546
  handoffs per GiB, 6.5–7× HTTP/1.1's.
- Advertising 256 KiB frames changed nothing: the sender chooses the frame
  size.
- HTTP/2 still moves 1.4 GB/s, and at 200 MB/s it was not slower than
  HTTP/1.1 (about one core). Coalescing frames would save CPU only, and it
  touches the commit path. Deferred.

**E. Start.**
- Above 2 MiB a download starts at `min(size ÷ 1 MiB, 8)`, against 2 under
  16 MiB and 4 under 256 MiB before.
- Measured at 650 KB/s per connection on a 10.5 MB/s line, 120 ms away:

| 4 MiB | 8 MiB | 32 MiB | 64 MiB | 128 MiB | 8 MiB over two links |
|---|---|---|---|---|---|
| −47 % | −40 % | −20 % | −12 % | −7 % | −28 % |

- Costs:
  - the first download from an origin that takes fewer is refused
    (+0.53 s to 90 % at `Retry-After: 1`), and F remembers it;
  - `f-contention` +7 %;
  - fast paths split more: up to 4 % of a 16 MiB file re-sent, twice the
    sockets on 128 MiB from a CDN;
  - the start of the file gets an eighth of a line-capped path: a 12 MiB
    file capped at 2 MiB/s is previewable after 4.3 s, not 1.1 s. This is
    a product trade-off, recorded in STATUS.
- **The fix it needed (`7080cd0`):** each refusal counted as one more link
  failure in a row. Six at once, from starting at 8 against an origin that
  takes 2, benched the only link, and the download stopped (3 of 5 runs).
  - A refusal while its link is parked is now the same answer: still
    pressure for Volt Boost, not another failure.
  - After it, 0 of 30 runs stopped the download.

**F. Refusals.**
- Second download from an origin that takes four, against one without the
  memory:

| `Retry-After: 5` | `Retry-After: 1`, 429 | `Retry-After: 1`, 503 |
|---|---|---|
| −45 % | −8 % | −9 % |

- Refusals 4 → 0 in each.

**G. Several downloads.**
- 2, 4 and 8 at once on one 10.5 MB/s line fill 81–84 %, 81–95 % and
  94–97 % of it. Four on a CDN fill 92 %.
- Losses:
  - four sharing an origin that takes four: 73–77 %;
  - one in nine four-download batches had a 20 s straggler;
  - eight at once spread their finish times over 6–22 s.
- A per-origin budget shared by downloads is architecture work, so the
  global scheduler is deferred.
- Learning is now kept only from what a download had to itself: no shared
  origin, and no shared link.

### Final regression: the program's start against its end

The engine at the program's start (`21dd490`, the build measured as
`c00aff3`) against `7080cd0`, on the consolidated benchmark's scenarios.
One download per process, rotated pairs, 128 downloads, every file exact.
Wait from Download to done:

| Scenario (pairs) | Before | After | Δ [95 % CI] | Δ % |
|---|---|---|---|---|
| 4 MiB (6) | 7.08 s | 3.58 s | **−3.50 s** [−3.69, −3.30] | **−49 %** |
| 64 MiB (6) | 9.42 s | 8.43 s | **−1.00 s** [−1.04, −0.96] | **−11 %** |
| 429 above 4 concurrent (6) | 5.32 s | 4.88 s | −0.44 s [−1.20, +0.32] | −8 % |
| Multi-WAN asymmetric (3) | 35.38 s | 35.07 s | −0.31 s [−1.28, +0.66] | −1 % |
| Primary, 300 MiB (5) | 32.72 s | 32.60 s | −0.13 s [−1.50, +1.25] | 0 % |
| Multi-WAN healthy (3) | 31.96 s | 31.86 s | −0.09 s [−0.38, +0.19] | 0 % |
| Long, 600 MiB (2) | 160.90 s | 160.85 s | −0.05 s [−3.53, +3.42] | 0 % |
| 1 MiB (6) | 2.56 s | 2.56 s | −0.00 s [−0.02, +0.02] | 0 % |
| Multi-WAN silent adapter (3) | 32.01 s | 32.01 s | +0.00 s [−0.23, +0.23] | 0 % |
| High capacity, 800 MiB (3) | 21.58 s | 21.68 s | +0.10 s [−1.13, +1.33] | 0 % |
| `deg-watch` (6) | 3.59 s | 3.71 s | +0.13 s [−0.26, +0.51] | +4 % |
| `deg-live` (6) | 4.48 s | 4.62 s | **+0.14 s** [+0.09, +0.18] | **+3 %** |
| 16 MiB (6) | 6.03 s | 6.35 s | +0.32 s [−0.81, +1.45] | +5 % |
| Knee at 8 (3) | 31.29 s | 31.90 s | +0.62 s [−1.87, +3.10] | +2 % |

**Costs:**
- Sockets rise where E starts more connections and a link then slows:
  16 MiB +64 %, `deg-watch` +82 %, `deg-live` +71 %. Each `deg` is 40 MiB
  over two links, now four a link, and a Stage 2 release closes a
  connection.
- They fall on long capped downloads: 64 MiB −42 %.
- CPU differs only on the healthy multi-WAN pair: +1.05 s [+0.10, +2.00],
  whole process, 3 pairs. Probably noise.
- Multi-WAN: no regression.

The harness uses plain HTTP and no app profile, so A, F and G are not in
these numbers. Evidence: `VoltGet-experiment-results/24-advanced-final-regression`.

## Post-Advanced closure (2026-10-02): the start of the file first, for a preview

Advanced E is kept. What it cost, a later preview on a line-capped path,
is recovered by a scheduler priority, only while a preview is asked for.

**How.** `SessionHandle::want_prefix(bytes)`; the app asks for the first
1 MiB when a preview is refused for want of it.
- Requests past the start give back their future and keep what one of
  their responses has on the wire (`ChunkLedger::yield_to_prefix`, the
  straggler release's rule).
- Their workers come back for a piece of the start each
  (`ChunkLedger::acquire_prefix`): what is missing shared among the
  connections the links run, at least 128 KiB a piece.
- Once the start is written, placement goes on as before.
- Ownership, commits, resume, work stealing, Multi-WAN and Volt Boost are
  untouched; free bytes are the only thing ever placed.
- A download nobody previews runs no new code beyond one check.

**Measured** (`preview_first_benchmark`, 5 trials a mode, rotated, every
file exact). "Start" is when the first MiB is written; `none` is what
every download did before.

| Scenario | none | asked at start | asked a second in (after the ask) | Whole file Δ: start, mid |
|---|---|---|---|---|
| 12 MiB, 2 MiB/s line (the app's scenario) | 4.28 s | **0.47 s** | 0.83 s | −0.005 s (ns), +0.023 s |
| 48 MiB, 4 MiB/s line | 2.75 s | **0.25 s** | 0.59 s | +0.008 s (ns), +0.019 s |
| 12 MiB, 256 KiB/s a connection | 3.98 s | **0.47 s** | 0.73 s | −0.27 s, −0.13 s (both ns) |
| 12 MiB, two links 1.5 + 0.5 MiB/s | 5.72 s | **0.81 s** | 1.75 s | −0.12 s, −0.33 s (both ns) |

- Asked mid-way, the whole file takes about 0.02 s longer (significant,
  under 0.4 %): the requests that gave back reconnect.
- Before Advanced E, the app's preview test offered the 12 MiB preview
  after 0.94–1.21 s; with E alone, 4.13–4.45 s; now 0.75–0.77 s, and
  0.47–0.49 s for a song (the restart test).
- Costs: asked at start, +7 requests and no extra sockets. Asked mid-way,
  +6 to +12 requests, +4 to +7 sockets, +0.06 to +0.15 MiB sent beyond the
  file.
- Two links: a piece on the slower link holds the start up (0.81 s, not
  0.47 s). Pieces sized by each link's rate are deferred.

**Normal downloads are unchanged.** Engine before (`7080cd0`) against
after, consolidated harness, rotated pairs, every file exact:

| Scenario (pairs) | Before | After | Δ [95 % CI] |
|---|---|---|---|
| 1 MiB (4) | 2.57 s | 2.57 s | +0.00 s [−0.01, +0.02] |
| 4 MiB (5) | 3.68 s | 3.72 s | +0.04 s [−0.37, +0.44] |
| 16 MiB (15) | 6.52 s | 6.34 s | −0.18 s [−0.89, +0.53] |
| 64 MiB (5) | 8.47 s | 8.40 s | −0.07 s [−0.22, +0.07] |
| `deg-live` (5) | 4.65 s | 4.67 s | +0.02 s [−0.02, +0.07] |
| Multi-WAN asymmetric (3) | 35.27 s | 35.29 s | +0.02 s [−1.31, +1.36] |

16 MiB is bimodal in both arms (about 4.9 s or 6.5–7.3 s), so it ran 15
pairs. E's gains stand: 4 MiB 3.72 s, 64 MiB 8.40 s.

Evidence: `VoltGet-experiment-results/25-post-advanced-closure`.

## Phase G: the causal pressure rule (2026-10-14)

What changed and why: `docs/VOLT-BOOST.md`, "Phase G". The engine's answer to pressure (errors, and requests given back
unanswered) now depends on who drew it and on what the link carries; the MP3 rule stays as `PressureRule::Legacy`.
Base `ab083db` (the Program 06 tip); commits `9760881` (the rule, default Legacy) and `930ded1` (default Causal).

### Deterministic (virtual time, `scheduler::boost::tests`)

| Owner's case | Legacy | Causal |
|---|---|---|
| 1. Late answers from the level before, throughput rising (D1) | 32 → … ≤ 18, ≥ 3 cuts in 8 s | held at 32, 0 cuts (unanswered); 1 cut then held at 24 (hard errors) |
| 2. The link's rate falls eightfold, new requests unanswered (deg-watch) | cuts at ticks t1, t2, t3 … down to ≤ 3 | the same ticks |
| 3. One connection failing twice a second among 31 healthy | a cut every 1.5 s | one cut, then held at 24 |
| 5. A burst of errors, then the line pays per connection again | held at 24 for 30 s | back at 32 after ≈ 4.5 s |
| A cut on unanswered requests | — | holds 8 s, then recovers |

### Through the real session (`tests/pressure.rs`, a worker-pool origin of 16, 128 MiB, loopback)

| Rule | Peak level | Lowest after it | Cuts on errors | Errors | Unanswered | Requests | Sockets | Time |
|---|---|---|---|---|---|---|---|---|
| Legacy | 32 | 9 | 4 | 20 | 0 | 209 | 62 | 20.4 s |
| Causal | 32 | 16 (the width, as a knee) | 0 | 0 | 18 | 180 | 37 | 16.5 s |

### Protected rotated pairs against the frozen MP3 engine (`cand-final`, 3a10675)

Candidate: the release `consolidated_benchmark` of `930ded1` (sha256 `0403a5b6cfe97c46…`); base: `cand-final`
(sha256 `a0893955e09b91f2…`); both rustc 1.98.1; rotated pairs, every completed pair counted, no failed run; the
Phase P manifest's thresholds (completion REGRESSION at +3 % with the interval above 0; cost flag at +25 % with the
interval excluding 0). Medians, and the paired mean difference with its 95 % interval, seconds.

| Scenario (pairs) | Base | Candidate | Δ completion [95 % CI] | Verdict | Requests Δ | Sockets Δ |
|---|---|---|---|---|---|---|
| `deg-watch` (6) | 3.980 | 3.829 | −0.169 [−0.405, +0.068] | PASS | −1.5 | ±0 |
| `deg-live` (6) | 4.671 | 4.623 | −0.043 [−0.143, +0.057] | PASS | −1.5 | −0.8 |
| `mw-dead` (6) | 31.494 | 31.347 | −0.146 [−0.248, −0.044] | PASS (gain, significant) | +0.5 | ±0 |
| `user` (6) | 31.741 | 31.681 | +0.152 [−0.397, +0.701] | PASS | −6.3 | −2.0 |
| `knee8` (6) | 30.633 | 30.642 | −0.039 [−0.141, +0.062] | PASS | −4.7 | −2.2 |
| `mw-healthy` (6) | 31.276 | 31.261 | −0.047 [−0.120, +0.025] | PASS | −1.0 | −0.2 |
| `mw-asym` (6) | 35.281 | 34.867 | −0.233 [−0.663, +0.198] | PASS | −23.0 (medians 192 → 122.5) | −16.3 (105 → 59) |
| `c429` (6, then F) | 4.948 | 5.508 | +0.412 [−0.119, +0.944] | WATCH → see the extension | ±0 | ±0 |
| `hc-uncapped` (6, then F) | 21.196 | 21.012 | +1.109 [−2.170, +4.387] | WATCH → see the extension | −15.2 | −6.2 |
| `short-16mb` (25, bimodal) | 5.874 | 4.384 | +0.024 [−0.630, +0.678] | PASS | −0.2 | ±0 |
| `c429` (24) | 4.786 | 4.782 | +0.004 [−0.195, +0.203] | PASS | +0.4 | ±0 |
| `hc-uncapped` (16) | 21.323 | 21.355 | +0.457 [−0.599, +1.512] | PASS (2.1 %) | −2.4 | −2.3 |

The first six pairs of `c429` read +0.41 s [−0.12, +0.94] and of `hc-uncapped` +1.1 s [−2.2, +4.4] (WATCH); both were
extended as the manifest asks (to 24 and 16 pairs) and settled within noise. The decision logs of `c429` under both
rules (debug build, two runs each) show only `Throttled` cuts, with the same logic in both: the causal rule never
engages in that scenario, and the spread is the refusal phase's timing (8 → 4, 5 or 6 served at the first refusal).
`mw-dead` improved significantly (−0.146 s [−0.248, −0.044]); `mw-asym` carried the same bytes with 36 % fewer
requests and 44 % fewer sockets at the median (−23 [−69, +23] and −16 [−50, +17], not significant over 6 pairs).

### Costs

- Requests and sockets: never higher beyond noise in any scenario; lower at the median in `knee8`, `user`,
  `mw-asym` and `hc-uncapped`.
- CPU seconds (process-wide, the loopback origin included): no significant change in any scenario; `user` read a
  higher candidate median (5.11 against 2.30, +1.31 [−0.97, +3.58]) that Program 06's own pairs against this same
  baseline also showed (2.015 → 3.290); `mw-healthy`, `mw-asym` and `hc-uncapped` read lower. Not a Phase G
  signature; recorded as a cost to watch.
- Memory: the flight recorder keeps at most 512 frames a link, about 50 KB, in the controller; nothing is persisted.
  The per-tick work added (one frame copied, one sample pushed, one map lookup) is not measurable in these runs.
- Disk: nothing new is written.

## Universal recovery (f5dacf2, 2026-10-14): protected rotated pairs against the reconciled Phase G engine

Candidate: the release `consolidated_benchmark` of `f5dacf2` (sha256 `5211da8800dceef0…`); base: `930ded1`
(sha256 `0403a5b6cfe97c46…`, engine-identical to the reconciled 6e00b02); both rustc 1.98.1; rotated pairs, every
completed pair counted, no failed run; the Phase P manifest's thresholds and its extension rule for WATCH.
Medians, and the paired mean difference with its 95 % interval, seconds. The full tables, the controls, the
singles and the Multi-WAN measurements: the development records (G, H).

| Scenario (pairs) | Base | Candidate | Δ completion [95 % CI] | Verdict | Requests Δ | Sockets Δ |
|---|---|---|---|---|---|---|
| `deg-watch` (48 pooled: 6 + 18 + 24) | 3.793 | 3.861 | +0.044 [−0.062, +0.151] | PASS (tails WATCH by the mean) | +0.9 | −0.4 |
| `deg-live` (6, then 6) | 4.617 / 4.591 | 4.623 / 4.582 | +0.016 [−0.120, +0.152]; −0.012 [−0.102, +0.077] | PASS | −4.3 / +4.7 | −0.7 / +3.0 |
| `mw-dead` (6, then 6) | 31.416 / 31.361 | 31.453 / 31.345 | +0.030 [−0.072, +0.131]; −0.084 [−0.251, +0.083] | PASS | +1.5 / −0.8 | ±0 |
| `user` (6) | 31.652 | 31.704 | +0.028 [−0.050, +0.106] | PASS | +0.8 | ±0 |
| `knee8` (6) | 30.663 | 30.655 | −0.030 [−0.122, +0.061] | PASS | −3.5 | −5.3 |
| `mw-healthy` (6) | 31.360 | 31.248 | −0.068 [−0.271, +0.136] | PASS | −1.0 | −0.2 |
| `mw-asym` (6) | 35.040 | 34.858 | −0.066 [−0.509, +0.378] | PASS | −21.7 | −13.0 |
| `c429` (6) | 4.800 | 4.780 | −0.132 [−0.709, +0.444] | PASS | −1.2 | ±0 |
| `hc-uncapped` (6) | 20.934 | 20.919 | −0.341 [−1.192, +0.510] | PASS | +8.2 | +1.7 |
| `short-16mb` (24, bimodal) | 6.046 | 6.120 | +0.087 [−0.479, +0.654] | PASS | +0.5 | +0.4 |

`deg-watch`'s first 24 pairs read +0.172 [+0.032, +0.311] (REGRESSION by the rule; time to 90 % identical, the
whole difference after the 90 % mark). Two controls — the final build against the feature build 95e366e on the
same code path, −0.063 [−0.271, +0.144]; the feature build against the base, −0.082 [−0.255, +0.090] — and a
pre-registered extension of 24 pairs (−0.083 [−0.244, +0.078]) placed it within the scenario's batch-to-batch
swing (six engine-identical batches read between −0.17 and +0.24); the pooled result is the row above. The
change adds nothing to the path this scenario runs: the new classification sits on refusal, expiry and whole-file
answers only, the supervisor's exit reads the clock once more per tick, and two counters were added per link.
Costs: requests and sockets never higher beyond noise; CPU seconds not different in any scenario.
