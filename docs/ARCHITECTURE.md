# VoltGet Core — Architecture

Native Rust download engine. Owns the whole transfer lifecycle; the desktop
shell is a client of it, not the other way round.

## Boundaries

```
DownloadSession                 one download, start to verified finish
 ├─ InterfaceManager            which adapters exist and can carry traffic
 ├─ InterfaceClient  (per NIC)  owns its own connections — never shared
 │    └─ bound socket           IP_UNICAST_IF + bind(source) + TLS
 ├─ ChunkLedger                 who owns which bytes, what is on disk
 │    └─ RangeSet               interval arithmetic, no download concepts
 ├─ policy                      chunk sizing, EWMA, link health, backoff
 ├─ DiskWriter                  positioned writes, bounded queue, fail-loud
 ├─ ResumeStore                 atomic crash-safe manifest
 └─ TelemetryCollector          aggregated progress at a fixed cadence
```

Each layer is testable without the ones above it. `RangeSet` knows nothing about
HTTP; `ChunkLedger` knows nothing about speed; `policy` knows nothing about I/O.
That separation is why the 100k-byte interleaved steal/release/commit invariant
test can exist at all.

## Crate layout

| Crate | Purpose |
| --- | --- |
| `voltget-core` | The engine. No Tauri, no Electron, no UI. |
| `voltget-cli` | Headless driver, diagnostics, benchmark harness. |
| `voltget-testserver` | An origin that misbehaves on demand, for tests. |
| `voltget-torrent` | BitTorrent: input, path safety, and the engine the Core drives. |
| `voltget-torrent-lt` | The libtorrent 2.1.2 shim (C++, statically linked, two pinned overlay patches), its FFI, and the Torrent Multi-WAN scheduler. |
| `voltget-debrid` | Debrid providers. Produces links and file lists; opens no sockets of its own. |
| `voltget-archive` | Archives: detection, multi-volume grouping, safety limits, and the 7-Zip adapter. Takes paths and nothing else. |
| `voltget-helpers` | Optional external programs (FFmpeg, yt-dlp, 7-Zip): approved-build resolution and confined execution. |

The core is deliberately reusable by a Tauri shell, a CLI, a background service,
or a test harness. Nothing in it references a window, a tray, or an IPC channel.

## The rules that keep files correct

These are not style preferences. Each one corresponds to a defect found in the
2.0.0 Node engine that produced a silently wrong file.

**One representation of progress: byte ranges.** 2.0.0 wrote its sidecar as
ranges from the periodic save and as *chunk indices* from pause. After a runtime
chunk split an index no longer described a fixed span, so resume reinterpreted
index `n` as `[n·chunkSize, (n+1)·chunkSize)` and marked never-downloaded bytes
complete. There is now exactly one representation, and it is what gets persisted.

**A byte is committed only after the disk accepts it.** Network arrival is not
progress. Commits are prefix-only, so a gap can never be skipped over.

**Writes are awaited before commit; data is synced before the manifest.**
Reversing either gives you a progress bar ahead of the disk, or a manifest
promising bytes the page cache never flushed.

**A byte is leased to exactly one worker.** Work stealing shortens a lease in
place and the victim learns through `clamp()`, so two workers cannot race on the
seam.

**Disk failures are terminal.** The first write error poisons the writer
permanently. 2.0.0's error path could be short-circuited by an unrelated
"chunk finished" flag, so an injected `ENOSPC` produced a file of zeros reported
as `done`.

**Identity is proven, not assumed.** A validator is captured at probe time and
re-checked on every response. Weak ETags never authorise resume: RFC 9110 defines
them as equal for representations that may differ byte for byte, which is the
opposite of what range assembly needs. Where there is no validator to re-check
(none, or only a weak ETag) and no digest, nothing can prove a file is one version;
a segmented download samples it instead (the Volt Integrity Guard, IDM-REA
feature 1): a request that starts after bytes already written asks 16 KiB early
and compares them as they arrive (boundary witnesses, at most a 256th of the
file), bytes received twice at steal seams are compared for free, and four
windows are fetched again before the file takes its name, each over an adapter
that did not write it (`session::seam`, `source::verify_spread_across`). A
difference any of these sees lets every byte go, and a bounded ladder restarts
it: segmented, then one stream on one adapter, then not again by itself. A
difference none of them covers is not seen: the report says `Sampled`, never
verified.

## Real NIC binding

Two mechanisms, applied together, because they fail differently:

- **`bind()` to the adapter's source address** pins the source. Windows has used
  the strong host model since Vista, so an impossible source/route pairing fails
  the connect outright rather than leaking out of another adapter.
- **`IP_UNICAST_IF`** pins the egress interface during route lookup, overriding
  metric-based selection between two default routes. This is what 2.0.0 lacked:
  it set only Node's `localAddress`, leaving egress to route metrics on a machine
  with two default gateways.

A connection Windows will not pin with `IP_UNICAST_IF` is not made (NET-D3b):
the source address alone keeps it on its adapter only under the strong host
model, a default that weak-host sending (some VPN and virtualisation setups)
turns off, and then it could leave by another adapter.

`IP_UNICAST_IF` takes the index in **network byte order for IPv4** and **host
order for IPv6**. Getting that backwards selects a nonexistent interface, traffic
falls back to the default route, and bonding silently becomes one link. A
regression test pins it, and the production path calls the same helper the test
asserts on.

Every connection yields a `BindingProof` carrying the source address the kernel
actually assigned. A connection whose source does not match is refused rather
than credited to the wrong link — the scheduler must never account bytes to an
adapter that did not carry them.

Loopback destinations skip `IP_UNICAST_IF`: the packet never leaves the host, so
naming an egress adapter is meaningless and can fail the connect.

## Why connection pools are not shared

The requirement is that a Wi-Fi connection is never reused by an Ethernet worker.
Configuring a shared pool to honour that puts the invariant in configuration,
where a later refactor breaks it silently while every test still passes.

Instead each `InterfaceClient` owns its connections outright. A connection is
only reachable from the client that created it, and that client is bound to one
adapter. Cross-interface reuse is not prevented by a check — it is
unrepresentable.

## HTTP/2

Supported via ALPN, but it is **within-link** concurrency only. Many H2 streams
still ride one TCP connection and therefore one network path. Each interface gets
its own connection and its own H2 session. The protocol version is an
optimisation inside a link, never a substitute for a second link.

## HTTP/3

A third transport under the same per-adapter client (`net/quic.rs`, MP3
Phase D): an HTTP/3 connection is one more kind of pooled connection, so the
range scheduler, ledger, integrity, resume and security policy are the same
whatever carried the bytes. Used only when the user turns it on and an HTTPS
origin offers it with `Alt-Svc` on the same host; never through a proxy;
each adapter has its own QUIC endpoint on a UDP socket bound and pinned like
its TCP sockets. A QUIC connection that cannot be made marks HTTP/3 broken
for that origin on that adapter (5 min, doubling) and TCP carries on. Off by
default: measured, it is not faster than HTTP/2 here and costs 3–4× the CPU.

## Scheduling

Work is **pulled**, not pushed. A worker asks the ledger for a chunk when it
frees up, so a link twice as fast asks twice as often and gets roughly twice the
bytes with no ratio computed anywhere. This self-corrects continuously when a
link degrades mid-download. Static pre-division — "10 GB over 4 links is 2.5 GB
each" — cannot adapt and guarantees the download finishes no sooner than its
slowest link's share.

Pull-based balancing fixes *how many* chunks a link gets but not *how big*. Chunk
size therefore targets **equal time, not equal bytes**: roughly
`link_speed × target_duration`, so a 200 Mbps and a 30 Mbps link each finish a
chunk in about the same wall-clock time and arrive at the end together. Sizing by
bytes is what produces the classic straggler.

Near the end, sizes shrink toward `min_chunk` so the last chunks are small and
cheap to steal. When nothing is free, a worker steals the tail of the lease with
the most un-received work, preferring a victim on another link.

Concurrency per link scales with measured throughput and retreats on errors or
429/503. Workers are spawned to the cap and each re-checks whether its slot is
within the link's *current* target, so concurrency tracks reality in both
directions.

## Memory

Bounded by construction:

- Per connection: the HTTP client's own read buffer over HTTP/1.1; over
  HTTP/2, what has arrived and not been read, up to the stream's flow-control
  window (16 MiB; `docs/PERFORMANCE.md`, Advanced A)
- Write queue: `disk_queue_depth` writes (32 at defaults), each one body frame
  as its connection delivered it
- Ledger: proportional to the number of *discontiguous* committed ranges, which
  stays small because ranges coalesce on insert

When the disk is slower than the network the write queue fills, `write_at`
blocks, the read loop stops pulling from the socket, and TCP backpressure does
the rest. Peak RAM does not grow with link speed.

## Honest reporting

`multi_link_active` is true only when more than one link committed bytes in the
current interval. A link that is connected but idle does not count. Every
fallback to a single link carries a reason string. The UI is expected to show
that reason rather than imply bonding that is not happening.

## Torrents

Torrents are downloads of the Core like any other (queue, store, events, errors),
but their transfer is libtorrent's, not `DownloadSession`'s. The split
(`docs/TORRENT.md` for the whole of it):

```
Core (voltget-app-api)          job, queues, limits broker, seeding facet, route guard,
 │                              per-adapter quota charging, DPAPI-sealed tracker secrets
 └─ TorrentEngine (voltget-torrent)   identity (v1/v2/hybrid), VoltGet's metainfo reader
     │                                (libtorrent-parity), resume trust, completion gate,
     │                                strict SOCKS5 rules, magnet search hand-over
     └─ LtSession (voltget-torrent-lt)  FFI over the C++ shim; alert pump, cached status,
         │                              verified bytes per adapter; Multi-WAN scheduler
         ├─ standard session            Windows' route, or strict SOCKS5 (nothing else)
         └─ Multi-WAN session           bound to the policy's adapters; no uTP, DHT, LSD
```

The same file rules hold in their torrent form: only verified bytes of the chosen
files count as progress; a recheck, a migration or a check of files already on disk
never charges a quota; "Complete" waits for a flush, `FlushFileBuffers` and fresh
resume data after the last piece; resume data is believed only while the files are
as they were described. librqbit is a test-only dependency (the test swarm's
seeder); the shipped dependency graph has none.

## What is deliberately not here

- **No relay, VPS, tunnel or proxy aggregation.** Connections go directly from
  each local adapter to the origin. There is no VoltGet-operated server anywhere
  in the data path, and none is planned.
- **No routing-table changes, no TUN/TAP, no packet interception, no WinDivert.**
  Per-socket binding only. Ordinary multi-link downloads need no administrator
  rights.
- **No TLS verification bypass.** There is no switch to disable it.

See `MULTILINK.md` for what aggregation can and cannot achieve without a
cooperating endpoint.
