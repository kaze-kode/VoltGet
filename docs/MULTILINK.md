# Multi-Link — capabilities, limits, and evidence

## What it is

Application-level multi-link **download aggregation**. For a file the origin will
serve in byte ranges, VoltGet opens separate connections from each selected
adapter, each requesting a different range, all going **directly to the origin**:

```
Ethernet  ──  GET /file  Range: bytes=0-8388607        ──┐
Wi-Fi     ──  GET /file  Range: bytes=8388608-25165823 ──┼──►  origin
Mobile    ──  GET /file  Range: bytes=25165824-33554431──┘
```

Each range is written straight to its offset in the destination file. There is no
merge pass and no temp-file-per-segment.

## When it is used

Always, without being switched on. Multi-link is not a mode: every download
runs the same adaptive engine (Volt Boost), which starts small, measures useful
throughput and adds connections and adapters only while they make the download
faster.

* **Adapters.** Every usable, default-eligible, *unmetered* adapter joins a
  Range-capable download. Work is pulled, so each one carries bytes in
  proportion to what it actually delivers — not an equal split. A failing
  adapter drops out and rejoins when it recovers.
* **Metered adapters** (cellular, a phone's USB tether, Wi-Fi Windows reports as
  metered) follow `metered_networks`: `ask` (the default) leaves them out and
  flags the download so the user can allow one for it, `never` leaves them out,
  `always` treats them like any other. A metered adapter that is the only way
  out still carries the download; the policy is about spending data on speed.
  Metered status is the adapter type combined with Windows' connection cost
  (`NetworkInformation`); either saying "metered" wins.
* **Connections.** `max_connections_per_download` is a ceiling (at most 64,
  shared by every link of the download). At 64 the engine may run anything
  from 1 to 64 — whatever measures fastest — and never more; see
  `VOLT-BOOST.md` for how it climbs and how the links share it.
* **Small files** (under 2 MiB left) use one connection on one adapter: the
  handshakes would cost more than they could save.
* **One connection** is available as a deliberate per-download or global
  choice (`acceleration: single_connection`), for servers that object to
  parallel requests and for troubleshooting.

## What it is not

It is **not** bonding arbitrary internet connections into one TCP flow. Without
MPTCP, a cooperating remote endpoint, or a relay, that is not generally possible,
and this codebase does not pretend otherwise.

There is **no relay, VPS, tunnel, proxy-aggregation or VPN component**, and no
plan for one. Every connection is client → origin. Nothing in the data path is
operated by us.

## Where aggregation cannot help

Documented plainly because the UI must say so rather than imply a speedup that is
not happening:

| Situation | Behaviour |
| --- | --- |
| Origin ignores `Range` (answers 200) | Single stream, reason shown |
| Resource has no `Content-Length` | Single stream, reason shown |
| Origin caps throughput per account/IP/session | Aggregation may not exceed the cap |
| Origin itself is the bottleneck | Combined ≈ best single link. This is a tie, not a failure |
| Content changes between requests | Download stops rather than splice two versions |
| Protocol needs one indivisible flow | Not aggregated |
| Some anti-bot / CDN configurations | May reject parallel ranges; falls back |
| Only one adapter is usable | Single link, reason shown |

A single stream (no ranges, or no length) cannot be resumed, so every attempt —
a resume after a pause, a restart, a retry — starts from byte 0 with the file
truncated and any earlier resume state discarded. It reports progress like any
download; without a `Content-Length` it shows bytes and speed but no total,
percentage or time remaining, and the length is recorded when the stream ends.
A `Content-Length` is checked against what arrived; a chunked body that stops
short is an error; a close-delimited HTTP/1.0 body cannot be told apart from a
finished one. An empty resource (`Content-Length: 0`, whose range probe is
answered `416 bytes */0`) completes as an empty file.

The engine detects range support by **asking for `bytes=0-0` and validating the
206**, not by trusting `Accept-Ranges`. Origins exist that support ranges without
advertising, and others that advertise and then ignore `Range`.

### Probing adapters in a staggered race

The first request of an HTTP(S) download (the probe) races the allowed
adapters (`probe_http_at_once` in `session/mod.rs`), the "happy eyeballs"
shape of RFC 8305: the first adapter starts alone, and the next joins after
**300 ms** without an answer (`PROBE_STAGGER`), or at once when a probe
fails. The first adapter to succeed answers and goes first in the download;
the other probes are cancelled. Before, adapters were probed strictly one
after another, so an adapter that could not reach the origin held the
download up for its whole connect timeout (15 s on a real blackholed route;
60 s in the test harness, whose unreachable adapter is accepted and never
answered): the refused-login QA case took about 15 s to report
*Authentication required*.

The stagger, rather than probing every adapter at the same instant, keeps an
origin that answers normally seeing **one** probe connection. Some origins
allow one connection per user (the reason Single Connection exists), and
`tests/acceleration.rs` holds a small file and a Single Connection download
to exactly one connection at the origin; probing all adapters at once broke
both.

When no adapter succeeds, the failure reported is the most telling one:

* **The origin's own answer beats an adapter that cannot reach it.** A
  `401`, a `404`, a `Retry-After`, a redirect the download may not follow,
  or a proxy refusing VoltGet's sign-in, from any adapter, is the reason,
  never *connection refused* or a timeout from another. A refused login
  still waits for a login and is never retried as a network fault.
* **Once one adapter has the origin's answer, the others have a grace to
  do better**: twice as long as that answer took, at least one second.
  An origin can answer adapters differently (an address-based block, a
  regional CDN), so one refusal does not end the race at once; but an
  unreachable adapter no longer holds the answer for its full timeout.
* When every adapter fails to reach the origin, the error is a network one
  (retried), reported when the last of them gives up; they time out
  together, not one after another.

Each probe carries login state of its own, so two adapters challenged at the
same moment do not take each other's `401` for a refused login; the winning
probe's state (a Digest challenge it answered) is what the download uses.
Fail-closed adapter pinning is unchanged: every probe is bound to its own
adapter's source address, exactly as a download's connections are.

FTP is still probed one adapter after another: an FTP probe is a login, and a
server allowing one session per user or address would refuse the others, or
the download itself behind a probe not yet closed.

The Core's own probes (the Add window's look at a URL, Watch, checking a
mirror) use the same race over every usable adapter; before, they used only
the first, and failed outright when that one could not reach the origin.

Tests (`tests/multilink.rs`): one good adapter and one that cannot reach the
origin (listed first), a `401` and a `404` with the other adapter hanging, a
proxy one adapter cannot use, no adapter reaching the origin, and a login
answered on both adapters of a download (Basic and Digest). The first two
waited 60.0 s before (measured against the old code); the group now runs in
about two seconds.

## Verifying it yourself

```bash
voltget interfaces                    # which adapters are usable, and why not
voltget probe <url>                   # per-adapter reachability + range support
voltget get   <url> -o <file>         # download, live per-adapter telemetry
voltget bench <url> -o <file>         # each adapter alone, then all together
```

`probe` prints the local source address of every connection it opened. Those can
be cross-checked from outside the process while a download runs:

```bash
netstat -no | findstr ESTABLISHED
```

You should see established connections with **different local IPs** — one per
adapter — to the same remote address. That is the check that cannot be faked by
an internal counter.

## Evidence status

Terminology is used strictly. `EXTERNALLY VERIFIED` means confirmed by something
outside this process — a packet capture, `netstat`, or the origin's own logs.
The engine's own per-adapter counters are *not* external verification.

| Capability | Status |
| --- | --- |
| Windows adapter enumeration | IMPLEMENTED + LIVE TESTED |
| IPv4 per-socket binding (`IP_UNICAST_IF` + `bind`) | IMPLEMENTED + LIVE TESTED on Ethernet |
| IPv6 per-socket binding (`IPV6_UNICAST_IF`) | IMPLEMENTED + UNIT TESTED — **not** live tested: no IPv6 address is configured on this machine |
| Range ledger invariants | IMPLEMENTED + UNIT TESTED (incl. property-based) |
| Positioned disk writes, short-write loop | IMPLEMENTED + UNIT TESTED |
| Crash-safe resume | IMPLEMENTED + UNIT TESTED |
| Single-interface ranged HTTP download | IMPLEMENTED + LIVE TESTED against public origins |
| Segmented download over multiple source addresses | IMPLEMENTED + LIVE TESTED (loopback aliases; origin-observed source addresses) |
| Segmentation/reassembly correctness | IMPLEMENTED + LIVE TESTED — cross-verified by hash, see below |
| **Two-interface simultaneous transfer** | **EXTERNALLY VERIFIED** (OS level) — 756 MiB over two ISPs, 2026-09-16, see below |
| **External packet-path proof** | **OS-LEVEL VERIFIED**; packet capture not taken (`pktmon` needs administrator) |
| Aggregate beats the faster link alone | **NOT MEASURED** — no single-link baseline against the same mirror |
| Silent mid-body stall | **FIXED** — regression tests pass; re-validated on two real links, see below |

### One engine, not two

Single-interface and multi-link are the same code path. `run()` branches on
whether the **origin supports ranges**, never on how many adapters are in use;
the segmented path iterates the client list whether it holds one entry or
several. A separate path exists only for origins that ignore `Range`, which is a
different protocol situation rather than a second download engine.

That was verified end to end. The same file was fetched twice — once pinned to
Ethernet alone, once across both adapters — and the results are byte-identical:

```
single-interface (Ethernet only)   10,485,760 bytes
  sha256 e5b844cc57f57094ea4585e235f36c78c1cd222262bb89d53c94dcb4d6b3e55d

multi-interface (reported 60/40)   10,485,760 bytes
  sha256 e5b844cc57f57094ea4585e235f36c78c1cd222262bb89d53c94dcb4d6b3e55d  verified
```

This establishes that splitting a file into ranges across workers and
reassembling at offsets produces exactly the bytes a single fetch produces. It
says nothing about which physical path those bytes travelled — see below.

### Real two-link validation — 2026-09-16

One run, `voltget get … -i Ethernet -i Wi-Fi --sha256 … --json`, with an
independent sampler recording OS state every 2 s. Raw artefacts (progress
JSONL, binding log, TCP table and adapter-counter samples) were kept outside
the repository.

**Topology — two independent upstreams.** Distinct gateways alone were not
enough (see the earlier caveat), so each link's public egress was checked by
binding a request to each source address:

| Adapter | Local IP | Gateway | Public IP | Upstream |
| --- | --- | --- | --- | --- |
| Ethernet (if 3, Realtek GbE) | 192.168.0.28 | 192.168.0.1 | 102.43.255.212 | TE Data, AS8452 |
| Wi-Fi (if 12, Intel AC 9260) | 192.168.8.20 | 192.168.8.1 | 196.134.197.107 | Vodafone Data, AS36935 |

Different ISPs and ASNs: these are not two routers behind one modem.

**Origin.** `https://cdimage.debian.org/debian-cd/current/amd64/iso-cd/debian-13.7.0-amd64-netinst.iso`,
redirected to `saimei.ftp.acc.umu.se` (194.71.11.138/.163). 792,723,456 bytes,
`Accept-Ranges: bytes`, 206 confirmed on both links. Reference SHA-256 from
Debian's `SHA256SUMS`: `a7ef94ac…6167e355`.

| Measure | Ethernet | Wi-Fi | Combined |
| --- | --- | --- | --- |
| Useful (committed) bytes | 357,630,065 (45.1 %) | 435,093,391 (54.9 %) | 792,723,456 |
| Received but discarded (overlap after steals) | 54,154 | 518,645 | 572,799 (0.07 %) |
| Useful rate, 0 → 47.7 s (99.97 % done) | 7.5 MB/s | 9.1 MB/s | 16.6 MB/s |
| Useful rate, whole run (65.5 s incl. stalled tail) | 5.5 MB/s | 6.6 MB/s | 12.1 MB/s |
| Connections opened and bound | 11 | 27 | 38 |
| Peak concurrent (engine / OS table) | 8 / 6 | 15 / 12 | — |
| Adapter RX delta (driver counters) | 383.1 MB* | 448.5 MB | — |

MB = 10⁶ bytes. *Ethernet carries the default route, so its counters include
other traffic on the machine; Wi-Fi carries nothing else, and its RX delta is
the engine's received bytes plus 2.95 % — TCP/IP/TLS framing.

Evidence, in increasing distance from the engine:

1. **Scheduling.** Both links held leases and committed bytes in every
   telemetry tick from 0.8 s to 47.3 s; `contributing_interfaces = 2`
   throughout. No duplicate bytes were credited — useful bytes sum exactly to
   the file size.
2. **Binding.** Every one of the 38 connections logged its verified local
   address after connect: Ethernet sockets from 192.168.0.28, Wi-Fi sockets
   from 192.168.8.20, `unicast_if=true`, zero mismatches.
3. **OS TCP table** (`Get-NetTCPConnection`, sampled independently). Every
   sample from 0 to 47 s shows *Established* connections to the mirror from
   **both** local addresses at once (4–12 Wi-Fi, 4–6 Ethernet). 25 distinct
   Wi-Fi and 9 distinct Ethernet sockets were observed.
4. **Driver counters** (`Get-NetAdapterStatistics`). Both adapters' RX rose in
   every 2 s interval from 0 to 47 s — Wi-Fi by 18–27 MB per interval — and
   Wi-Fi went flat within one sample of its last connection closing.
5. **Correctness.** Engine SHA-256 verified; an independent `Get-FileHash`
   also matches the Debian reference.

Not done: a per-adapter packet capture (needs administrator, and TLS hides the
range offsets anyway), and a single-link baseline against the same mirror, so
**no speed-up factor is claimed.**

### Defect found by the real run — fixed

At 47.7 s all but ~220 KB was written. The rest sat behind four Ethernet
connections that delivered nothing for 15 s, until two requests hit the 60 s
request timeout and were retried. The file was still correct; 23 % of the wall
time was spent waiting.

A test origin whose responses to one link go silent mid-body, socket left
open, reproduced it deterministically: every byte committed only at the 30 s
lease-idle timeout, and `run()` then **never returned**.

**Root causes.**

1. `fetch_range` awaited `body.frame()` with no inactivity limit. The 60 s
   request timeout covers only the response head.
2. Shutdown awaited every worker. One blocked on a silent socket kept a
   finished download from ever reporting completion; a cancel waited too.
3. The HTTP/1 pool returned a connection as soon as its response *head*
   arrived. The next request took that busy connection and waited in
   `ready()` for someone else's body to finish — up to the full request
   timeout when that body had stalled. This is what the real run's
   "pooled connection failed … timed out after 60s" lines were.
4. A 30 s lease-idle timeout left a healthy link idle that long behind a
   dead connection.

**Policy.** Every limit measures *inactivity*, never total duration:

| Mechanism | Default | Resets on | What happens |
| --- | --- | --- | --- |
| Lease takeover (`lease_idle_timeout`) | 6 s | every committed byte | An idle worker with no free work may take the lease over. The old owner's commits are refused by generation; written bytes are never reclaimed. |
| Body inactivity (`body_idle_timeout`) | 20 s | every body byte received | The response is abandoned with `Error::Stalled` (transient); committed bytes stay, the rest of the lease returns to the pool, the link retries after back-off. |
| Supersession | checked every 200 ms | — | A worker waiting on a response head or body leaves as soon as the session stops or its lease is no longer its own, dropping its connection. |
| Shutdown grace | 2 s | — | Workers still running after it are aborted. Abort only drops futures; completion is still decided by the ledger, and the final sync still runs after it, behind every queued write. |
| Pool readiness | — | — | Only a connection that can send *now* is reused; busy ones stay pooled until their body ends. |

Why these values: takeover is cheap and safe, so it is fast — when another
healthy worker can finish a range it starts within 6 s. Abandoning a
connection costs a new handshake and is the only recovery for a single link
with nobody to take over, so it tolerates more: 20 s outlasts a Wi-Fi roam or
mobile handover and TCP retransmission back-off (1 + 2 + 4 + 8 s), and high
latency adds only one RTT to the gap between bytes. A slow origin that keeps
sending is never cut off, however long the response takes.

**Tests** (`tests/multilink.rs`): silent-and-never-closes on a single link
(only the body timeout can rescue it); a pause shorter than the limit (no
error, no refetch); a ~4 s body under a 1 s limit (no total-duration cut-off);
a stalled range taken over with per-link credit summing exactly to the file;
completion while obsolete workers stay stuck (returns within 1.5 s of the last
byte, no live worker, no open connection); cancel while stalled (returns in
under 1 s, resume keeps the stalled prefix, result byte-exact); a pooled
connection still streaming a body is not reused (3.0 s before the fix,
0.02 s after); and the original reproduction, un-ignored, under the default
policy.

**Re-validated on real links (2026-09-16).** Linux 6.19 tarball from
`cdn.kernel.org` (156,067,644 bytes, kernel.org's published SHA-256) over
Ethernet and Wi-Fi: 12.7 s, exit 0, hash matched independently. Ethernet
committed 133,231,296 bytes from 192.168.0.28 and Wi-Fi 22,836,348 from
192.168.8.20; 9 connections, all bound to the intended adapter; both local
addresses established to the CDN in every 1 s OS sample until Wi-Fi's
connections closed; Wi-Fi adapter RX delta 23.35 MB against 22.84 MB received.
No stalls, zero link errors, and 99.9 % to done took 0.2 s. Wi-Fi was ~4×
slower than Ethernet on that path and stood down under the existing tail rule,
which is why its share is small.

## Choosing adapters

Automatic is the default: every usable adapter the policy allows takes part,
and metered adapters follow the metered-network setting. Advanced control, per
download (Properties › Network) and for every download (Options › Connections):

* **Include** (`allowed`): only these adapters, when set.
* **Exclude** (`excluded`): never these adapters. The global list and a
  download's own list both apply, and an exclusion beats everything else,
  including a pin.
* **Pin** (`pinned`, per download only): this adapter and no other. No second
  link joins. If the adapter is missing, the download fails with "the network
  adapter this download is pinned to (#N) is not available" (and retries under
  the retry policy); it never falls back to another adapter. Choosing an
  adapter by hand is consent to use it even when it is metered.
* **Metered state** is shown next to each adapter in both places.

## Adapters that come and go

The Core re-reads the adapter list every 5 s (`InterfaceSource::System`), and
on the same timer as retries (about once a second) re-decides the allowed
adapters of each running segmented download. It hands any change to the
session (`SessionHandle::set_interfaces`), which applies it at its next tick:

| Change | What happens |
|---|---|
| An adapter disconnects, or is excluded | Its link becomes **Excluded**. Responses in flight stop at their next frame and their unfinished ranges go back to the pool; it gets no new work. Its bytes so far stay credited. |
| An adapter reconnects | It is let back in (**rejoin**), with new workers. |
| An adapter's address changes (DHCP, Wi-Fi reconnect) | Same adapter, new client: the old address's workers stand down, new ones bind to the new address. One entry in the credit, not two. |
| A new adapter becomes usable | It **joins** with its own Volt Boost controller (and learned start), unless less than 2 MiB remains or the download is single connection. |
| Every adapter is excluded or gone | The download stops with the reason. Nothing is sent around the policy. |

A link that fails on its own (errors, not a policy change) still goes Offline
and rejoins on probation after a backoff, as before. The inspector counts both
kinds: failovers (times it went offline) and rejoins (times it came back).

**A link that answers nothing** (since `4ea6af7`) counts each request it gives
back unanswered as a failure. Such a request has not delivered one byte past
the link's silence grace. A run of them benches the link (Degraded at two,
Offline at five) through the same path as timed-out requests. A link that
delivered within its productive window is only ever made Degraded. Before,
a given-back request counted for nothing. A silent adapter beside a live one
was never benched and kept taking fresh work: 47 requests in a 300 MiB
download, and 1.06 s added to it. Now it is 14 requests and 0.36 s.

**A refusal is one answer** (since `7080cd0`). A 429 or 503 parks its link
until the back-off deadline, and the requests already in flight are refused
too. Only the first refusal of a back-off counts as a failure in a row; the
others are the same answer, still pressure for Volt Boost. Counted one by
one, six refusals at once (8 connections against an origin that takes 2)
benched a link that had not delivered, and a single-link download stopped.
An origin that refuses everything is still benched, one back-off at a time.

**Starting levels** (since `92d5217`): the adapter that answered the probe
starts at the download's whole size-based level, as it would alone. The
others share it until they deliver. An even split halved a live adapter's
start beside a silent one.

### A link that no longer leads to the file (2026-10-14)

Every HTTP download has one address, and each network downloads with the
link that address gives it: the address itself on most servers, a link of
its own on a host that issues links per address (`crates/voltget-core/tests/source_refresh.rs`).
A network the server turns away — `401`, `403`, `451`, a redirect, or a
**page where a part of the file was asked for** (a `200` carrying
`text/html` or a body of another length, `Error::NotTheFile`) — and, since
this date, one whose link is **gone** (`404`, `410`), is judged on evidence
before anything stops:

* **Evidence the link is the problem, not the file:** another network is
  carrying the file (it has committed bytes and is in the download), or this
  network had delivered through that link before. With it, the network asks
  for a link of its own through itself (`refresh_source`: at most three
  refreshes in ten minutes per network, a refreshed link that carries 1 MiB
  resets the budget, 45 s to resolve, proven against the bytes on disk before
  one byte is written). A gone link that cannot be refreshed (nothing to ask:
  the address is the link, no page it came from, no resolver) while another
  network carries the file **stands down** with that reason — *unavailable,
  HTTP 410* in the Inspector — and probation tries it again later as any
  benched link; the others carry on, nothing restarts. While another network
  is in the download but has not delivered yet, a gone link's answer is
  counted as a refusal is (a run of them benches the link), so a network's
  first answers never end a download its partner may still carry.
* **Without that evidence** the answer is the origin's, and final, as it
  always was: a `404` on the only network ends the attempt as *not found* at
  once; a `410` as *gone*. A mirror lane's `404` keeps its own path: the
  mirror stops serving the file and is checked again later (`SOURCES.md`).
* **A `Retry-After` longer than a session waits (300 s) on one network** parks
  that network for the wait while another carries the file, instead of
  ending the attempt for every network. The attempt ends with the remaining
  wait (`ThrottledTooLong`, which the retry layer honours to the second) only
  once no network can carry on: every link offline, excluded, or parked past
  the limit. The only network told to wait that long ends the attempt at
  once, as before.
* **When every link has failed**, the attempt reports what the links saw,
  typed, not a catch-all: the resolver's reason that says most (a sign-in
  page over no link over a busy page), else a link serving another file,
  else the refusal, else the origin's other answer, with its HTTP status
  (`Error::EveryLinkFailed`; the per-link detail is the message). The
  download's own links say what happened to the download; a mirror lane's
  failure (its own file's) stands only when no own link recorded one. The app
  maps it as it maps that failure on one link — `http_forbidden`,
  `http_gone`, `source_sign_in_required`, `source_unresolved`,
  `resource_changed`, `connection_failed` … — with that failure's retry.
  Before, it was `internal`, retried once, and the retry's probe met the
  refusal. The bytes on disk and the manifest are kept either way.
* **A restart whose address itself answers `403`, `404`, `410` or `451`** —
  the address is the link the browser handed over, and it expired — is
  resolved again when there is something to ask: the page the download came
  from (its referer), the caller's resolver, or live browser evidence
  (`UniversalResolver::can_refresh`). The fresh link is probed on every
  network like the address, and the bytes on disk are compared with it
  before any is reused (`verify_source`); a link that cannot be proven keeps
  the bytes and says why. With nothing to ask, the refusal is the answer and
  the bytes stay for an attempt that can use them.

The Inspector shows, per link, how many times its source was refreshed in
this run (`refreshes`; never the link). Tests: `crates/voltget-core/tests/link_recovery.rs`
(410, 404 and a page on one network while the other finishes; a bound link
expiring into 410 refreshed alone; a 600 s `Retry-After` on one network
parked while the other finishes, on the only network ending the attempt
with the wait, and the parked network being the last one; every network
refused, the typed reason and an exact resume; a 404 on the only network
ending at once; a restart whose link answers 403 resolved from its page, and
failing closed without one; a cancel during a refresh returning at once and
resuming exactly), and `app-api/tests/retry.rs::a_download_refused_mid_transfer_says_forbidden_and_keeps_its_bytes`.


Streams (HLS/DASH), FTP and MMS keep the adapter they started on; only
segmented HTTP(S) downloads change adapters while running. A torrent on the
standard session follows Windows' routing; one whose route is an adapter the
user ruled out waits instead of running (`excluded_route`, `docs/TORRENT.md`).
With **Torrent Multi-WAN** (a setting, off by default) a torrent runs on a
second libtorrent session bound to the adapters its policy allows and spreads
its peers over them (`docs/TORRENT-MULTIWAN.md`; proven on loopback, physical
Multi-WAN EXTERNAL).

Tests: `voltget-core/tests/multilink.rs` (join, exclude, address change,
exclude-all, all against the origin's own per-source record), and
`voltget-app-api/tests/adapters.rs` (the same through the Core with a live
adapter list, plus pinning and global exclusions). Removing the adapter check
from the Core's timer fails the three live-change tests. Removing the per-frame
epoch check fails the exclusion test.

## Inspector

Properties › Network shows, per link: adapter and bound address, state
(Starting, Healthy, Degraded, Offline, Rejoining, Excluded), useful throughput,
bytes contributed, connections against Volt Boost's target, errors, and
failovers/rejoins. The same fields are in `VoltBoostTelemetry.interfaces` for
the physical validation to read (docs/VOLT-BOOST.md).

## DNS and routing: what is guaranteed

* **Egress is pinned per connection.** Every socket is bound to the adapter's
  source address *and* has `IP_UNICAST_IF` / `IPV6_UNICAST_IF` set to the
  adapter, and after connecting the local address is checked against the
  request (`BindingProof`). A connection that cannot leave through its
  adapter fails; it never leaks out of another one. Loopback destinations are
  the exception: `IP_UNICAST_IF` is skipped there (packets never leave the
  host), so loopback tests prove scheduling and source binding, not egress.
* **Name resolution is not per adapter.** Names are resolved by the Windows
  resolver (`getaddrinfo`), which uses the system's DNS configuration: normally
  the preferred adapter's servers. VoltGet does not pretend otherwise. A CDN
  may therefore hand back an address chosen for the primary network; the
  connection to it still leaves through the adapter it is bound to. An address
  whose family the adapter has no source for is skipped for that adapter.
* **What is not done:** querying each adapter's own DNS servers. Windows'
  `DnsQueryEx` can send a query over a given interface; using it would make
  CDN steering per link. That is possible future work, not a current claim.
* **Through a proxy**, names are resolved by the proxy (HTTP CONNECT, SOCKS5,
  SOCKS4a) and only the connection to the proxy is bound to the adapter.

## Honest reporting in the UI

`ProgressSnapshot::multi_link_active` is true only when **more than one link
committed bytes during the interval**. A link that is connected but idle does not
count. When it is false, `multi_link_reason` explains why, e.g.:

> Multi-Link unavailable: server does not support resumable byte-range requests

The UI must surface that string. It must never show "3 links bonded" while one
adapter is doing the work.

## Milestone status

```text
Adapter enumeration:
  IMPLEMENTED + LIVE TESTED

IPv4 per-socket binding (IP_UNICAST_IF + bind):
  IMPLEMENTED + LIVE TESTED on Ethernet

IPv6 per-socket binding (IPV6_UNICAST_IF):
  IMPLEMENTED + UNIT TESTED
  Not live tested: this machine has no IPv6 address on any adapter.
  Index-space, byte-order and no-fallback behaviour are pinned by unit tests;
  the live socket test reports a visible SKIP rather than passing silently.

Range ledger (ownership, generations, durability tiers):
  IMPLEMENTED + UNIT TESTED + PROPERTY TESTED

Positioned disk writes incl. short-write loop:
  IMPLEMENTED + UNIT TESTED

Crash-safe resume:
  IMPLEMENTED + UNIT TESTED

Single-interface native ranged download:
  IMPLEMENTED + LIVE TESTED

Segmentation/reassembly correctness:
  IMPLEMENTED + LIVE TESTED (hash-identical to a single-interface fetch)

Two-interface simultaneous transfer:
  EXTERNALLY VERIFIED (OS level), 2026-09-16.
  Ethernet (TE Data) + Wi-Fi (Vodafone), 756 MiB, SHA-256 matched; both links
  concurrently established in the OS TCP table and moving in driver counters.

External packet-path proof:
  OS-LEVEL VERIFIED. Packet capture not taken (requires administrator).

Aggregate throughput versus the faster link alone:
  NOT MEASURED on physical links. Synthetic (loopback aliases with hard
  capacities): 97.5-99.2 % aggregation efficiency, 2026-09-25, PERFORMANCE.md.

Current engine on two physical uplinks (closure Phase 26, A+B A6):
  REAL CURRENT-ENGINE MULTI-WAN VALIDATION PENDING. Since 2026-09-25 the
  test machine has two live uplinks; the run waits only on permission to
  download a large third-party file. See the last section.

Silent mid-body stall:
  FIXED. Inactivity-based takeover (6 s) and body timeout (20 s), superseded
  workers leave within 200 ms, bounded shutdown, busy HTTP/1 connections no
  longer reused. Regression tests pass; re-validated on two real links.
```

## Physical validation of the current engine — pending (2026-09-25)

The two-link runs above (2026-09-16) used the command-line tool on an
earlier engine. Since then the engine gained Volt Boost 2.0, per-link
exclusion and rejoin, adapter policy (include, exclude, pin) and address
changes mid-download. **None of that has run on two physical uplinks.**

The closure program's Phase 26 asks for exactly that, through the current
desktop app: link A alone, link B alone and both together on the same test
file (throughput, time, bytes per interface, connection allocation,
SHA-256), then a link unplugged mid-download, the link reconnected, and
include/exclude. On 2026-09-25 this machine had one working uplink:

| Adapter | State |
|---|---|
| Ethernet (Realtek GbE) | Up, 1 Gbps, gateway 192.168.0.1 |
| Wi-Fi (Intel AC 9260) | Disconnected |

Joining the Wi-Fi to a second network is a change to the machine's network
configuration, which QA does not make on its own, and the run downloads a
large file from a third-party server, which needs the user's go-ahead. So
Phase 26 is recorded as **blocked (external)**: it needs two live uplinks
and permission for the download.

**Later on 2026-09-25 (A+B program, A6)** the machine had two:

| Adapter | State |
|---|---|
| Ethernet (Realtek GbE) | Up, 1 Gbps, 192.168.0.27, gateway 192.168.0.1, Internet |
| Wi-Fi (Intel AC 9260) | Up, 400 Mbps, 192.168.8.20, gateway 192.168.8.1, Internet |

**REAL CURRENT-ENGINE MULTI-WAN VALIDATION PENDING**: the hardware is
there; the run still downloads from a third-party mirror and waits on the
user's go-ahead. The second network did show up in the A13 black-box run: a LAN origin the Wi-Fi cannot reach, where
the engine used to leave the last lease on the Wi-Fi for 6 s. That is fixed
(`SILENT_LEASE_GRACE`), and it is a finding about an unreachable link, not
evidence of aggregation.

What stands in the meantime, and what it does not prove:

* **Synthetic aggregation** (`multi_wan_aggregation_benchmark`, two loopback
  aliases with a hard capacity each): A alone, B alone and both, in
  Automatic mode. Results in `PERFORMANCE.md`. It measures the scheduler's
  aggregation against links whose capacity is known exactly; it says
  nothing about real routing, NAT, ISP behaviour or Wi-Fi.
* **Failover, rejoin and policy** on synthetic links: the `multilink`
  suite (a link failing, stalling, pausing; exclusion, readmission and
  address changes during a download; pinning fails closed).

How to run it when two uplinks are available:

1. Connect both adapters, each with its own gateway, and check both are
   *Up* in Options → Network.
2. Pick a large range-capable file on a fast mirror. Download it three
   times from the app: pinned to link A, pinned to link B, then with both
   allowed. Record the Inspector's per-link bytes and the SHA-256.
3. During a fourth download, disconnect one link; the download must carry
   on. Reconnect it; it must rejoin (Properties, the link's *Failovers / rejoins*).
4. Exclude one link from a running download, then include it again.
