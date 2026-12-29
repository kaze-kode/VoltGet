# Torrent Multi-WAN

VoltGet's torrents run on libtorrent (`docs/TORRENT.md`). The standard session follows Windows' route: a torrent
uses whichever adapter Windows picks, and when that route goes through an adapter the user ruled out, the torrent
waits (`WaitReason::ExcludedRoute`) rather than leak.

**Torrent Multi-WAN** runs a torrent on a **second libtorrent session**, bound to the adapters the user's policy
allows, and spreads one torrent's peers over all of them. It is the same engine, the same patched libtorrent 2.1.2
and the same resume store as every other torrent; only the session's adapter settings differ. The comparison behind
the choice of libtorrent for it is MP3 Phase G3 (`VoltGet-experiment-results/33-mp3-phase-g-torrent/G3-DECISION.md`).

## Status
- `crates/voltget-torrent-lt`: the session and its C++ shim, the scheduler (`scheduler.rs`) and the driver that
  applies it (`multiwan.rs`).
- `crates/voltget-torrent` (`engine.rs`): the engine starts the Multi-WAN session with the first torrent added with
  `AddSpec::multi_wan`, and every engine method works on a torrent in either session.
- `crates/voltget-app-api`: the setting `torrent_multi_wan`, **off by default** (`set_torrent_multi_wan`), which
  applies to torrents started from then on; `torrent_multi_wan_plan` reads how new connections are shared out now.
- The Multi-WAN session is in every build: libtorrent is always the engine, and
  `TorrentEngine::multi_wan_available()` is always true. The build feature `torrent-multiwan` of `voltget-app-api`
  is kept so older feature lists still build (it turns on `voltget-torrent/libtorrent`, which no longer changes
  anything); today it builds the Core's Multi-WAN tests (`tests/torrent_multiwan.rs`).
- Options has no control for it yet.
- **Proven on loopback only.** Physical Multi-WAN is **EXTERNAL / UNPROVEN** until the owner runs the PHYSICAL-MW
  runbook (see Evidence).

## How a torrent becomes Multi-WAN
All of the following must hold when a torrent starts (to download, or to seed), or it runs on the standard session
exactly as before, held to the default-route rule (`WaitReason::ExcludedRoute`):
- the setting is on;
- torrents do not go through a SOCKS5 proxy (proxied traffic has one path);
- the download's adapter policy leaves **two or more** adapters with an IPv4 address. The policy is the same one a
  multi-link download uses: exclusions (global and the download's own), pinning, the download's own list, metered
  networks, and adapters whose quota is spent (`multi_wan_adapters`).

A Multi-WAN torrent is pinned to its adapters, so the default-route rule does not hold it, downloading or seeding. A
torrent waiting for its route starts on its own once it can run over its own adapters instead.

Every Multi-WAN torrent shares the one Multi-WAN session. On every retry tick the Core gives the session the adapters
**all** of them may use now (the intersection), seeding torrents included. A change is applied at once, not at the
next scheduling decision. An adapter taken away stops carrying traffic at once. With none left, every Multi-WAN
torrent pauses until one returns; nothing falls back to Windows' route. A torrent the driver paused is resumed only if
the Core still wants it running.

A torrent stays in the session it was added to while it is in the engine. Turned on or off for a torrent at its next
start, it moves between sessions with its fresh resume data, so nothing is hashed again.

## What the Multi-WAN session is

| setting | Multi-WAN session | why |
|---|---|---|
| outgoing interfaces | the eligible adapters' addresses, each repeated by its slots | libtorrent hands new connections out in turn over this list |
| listen interfaces | the eligible adapters' addresses (any port) | incoming peers only on allowed adapters; trackers are announced from each listen address |
| uTP | off, both ways | outgoing uTP leaves from a listen socket libtorrent picks and ignores the adapter list (G3c) |
| DHT, local discovery, UPnP / NAT-PMP | off | not yet measured per adapter |
| reconnect time | 1 s | a reconnect after an adapter change happens at once |
| block accounting | on | verified bytes per adapter (below) |
| encryption, IP filter | as the standard session | one choice for every torrent (`the_multi_wan_session_applies_the_same_choice`, `the_multi_wan_session_has_the_filter_too`) |

## Discovery contract
| traffic | under Multi-WAN | evidence (LOOPBACK) |
|---|---|---|
| peer TCP out | only the eligible adapters, weighted by the scheduler | `one_torrent_uses_both_adapters`, `listing_an_adapter_more_often_gives_it_more_peers` |
| an adapter excluded or taken away | opens no connection; carries nothing more once it has left the plan | `an_adapter_taken_away_carries_nothing_more`; N-TOR-01 `an_adapter_out_of_a_multi_wan_torrent_opens_no_connection` (seen at the seeders, not inferred from the plan; a loop run by round count) |
| incoming peers | listened for only on the eligible adapters' addresses | session settings |
| trackers | the torrent's own, the magnet link's or the user's list; libtorrent announces from each listen address | G3b measurement; not yet re-measured per adapter on 2.1.2 |
| magnet metadata | fetched on the Multi-WAN session, over the same adapters | `a_magnet_brings_its_torrent_file` |
| web seeds | reached over the torrent's adapters and no other | WS-12 `with_multi_wan_a_web_seed_is_reached_over_the_torrents_adapters_only` |
| peers given (magnet `x.pe`) | dialled over the eligible adapters | session settings |
| DHT, LSD, UPnP / NAT-PMP, uTP | off | session settings |
| no eligible adapter | every Multi-WAN torrent paused; nothing on Windows' route | `no_eligible_wan_holds_the_torrent_until_one_returns` |

With the DHT off, a torrent that names no tracker, web seed or peer can find no one. It is refused at once, saying
so, rather than after the metadata time limit (`with_multi_wan_a_torrent_with_no_tracker_is_refused_at_once`). One
added again with resume data knows the peers it had.

## Verified accounting per adapter
What each adapter carried is counted in **verified bytes**, never raw traffic. The count is kept in the shim's alert
pump; no per-block alert crosses into Rust.
- Each block of a piece is recorded under the connection it was asked of, replaced by the one it arrived from when
  that is known first; each connection's local address names its adapter.
- When the piece **passes** its hash check, every block is charged to its adapter as **verified**, once.
- When the piece **fails**, its blocks are charged to their adapters as **failed**, never as verified.
- Padding (BEP 47) is nobody's data and is never counted.
- Pieces found on disk by a check (after an add, a restart or "Check Files Again") are never charged to any adapter.
- Bytes from a connection the peer list does not name yet (a web seed can bring a whole file within a second) are
  held by its remote address and charged once the list names it.

So the sum over the adapters equals the torrent's network-verified bytes, to the byte. Tested with a web seed
reached over two adapters and with bytes arriving while the torrent is still being added
(`with_multi_wan_a_web_seed_is_reached_over_the_torrents_adapters_only`,
`what_arrives_while_a_torrent_is_being_added_is_counted_and_charged`).

The Core charges adapter and metered-network quotas with these verified bytes: each reading's new verified bytes are
split between the adapters in proportion to what each carried since the last reading, to the byte
(`charge_adapters`, `verified_bytes_are_charged_to_the_adapters_that_carried_them_to_the_byte`). A Multi-WAN torrent's
bytes are never charged to whichever adapter Windows routes over. The engine passes on only verified bytes per
adapter; the failed count stays in the libtorrent wrapper, and the torrent's total `failed_bytes` says what bad data
cost. A liar's blocks are charged as failed to the adapter that carried them, never as downloaded, and the failed
bytes by adapter add up to the torrent's failed bytes (MA-02, `voltget-torrent/tests/multiwan_accounting.rs`).

## The scheduler (G4)
libtorrent hands new peer connections out in turn over a list of addresses. A share is a number of slots in that
list (8 by default). Decisions are taken every 2 s.
- **Water-filling by productivity.** While one adapter's connections each deliver at least 1.25 times another's,
  one slot moves to it per decision. That stops where per-connection rates meet. With two saturated links of 500 and
  100 Mbit/s, about five times the connections end up on the first. With scarce peers, connections move off a
  saturated link until it is just full.
- **Exploration.** Every eligible adapter keeps at least one slot.
- **Failure is immediate.** A lost adapter leaves the list, and every connection is remade without it.
- **Return is gradual.** A returned adapter starts at one slot and gains one per decision while it proves more
  productive. If no connection has reached it after two decisions, one reconnect gives it one to measure: a probe.
- **Rebalancing is rare, and must pay.** Slots steer new connections only. A reconnect (about a second of
  transfer) redistributes open connections when at least one has stayed on the wrong adapter for two decisions, at
  most once per 30 s. A reconnect (rebalance or probe) is tried only with at least 30 s of transfer left at the
  current rate. A rebalance that does not raise the total rate by 10 % stops rebalancing for 5 minutes.

Unit tests: `src/scheduler.rs` (`slots_stop_moving_where_per_connection_rates_meet`,
`a_lost_adapter_leaves_at_once_and_everything_reconnects`, `a_returned_adapter_no_connection_reaches_is_probed_once`,
`a_rebalance_that_gained_nothing_stops_rebalancing_for_a_while` and the rest). Through libtorrent on an emulated pair
of WANs: `tests/scheduler.rs` (`scarce_peers_move_to_the_link_with_room`,
`a_failed_wan_stops_at_once_and_a_returning_one_is_used_again`).

Measured on an emulated pair of WANs (MP3 G4, `G4-NOTES.md`; 6 rotated pairs, LOOPBACK):

| case | result |
|---|---|
| scarce peers, 64 MiB | −2.7 s, from steering alone |
| scarce peers, 256 MiB | −13.3 s (−23 %) |
| equal links | neutral |
| both links saturated, 64 MiB | neutral |
| both links saturated, 256 MiB | +1.8 s (+5 %): one fruitless rebalance; at most one per 5 minutes after that |

## Outgoing order (Torrent program S14.5: a documented limitation)
The plan is written to libtorrent grouped by adapter (`A A A A B B B B`), and libtorrent takes the list strictly in
turn, one entry per new connection. In a swarm of only a few peers the first connections can therefore all leave over
one adapter, and the scheduler corrects that only by a paid rebalance (at least 30 s of transfer left): on short
downloads a second WAN that would add capacity can go unused. Two reorderings were measured on loopback (A1: interleave
by slots; A2: each adapter's first entry first): they cut short two-link downloads by 19–51 % in the measured cases, but both made a download
slower when the second path is slow *per connection* with spare capacity on the first (A1 +75 %, A2 +26 %), and
libtorrent offers no way to move one adapter's open connections short of pausing every Multi-WAN torrent. **Rejected;
the scheduler is unchanged.** Which order is better depends on real links, which loopback cannot show: an owner decision
when PHYSICAL-MW is run (measurements in the Torrent program evidence, `s14.5/`).

A magnet whose only peers are in its link works under Multi-WAN: the search's peers are handed to the download and
count as a source, so it is no longer refused after its metadata came (`magnet_start.rs` MS-02; `docs/TORRENT.md`,
Metadata).

## Limits shared with the standard session
The global download and upload limits (the torrents' share of them) are split between the two sessions by how many
torrents each runs, so together they never exceed what was set (4 KiB/s floor each). So are the connection limit and
the upload slots (never below 2 connections and 1 slot each). A torrent's own limits apply in either session, live
(`the_shared_limits_are_split_between_the_sessions`; `docs/TORRENT.md`, Speed limits).

## Seeding
Downloading, finished and seeding are one handle: a Multi-WAN torrent that finishes seeds in the Multi-WAN session,
over its adapters, and is counted in the adapter intersection while it seeds. A torrent that starts seeding later (by
hand, after a restart, or when a seeding slot frees) is decided again: Multi-WAN when the rules above hold, else the
standard session, held to the default-route rule (it waits, and seeds by itself when the route changes).

## Restart
Multi-WAN is decided each time a torrent starts, from the setting and the policy then. A torrent that was Multi-WAN
before a restart carries on from its resume data in whichever session it is added to; nothing verified is fetched
again. The Multi-WAN session starts again with the first Multi-WAN torrent after the restart. "Complete" waits for
the same completion gate as every torrent: a flush after the last piece, the files forced to the disk, and resume
data saved after that (`docs/TORRENT.md`, Restart).

## Rules the measurements imposed
Each rule comes from a loopback measurement in G3/G3c.

| rule | why |
|---|---|
| The outgoing adapter list is never empty (`LtError::NoInterfaces`; `an_empty_adapter_list_is_refused`). | An empty list lets Windows choose the route. |
| Listen only on allowed adapters' addresses. | Trackers are announced from every listen address. |
| uTP off in a Multi-WAN session. | Outgoing uTP leaves from a listen socket libtorrent picks and ignores the adapter list. With uTP on, all 12 connections went out one adapter regardless of weights. |
| Taking an adapter away reconnects every torrent (`set_interfaces(.., reconnect: true)`), with a short `min_reconnect_time`. | libtorrent keeps existing connections when the list changes: 9–10 MB more came over a removed adapter. With the default 60 s reconnect time, the torrent stalled. |
| "Done" only after a flush has finished, the files are on the disk and resume data is saved (the completion gate). | A torrent reported every byte done and seeding while its file was still short or wrong. |
| Weights are repetition: an adapter listed three times gets three times the new connections. | Measured as 9 : 3 connections. |
| Adapters are named by address, never by friendly name. | libtorrent on Windows rejects "Ethernet" (`No such device`). |
| No Multi-WAN under a proxy. | Proxied traffic has one path. |

## Evidence
Every result carries one class:

| class | meaning | Multi-WAN today |
|---|---|---|
| **LOOPBACK** | 127.0.0.x addresses standing in for adapters, emulated links | **proven**: the tests named above, the Core's `tests/torrent_multiwan.rs` (`with_multi_wan_on_a_torrent_runs_over_both_adapters`, `an_adapter_taken_away_leaves_the_plan_and_the_torrent_finishes`, `with_multi_wan_off_a_torrent_runs_as_it_always_did`, `a_multi_wan_torrents_film_can_be_previewed_while_it_downloads`) |
| **LAN** | real adapters, peers on the local network | not run |
| **PHYSICAL-MW** | two real adapters, two independent Internet paths, peers reached over both | **EXTERNAL / UNPROVEN** |
| **PUBLIC-SWARM** | third-party peers on the Internet | not run (owner permission required) |

Physical Multi-WAN is "proven" only by a PHYSICAL-MW run that passes. Its runbook (torrent program prep 04: PM-01 to
PM-13 — throughput alone and together, binding seen in a packet capture, accounting equality, an adapter lost and
restored, an address changed, asymmetry, restart, seeding, a private torrent, scale, a proxy set mid-run) waits for
the owner: it needs two independent Internet paths, elevated capture steps and, for a public swarm, permission.
Two adapters on the same router are LAN class, not PHYSICAL-MW. Reports record no addresses. The owner's runbook is
`s14/OWNER-PHYSICAL-MW.md` in the Torrent program evidence.

The Multi-WAN suites were counted in S14 (engine accounting and attribution 7/7 ×3, Core Multi-WAN 6/6 ×3, 12/12
deterministic mutants), again in S14.5 and S15, and in the final revalidation S16 on the final tree (Core Multi-WAN
6/0, the S14 mutants 12/12): the development records.

## Building
Nothing beyond the standard build: `native/build-native.ps1` builds libtorrent 2.1.2 with VoltGet's two patches through
the overlay port `native/ports/libtorrent`, triplet `x64-windows-static-rel` (`docs/TORRENT.md`, Building). The
Core's Multi-WAN tests need `--features torrent-multiwan`.

## Licences
As for every torrent: `docs/TORRENT.md`, Building.

## Accounting fixes found by the S14 tests (2026-10-09)

- **A stop no longer loses credit.** Pieces verified between the last progress reading and a stop (pause, shutdown,
  an engine restart) were credited to no adapter: after a restart they are found on disk, not fetched. A stopping run
  now gives the Core one last reading once the torrent is held, retried until it is recorded (MR-01; mutant WM7).
- **Every verified block is credited to the adapter it came over.** The shim credited blocks of a connection still
  being made to "0.0.0.0", and forgot each connection's adapter on every peer list, so blocks judged after their
  connection closed were credited to none. An unspecified address is never recorded; what was learned is kept; an
  unknown connection is looked up again while it works (MA-03, MA-04). The bookkeeping became pure functions driven
  through a test seam (`VG_TEST_HOOKS`, never in the app) with made-up peer lists, so each guard has its own
  deterministic mutant (WM8–WM10, WM14); the earlier whole-fix mutant WM11, caught only probabilistically, was retired
  from the counted list (owner decision).
- Which adapters carry a torrent is the Core driver's plan: at the engine level alone, libtorrent may use one.
