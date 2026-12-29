# BitTorrent in VoltGet

Torrents are downloads. They have an id, a queue, a category, a priority, a
destination, a state and a place in the job store, and they reach the user
through the same table, the same menus, the same progress events and the same
error layer as everything else. This document is only about what is different.

## The engine

[libtorrent](https://libtorrent.org) **2.1.2** (BSD-3-Clause), rasterbar's C++
library, is the one torrent engine, for standard torrents and for Torrent
Multi-WAN alike. It is built with two patches of VoltGet's own (see "libtorrent
patch") and linked statically into VoltGet. Nothing else downloads a torrent in
the shipped app.

It is reached through three layers, each with one job:

* **The shim** (`crates/voltget-torrent-lt/shim/lt_shim.cpp`): a narrow C
  interface over libtorrent's session. It owns the alert pump, so no libtorrent
  alert crosses into Rust one by one: VoltGet reads cached status, a bounded
  queue of events, and the per-adapter accounting of verified bytes.
* **The FFI** (`crates/voltget-torrent-lt/src/session.rs`): `LtSession`, the
  settings VoltGet fixes (`LtConfig::settings`) and the Multi-WAN scheduler
  (`scheduler.rs`, `multiwan.rs`).
* **The engine** (`crates/voltget-torrent/src/engine.rs`): what the Core
  drives. Beside it: reading what users and peers hand over (`input.rs`,
  `bencode.rs`), resume data (`resume.rs`), the strict proxy rules
  (`strict.rs`), secrets in addresses (`share.rs`), the Torrent Creator
  (`create.rs`) and the IP filter (`ipfilter.rs`).

The Core (`crates/voltget-app-api`: `torrent_job.rs`, `torrent_seed.rs`,
`torrent_move.rs`, `torrent_rename.rs`, `rss.rs`, `speed_schedule.rs`, and the
torrent parts of `lib.rs`, `power.rs` and `dto.rs`) drives the engine exactly as
it drives the HTTP engine and the media job.

Everything a user or a peer hands VoltGet is read by VoltGet's own reader
before libtorrent sees it. A torrent libtorrent reads differently from VoltGet
(other files, other sizes, other padding) is refused when it is added. The
reader follows libtorrent 2.1.2's own rules, read refusal by refusal in the
pinned source (Torrent program S15): v2 piece layers must make up each file's
root; a hybrid needs its v1 hashes and two file lists that match entry for
entry, offsets included; a torrent needs a usable name; v2 keys need `meta
version` 2 and an unknown version is refused; from `meta version` 1 up the
info section must be canonical bencode; sizes, piece counts, piece lengths and
path depth stop at libtorrent's exact bounds; old BitComet padding files
(`_____padding_file_…`, named, not marked) are padding. A differential fuzzer
checks the rule both ways: whatever VoltGet accepts, libtorrent accepts, to the
same identities, file count and size (`voltget-torrent/tests/fuzz_inputs.rs`).

libtorrent's HTTPS (trackers, web seeds) uses its own OpenSSL 3, built with it.
VoltGet's HTTP downloads keep their own TLS stack.

**librqbit**, the engine before the consolidation, is gone from the app. It
remains a dev-dependency only: the test swarm seeds with it
(`voltget_torrent::testing`), so most tests have a second, independent
BitTorrent implementation on the other end of the wire, and the migration tests
use it to write the state VoltGet 0.x left on disk.

## What VoltGet owns, and what the engine owns

| | Owner |
|---|---|
| Identity (one job per info hash) | VoltGet |
| What is downloaded, and where | VoltGet |
| Persistence and resume across restarts | VoltGet: it keeps libtorrent's resume data, and decides when it may be believed |
| Queues, the scheduler, categories, priorities | VoltGet (libtorrent's own queue is off: `active_downloads`, `active_seeds` and `active_limit` are -1) |
| Speed limits, connection limits, upload slots | VoltGet decides; libtorrent applies them |
| Which adapters a Multi-WAN torrent may use | VoltGet |
| Peers, pieces, verification, the wire protocol | the engine |
| Which peer to ask for what | the engine (the piece order the user chose aside) |

## Two sessions

libtorrent's adapter settings belong to a session, not a torrent, so the engine
runs up to two:

* the **standard** session follows Windows' own routing — a VPN the user runs
  keeps carrying torrents — or, with a SOCKS5 proxy set, sends everything
  through the proxy and nothing else (see Proxy);
* the **Multi-WAN** session is pinned to the adapters the user's policy allows
  and spreads each torrent's peers over them. It starts with the first
  Multi-WAN torrent. See `docs/TORRENT-MULTIWAN.md`.

A torrent lives in one of them for as long as it is in the engine: downloading,
finished and seeding are states of one handle, never a second add. A torrent
asked for on the other session (Multi-WAN turned on or off) is held there, its
fresh resume data saved, and added again on the new one, so nothing is hashed
again. Both sessions share one resume store.

The engine starts with the first torrent that needs it. A VoltGet that never
downloads a torrent never opens a peer port and never joins the DHT.

## The shape of a torrent job

`CreateDownloadRequest.torrent` (additive to contract 3) carries the
`.torrent` bytes, when the user gave us a file, and the file indices to
download. The request's `url` is always a magnet link: for a `.torrent` file
the Core rebuilds the canonical one from the metadata, so every torrent row
has a source the user can copy, and two spellings of one link cannot become
two jobs.

The job record holds `TorrentJob`: the info hash, the metadata once it is
known, the chosen files and their priorities, the piece order, the user's
tracker list if any, what has been uploaded over every run, seeding time and
state, super seeding, its own connection limits, renamed files, and any move
or rename still in progress. The `.torrent` bytes live beside the job store,
at `state/torrents/<info-hash>.torrent`, so a magnet is resolved once — not
again on the next start, and not after a restart. A `.torrent` file the user
gives is validated (at most 32 MiB, every path checked) and written there when
the job is created, so its first start asks the swarm for nothing; the bytes
are not kept in the job store's JSON. A store written before this still holding
them in the request has them moved there on the torrent's next start.

### Metadata, and the phases

A magnet link arrives with no file list. Asking the swarm for one is a phase
of its own, and the row says so rather than showing a bar that has not moved:

```
FetchingMetadata → Checking → Downloading ⇄ WaitingForPeers → Complete (→ Seeding)
```

These are `DownloadSummary.torrent.phase`, additive to the contract. The
download **state** stays what the queue and the user understand — Queued,
Downloading, Paused, Completed — so nothing else in VoltGet had to learn a new
state. The frontend's status table maps the phase onto a row it already had
(`model/status.ts`).

While a magnet looks for its details, the row says how many peers the search
is connected to and how many it knows of ("Fetching metadata · 2 connected, 5
seen"), so a search that has found nobody is told apart from one waiting on
peers that have not sent the details yet
(`a_metadata_search_says_which_peers_it_has_found`,
`a_magnet_row_shows_the_peers_its_search_has_found`). The search adds the
torrent to libtorrent in upload mode, in a scratch folder, and removes it once
the details arrive; nothing is kept from it but the metadata, read by VoltGet's
reader before anything is created, and the peers it reached.

**The search's peers start the download** (Torrent program S14.5). The
download is added afresh once the details are in, so on its own it would know
no peer: a peer named only in the link (`x.pe`) was never asked again, and a
Multi-WAN magnet with only such peers was refused after its details came. The
engine now keeps, for that torrent alone, the link's peers, the peers the
search dialled or was connected to and the search's own peer list (read from
its resume data, since libtorrent closes a search-to-seed connection at once
once the details are in), bounded (16 searches, 200 peers, 10 minutes, taken
once), and hands them to the download; a private torrent is handed none
(BEP 27). The job keeps the link's peers too (`TorrentJob.peers`), so every
run's search can ask them; the job's link, its history and anything exported
carry no peer address. The search's resume data is never written to disk
(`magnet_start.rs` MS-01…MS-03, Core MS-05). Measured on loopback: a magnet
whose only peer is in its link went from never finishing to about a second; one
whose tracker answers after 400 ms from 1.37 s to 1.07 s; everything else a
tie. The gain for a DHT-only magnet (no second DHT lookup) cannot be shown on
loopback (libtorrent runs no DHT there) and is not claimed.

No size is invented before the metadata arrives: `total_bytes` is absent, and
the progress bar moves rather than filling.

A torrent whose every piece is verified but whose last writes are still being
made safe (see Restart) reads as **Checking**, never as Complete and never as
Downloading.

### Where the files go

* One file: it lands in the chosen folder, like any download.
* Several: they go in a folder of the torrent's own name, inside the chosen
  one, as every torrent client does.

The name is made safe first, and an existing path is never written into:
`Season 1` becomes `Season 1 (1)` exactly as `report.pdf` becomes
`report (1).pdf`, and the engine is handed that exact folder (libtorrent adds
no folder of its own). A single-file torrent whose name is taken goes in a
folder of the numbered name instead (`film (1)\film.mkv`), never into the
other `film.mkv`. For a magnet this is settled the moment its details arrive,
before a byte of content is written.

### Choosing files, and their priorities

Each file shown has one of five priorities: **Skip**, **Low**, **Normal**,
**High**, **Max** (libtorrent's levels 0, 1, 4, 6, 7). Skip is exactly "not
chosen"; the choice and the priorities are kept in step. Changing either
applies at once to a running torrent and is kept for every later run
(`a_high_priority_file_arrives_before_a_normal_one`,
`file_priorities_are_kept_and_skip_is_not_downloaded`,
`file_priorities_map_to_libtorrent_and_keep_the_choice_in_step`). Unticking a
file stops it arriving at once; what is already on disk stays, because removing
a tick is not asking for data to be destroyed. A torrent must keep at least one
file.

Choosing more files of a finished torrent downloads them (see S12 below). While
it seeds, that is refused: stop seeding first.

Padding files (BEP 47; libtorrent 2 pads every file of a v2 or hybrid torrent
to a whole piece) are never shown, counted, chosen or given a priority. File
indices are kept, so file *n* is still file *n*.

One honest limit of the format: a piece that straddles two files brings a
little of the neighbour with it. A file not chosen can therefore end up holding
up to one piece of real data; the tests allow exactly that and no more
(`only_the_chosen_files_are_downloaded`).

**Piece order** is per torrent, live and kept: rarest first (the default, best
for the swarm), **in order** from the start (so a file can play while it
arrives; it can slow a torrent few peers share), or **first and last pieces
first** (each wanted file's ends, enough for a player to read a header and an
index kept at the end), the rest rarest first (`in_order_pieces_arrive_from_the_start`,
`first_and_last_pieces_arrive_first`, `a_torrents_download_order_is_kept_and_shown`).

### Progress

`downloaded_bytes` and `total_bytes` count **the chosen files**, not the
torrent. Both come from the chosen files' own verified bytes, file by file:
libtorrent's wanted total counts whole pieces, so a piece shared with a file not
chosen would count beyond the choice. The total comes from VoltGet's own
reading of the metadata. ETA is the Core's usual calculation from the total
and the rate, and is absent when either is unknown.

Data quotas count only bytes **fetched from the network and verified**
(`network_verified_bytes`): never what a check found already on disk (a
restart, "Check Files Again", a migration), and never a piece that failed its
hash. Global, queue and adapter quotas all count them; an adapter quota counts
what that adapter carried (see Adapters).

### Events

libtorrent knows about every piece and every peer, thousands of times a
second. **None of it is pushed.** The Core reads one snapshot per progress
interval — the same 250 ms a file download reports at — and that snapshot is
the only torrent traffic the rest of VoltGet sees. A torrent's row, the status
bar and the Properties window are updated by the same events as everything
else, and a swarm cannot make the UI work harder than a download does.

### Seeding

A torrent uploads to its peers **while it downloads**, because that is how the
protocol works at all. When every chosen file is complete and verified it is
done: the Core marks it **Completed** — the completion window and notices
fire, queues move on — and what happens next is the seeding rule
(Options › Downloads › Torrents), or its category's (see S12):

| Rule | What happens |
| --- | --- |
| **Stop sharing** (default) | It stops the moment it completes. VoltGet is a download manager. |
| **Seed until a share ratio** | It shares until it has uploaded that multiple of its chosen size (0.1–100). |
| **Seed for a while** | It shares for that many minutes (1 minute to a week). |
| **Keep seeding until I stop it** | It shares until the user stops it. |

The rule may also limit how many torrents seed by it at once (1 to 64; no limit
by default). The rest wait in the order they finished and take a slot as one
frees; a restart keeps the line
(`seeding_by_the_rule_waits_for_a_free_slot_in_the_order_torrents_finished`).

Any finished torrent can also be seeded **by hand** (Seed), until the user
stops it (Stop Seeding). A torrent seeded by hand takes no seeding slot.

Seeding is a **facet of a completed download, not a state**, like
extraction (`torrent_seed.rs`): a task beside the job, never in the running
set. So a seeding torrent takes no queue slot, does not count against the
global download cap, and does not hold up "when all downloads finish" or
keep the PC awake. The finished torrent stays loaded in the engine and seeding
uses that same handle. The row reads *Seeding* with a live upload rate, peers
and ratio; Properties › Peers also shows how long it has seeded. A shutdown
stops seeding and the next start seeds it again; a torrent the user stopped,
or whose rule was met, stays stopped. A seeding torrent whose files turn out to
be missing or changed stops seeding and says so rather than downloading.

Seeding obeys the same adapter rules as downloading: a Multi-WAN torrent seeds
over its adapters; any other never seeds while Windows routes it over an
adapter the user ruled out (it waits, and seeds again by itself when that
changes; `a_seeding_torrent_waits_while_its_route_is_ruled_out_and_seeds_again_after`).

Tested end to end with a real second peer that can reach only VoltGet: it
downloads the whole torrent *from VoltGet*, and VoltGet stops by itself once
the ratio is met (`seeding_stops_by_default_and_by_ratio_after_sharing_with_a_peer`,
`seeding_for_a_time_stops_by_itself_when_the_time_is_up`,
`seeding_by_hand_takes_no_slot_stops_on_request_and_survives_a_restart`).

### Restart, resume and "Check Files Again"

**What is kept.** The engine keeps libtorrent's resume data — which pieces are
verified — per torrent, by its key, never its name, under
`state/torrent/lt/` (`resume.rs`): `<key>.resume`, the data libtorrent gave
without any tracker or web seed address, and `<key>.meta.json`, what the files
looked like when it was saved (each file's size and time, the folder, and
whether the torrent was running). Each is written to a temporary file, forced to
the disk and renamed into place, blob first.

**When it is believed.** Only while the description agrees with the files on
disk now: same folder, same sizes, nothing written since. Otherwise the torrent
is added without it and libtorrent hashes what is there — every valid piece is
kept, nothing verified is fetched again, at the cost of reading the files. A
torrent that was running when VoltGet stopped without shutting down cleanly
(the engine's `SESSION.lock` was left behind) is always checked
(`resume_data_is_believed_only_while_the_files_are_as_they_were`).

**When it is written.**

* A torrent the Core stops — paused, its queue stopped, VoltGet closed, or
  moved between sessions — is **held**: paused, then a flush that waits behind
  every write already queued for its files, then fresh resume data. Asked for
  before the writes land, the last pieces were saved as unfinished and fetched
  again after a restart (found by the graceful-restart loop; fixed in S10).
* Running torrents' resume data is refreshed every minute.
* At shutdown everything is paused and flushed together, resume data is asked
  for together and waited for (up to 10 s), every session is closed — which
  closes, and so flushes, every file — and only then are the files described.
  A clean end releases `SESSION.lock` (`a_shutdown_mid_download_is_clean_and_quick`).
* The session's own state (the DHT nodes it knows) is saved every 10 minutes
  while it runs, not only at a clean shutdown (`the_session_state_is_saved_while_it_runs`).

**"Complete" is earned.** The completion gate (`completion_step` in
`engine.rs`) says Complete only after every chosen file's verified bytes are
there *and* libtorrent says finished, a flush asked for after that has
finished (libtorrent can report a torrent finished while its last writes are
still queued), the files have been forced from the system's cache to the disk
(`FlushFileBuffers`), and resume data asked for after that has arrived. Until
then the phase is Checking. A torrent that becomes unfinished again (a file
damaged, more files chosen) goes back to the start of the gate
(`complete_only_after_the_flush_the_sync_and_the_resume_data_that_follow_it`).

**A torrent stopped by a write error** (a full disk, a file in use) is left by
libtorrent in error and in upload mode, and its piece state is not to be
trusted. Resumed, its error is cleared, upload mode turned off and its files
checked again; started again, it is dropped (files kept) and added afresh,
checked as after a restart (`a_file_error_clears_when_the_torrent_is_resumed`).

**Check Files Again** (a finished, paused or failed torrent; a running one is
refused — pause it first) drops what the engine holds for it and its resume
data; the next start verifies every piece from nothing. A finished torrent is
checked at once: it goes back through its queue, verifies, and completes again
— or fetches whatever it found damaged, charging quotas with only the piece it
fetched again (`check_again_finds_damage_and_repairs_it`,
`check_again_charges_only_the_piece_it_fetched_again`). A resume save already
under way when the torrent is forgotten can never bring the old data back: each
key has a generation that a forget moves on, and a save made for an earlier one
is refused (`a_save_begun_before_a_forget_does_not_bring_the_data_back`).

Removing a torrent from VoltGet stops any seeding and drops it from the
engine; its files stay unless the user asked for them to go.

Crash and restart are tested by loops run from a counted, frozen tree: forced
kills at random points, graceful restarts, and the two mixed
(`voltget-torrent/tests/crash.rs`, CR-01/02/11; ignored in a normal run, run by
round count), plus `a_kill_and_a_clean_stop_mid_download_end_whole`,
`verified_pieces_survive_repeated_stops_and_restarts` and
`a_torrent_restarted_mid_download_again_and_again_finishes_exact`.

### Torrents from VoltGet 0.x

VoltGet 0.x downloaded torrents with librqbit. Its job store opens unchanged;
librqbit's own session folder is never read and never touched. A torrent it
left half done is added to libtorrent without resume data, so its files are
checked: every piece the old engine wrote is found, only what is missing is
fetched, the files stay where they were (a `(1)` folder included), a file the
user did not choose stays as the old engine left it, and nothing runs that the
user had not running. A seeding torrent seeds again with its upload count
(`torrents_from_voltget_0x_carry_on_in_this_build`,
`a_store_written_by_voltget_0x_carries_on`, `voltget-torrent/tests/migration.rs`).

## Limits and security

Torrent metadata is not trusted. Before anything is created,
`voltget_torrent::safety` refuses a torrent whose paths are absolute, climb
out with `..`, name a Windows device (`CON`, `LPT1`), contain characters
Windows cannot store, end in a space or a dot, are too long, or are links
rather than files. The torrent is refused **whole** rather than having the
offending file dropped: a file silently missing is a bug report, a file
silently written elsewhere is an incident.

Magnet links are parsed and checked: both forms of the v1 info hash (40 hex
characters, 32 base32) and the v2 hash (`urn:btmh:1220…`), trackers kept
once in order, web seeds (`ws=`) and peers (`x.pe`) as given, the display name
used only as a name. v1, v2 and hybrid torrents are all accepted; a torrent is
filed under its v1 identity when it has one, else its v2 one, and found by
either (`a_hybrid_torrent_is_found_by_either_of_its_identities`,
`every_format_downloads_whole_however_it_is_given`). A hybrid whose v1 and v2
descriptions disagree is refused (`a_hybrid_whose_descriptions_disagree_is_refused`).

### Secrets in torrent addresses

A private tracker's passkey sits in its announce address; a web seed may be
a signed or tokenised URL; either may carry a login. **VoltGet never writes
such a secret in plain text** (owner decision, 2026-10-08):

* An address *may carry a secret* when it has a login, a query or fragment,
  or a path segment that looks like a key (`voltget_torrent::share::carries_secret`).
  Every tracker of a private torrent (BEP 27) counts as one.
* **Job store.** The torrent job is written without those addresses — its
  link, its torrent details, the user's own tracker list — and the originals
  go into one blob sealed with Windows DPAPI for the current user, exactly as
  a cookie or a site login is (`HTTP-AUTH.md`). In memory the job keeps them;
  they are opened when the store is read.
* **Fail closed.** If sealing fails (or the download came from a private
  browser window), nothing of them is written and only a mark is. If that
  mark is read, or the sealed blob does not open (another user, another
  machine, a damaged store), the job does not run or seed without them: it
  stops with `torrent_secret_unavailable` and asks for its link or
  `.torrent` again; giving either again restores it. A finished torrent keeps
  its files.
* **Kept metadata** (`state/torrents/<key>.torrent`): a cleaned copy, its
  info dictionary byte for byte, without those addresses. The user's own
  `.torrent` file is never changed.
* **Resume data** (`state/torrent/lt/<key>.resume`): written without any
  tracker or web seed address at all; the engine is given them again on
  every add.
* **Copy magnet link** leaves them out unless asked; **Export .torrent**
  never writes them (asked or not). Both report only how many were left out.
* **Torrent Creator** refuses to write such an address into a torrent.
* Errors, logs and events never carry them (addresses are cut to their host).

Duplicate protection is by info hash, checked before anything is created, so
one torrent is one job however it was offered — as a link, as a file, with
trackers or without, by its v1 or its v2 identity
(`one_torrent_is_one_job_whichever_form_arrives`). Two jobs writing one set of
files would corrupt both.

Removing a job never removes data unless the user asked for the data to go,
and then only the folder the Core created for that torrent, or its one file.

## Peer discovery

Trackers, the DHT, peer exchange and local service discovery, all from
libtorrent; a private torrent (BEP 27) uses its trackers only — its DHT, PEX and
local discovery flags are read back from libtorrent and are all off
(`a_private_torrent_uses_no_dht_pex_or_local_discovery`). Through a SOCKS5
proxy, and in the Multi-WAN session, the DHT and local discovery are off (see
Proxy and `TORRENT-MULTIWAN.md`).

**Incoming peers over IPv4 and IPv6.** The standard session listens on
`0.0.0.0` and `[::]` with one port for both, so peers know one
(`peers_connect_in_over_ipv6_and_ipv4_alike`). The port is a new free one each
time the engine starts unless the user fixes one (Options; 1024–65535, free
now). A fixed port found in use at start is replaced by a free one, with a
warning; the status says which is in use.

### Trackers

The trackers are those the torrent names and its magnet link adds, kept across
restarts (they are given to libtorrent on every add; its resume data holds
none). How VoltGet asks them:

* **Every tracker is asked**, not one tier at a time (`announce_to_all_tiers`,
  `announce_to_all_trackers`): a dead first tracker does not hold up the others
  (`a_tracker_finds_the_peer_and_a_dead_one_beside_it_does_no_harm`).
* **A tracker that asks for very short intervals is not obeyed**: libtorrent's
  floor (`min_announce_interval`) is set to 300 s. A tracker asking for one
  second gets one announce, the next about five minutes away
  (`a_tracker_asking_for_one_second_intervals_is_not_obeyed`).
* **The events are sent**: `started` first, `completed` with what was
  downloaded, `stopped` when the torrent is held, and briefly at shutdown
  (`stop_tracker_timeout` 2 s) (`a_tracker_hears_started_completed_and_stopped`).
* **The user's own list.** Properties › Trackers can replace a torrent's
  trackers with the user's list (http, https or udp, at most 50, each its own
  tier, in order). It replaces them entirely — a tracker the user took out is
  never asked — applies at once to a running or seeding torrent, is used for
  the download, for a magnet's metadata and for seeding, and is kept; clearing
  it goes back to the torrent's own (`the_users_trackers_replace_the_torrents_own`,
  `a_torrents_trackers_can_be_set_kept_and_cleared`,
  `a_torrent_asks_only_the_users_trackers`,
  `a_magnets_metadata_is_fetched_only_through_the_users_trackers`).
* **Announce now** asks every tracker of a running or seeding torrent at once.
* VoltGet sends **no scrape request** of its own. What trackers report (seeds,
  peers) is read from their announce replies.
* **What a tracker says is shown as plain text.** A tracker's warning reaches
  the tracker list as one line: addresses reduced first (so no cut can hide a
  secret), control characters as spaces, deceptive characters (direction
  overrides and the rest of the set file names use) dropped, runs of spaces
  as one, at most 200 characters (`engine::tracker_message`; HT-01 in
  `tests/hostile_peers.rs`). A tracker answering garbage, a hundred thousand
  peers or a redirect loop costs nothing but its own announces: the download
  completes from its good peer and the engine answers throughout.

A magnet link whose details no peer sends within the time limit (3 minutes)
fails with "no peer answered with this torrent's details" (`torrent_no_peers`),
rather than sitting at zero forever. A `.torrent` already has its details, so
it waits for peers instead, and its row says how many it has seen and
connected to. A torrent with no way to find peers through the proxy, or with
Multi-WAN, is refused at once with its own message and no Retry (a setting, not
the network: trying again finds the same). The engine's other errors map onto
the Core's usual error kinds, so Retry appears where retrying is worth it
(`a_torrent_that_fails_for_now_is_retried_rather_than_parked`).

### Port forwarding (UPnP, NAT-PMP)

Options › Downloads › Torrents › *Forward the torrent port on my router (UPnP /
NAT-PMP)*,
**off by default**: it changes the router's settings, which a download manager
should not do unasked. On, libtorrent asks the router over UPnP and over
NAT-PMP / PCP to forward the standard session's listening port. Peers outside
the network can then connect in, which matters most when few peers can accept
connections themselves.

* **What the router said is shown.** Options reads the listening port, the port
  the user fixed (if any), whether forwarding is asked for, and each way of
  asking's latest answer: the external port mapped, or the router's (or
  libtorrent's) reason for refusing (`torrent_port_status`;
  `the_routers_latest_answer_per_way_of_asking_is_kept`,
  `the_torrent_port_can_be_fixed_and_its_status_read`).
* Changing it restarts a running engine the way a proxy change does
  (`reload_torrent_engine`): its torrents wait in their queues and carry on
  with the new setting. So does fixing a port the running engine does not
  listen on (until S12 such a port was only kept for the next start). It never starts an engine: a VoltGet that never
  downloads a torrent never talks to the router
  (`port_forwarding_is_a_kept_choice_that_starts_nothing`).
* Through a SOCKS5 proxy nothing listens, so nothing is forwarded, whatever
  the setting (`a_proxied_session_sends_nothing_around_the_proxy`).
* The Multi-WAN session never asks a router.

**Real-router validation is pending**: it changes a real router's settings,
which waits on the owner's go-ahead.

## What Properties shows

* **Peers.** Connected and seen counts, what the torrent has uploaded, its
  ratio, upload rate and seeding time. While the torrent downloads or seeds,
  the tab also lists the peers it is connected to now: address, the client
  the peer names, how it is reached (TCP, uTP, through the proxy, or HTTP for a
  web seed), how much of the torrent it has, and what was received from and
  sent to it this session. Each peer's detail (in a tooltip and for screen
  readers) says whether it is a seed, whether the connection is encrypted,
  which side opened it, whether it is snubbed, how it was found (tracker, DHT,
  peer exchange, local discovery, or a known address — libtorrent cannot tell
  a saved peer from one a magnet link named), and, when the peers are spread
  over more than one adapter, which one carries it. The rates beside the
  totals are the window's own: the difference between two readings two seconds
  apart, and the tab says so. The list is read on demand (`torrent_peers`),
  only while the tab is open; the Core does not store it or log it
  (`the_peer_list_says_what_each_peer_has_and_how_it_was_reached`).
* **Trackers.** Each tracker the torrent announces to, with its tier and how it
  stands: not contacted, contacting, working or failing. A tracker counts as
  working when any of its endpoints works (libtorrent announces from each
  listen endpoint; an IPv6 one cannot reach an IPv4 tracker). Beside it: what
  it last said (its failure reason, or a warning, with addresses taken out),
  when the next announce is due (from the endpoints that work), and the seeds
  and peers it reported. Addresses are always shown masked (see S12). With a
  SOCKS5 proxy, a tracker that is not HTTP(S) is marked as not used.
* **Health and the piece map**, while the torrent runs: see S12.
* **The list's columns.** "Peers" is peers connected now and "Peers seen" is
  every peer the swarm has offered. The row carries no seed count, so there is
  no Seeds column; seeds connected are shown in Properties. The column was once
  titled Seeds over the seen count, which was wrong; it keeps the id `seeds` so
  saved layouts are not disturbed.

## Speed limits

* **One global download limit, whoever downloads.** HTTP, FTP and media
  transfers pace against the Core's shared budget; torrents against
  libtorrent's own limiter. Left alone, the two together could use twice the
  limit. A broker (`balance_download_cap`, on the Core's one-second beat and
  on every limit change) splits it by what is transferring: all of it to one
  side when the other is idle, otherwise in proportion to how many of each
  are running, never starving either (4 KiB/s floor). Tested: an HTTP
  download and a torrent together under a 400 KiB/s limit stay within it,
  both progressing (`http_and_a_torrent_share_one_download_limit`).
* **The global upload limit** is libtorrent's upload limit: torrents are
  what upload, downloading or seeding.
* **Two sessions, one limit.** With torrents running in both sessions, the
  torrents' share of each limit is split between them by how many torrents each
  runs, so together they never exceed it (4 KiB/s floor each; all of it to one
  when the other runs none) (`two_sessions_never_get_more_than_the_cap_together`,
  `the_shared_limits_are_split_between_the_sessions`).
* **A torrent's own limits** — its download limit (the row's speed limit) and
  its upload limit (Properties › Peers, "Same as all uploads" by default) —
  apply **at once**, to a running or a seeding torrent, and to every later run.
  The global limits are never copied into a torrent's own
  (`a_running_torrents_own_download_limit_changes_at_once`,
  `a_seeding_torrents_own_upload_limit_changes_at_once`). Measured at the
  receiving peer, a 256 KiB/s upload cap holds: 1,572,864 bytes in 6.0 s
  (`a_torrents_own_upload_limit_holds_what_it_gives_back`). A torrent's own
  limits come first, then its category's (S12).
* **The alternative speed** replaces the torrents' global limits only, by hand
  or on a schedule (S12).
* Priority orders which torrent a queue starts first; it does not weight a
  swarm's bandwidth, which libtorrent divides itself.
* **Queues** hold torrents like any download (slots, the global active
  cap; `a_queue_runs_one_torrent_at_a_time_when_that_is_what_it_allows`). A
  queue's own speed limit is a budget HTTP transfers share; it does not reach
  into the engine.

## Adapters and Windows' route

The standard session uses Windows' route: peers, trackers and the DHT go over
whichever adapter Windows picks. VoltGet holds it to the user's adapter rules:

* **A torrent never runs over an adapter the user ruled out.** When Windows'
  route to the Internet (IPv4 or IPv6) is an adapter the download may not use
  — excluded globally or for the download, not the one it is pinned to, not in
  its own list, or metered while metered adapters are refused — the torrent
  does not start and waits with `excluded_route`; a running one stops and
  waits within a tick; both carry on by themselves when the route or the rule
  changes. Adapters merely not chosen by default (a VPN) are not ruled out
  (`a_torrent_never_runs_over_an_adapter_the_user_excluded`).
* **Seeding is held the same way** (see Seeding).
* **The standard session listens only on allowed adapters.** libtorrent
  opens a listen socket per adapter and announces to trackers, runs a DHT
  node and maps ports from each, bound to that adapter's address, whichever
  adapter Windows' best route is. So the session listens only on the
  addresses of adapters the user's rules (and spent quotas) allow, from its
  first socket and whenever the rules change: an excluded adapter beside the
  route (Wi-Fi next to a VPN) carries no announce and no DHT (O-TOR-D1,
  `an_excluded_adapter_off_windows_route_gets_no_torrent_listener`).
* **A used-up adapter quota holds a torrent on its route** as it holds any
  download that adapter would carry: it waits with `quota`, a running one
  stops within a tick, and both go once Windows routes elsewhere (O-TOR-D2,
  `a_used_up_adapter_quota_holds_the_next_torrent_on_its_route`).
* **The session's own traffic is quieted** while the user's adapter rules rule
  out Windows' route: no DHT, no local discovery, no port mapping, and no
  listener but one on loopback. Back on, everything is as the session began,
  the listening port included (`a_quieted_session_closes_its_listener_and_gets_its_port_back`).
* **Adapter quotas** are charged with a torrent's verified bytes: a Multi-WAN
  torrent's by what each of its adapters carried, to the byte; any other's to
  the adapter Windows routes over (`a_torrents_bytes_count_against_the_quota_of_the_adapter_it_used`,
  `verified_bytes_are_charged_to_the_adapters_that_carried_them_to_the_byte`).

**Torrent Multi-WAN** (a setting, off by default) runs a torrent on the
Multi-WAN session over every adapter its policy allows instead:
`docs/TORRENT-MULTIWAN.md`.

## Proxy

**A SOCKS5 proxy carries torrents; nothing else does.** A SOCKS5 proxy relays
TCP, which covers peer connections, web seeds and HTTP(S) tracker
announcements. VoltGet does not send what BitTorrent also sends over UDP (the
DHT, local service discovery, uTP, UDP trackers) through it: many proxies carry
TCP only, and incoming connections never pass through any proxy. Carrying the
TCP half while the UDP half went direct would still reveal the user's address
while looking as if it did not. So with a SOCKS5 proxy set, the standard
session is strict (`LtConfig::settings`, `strict.rs`):

* every peer connection, web seed and HTTP(S) tracker request goes through the
  proxy (`proxy_peer_connections`, `proxy_tracker_connections`), with the
  proxy's account when it has one (`socks5_pw`);
* **host names go to the proxy**, never to this computer's resolver
  (`proxy_hostnames`): a tracker, a tracker's redirect or a web seed known by
  name is reached by name through the proxy and never looked up here
  (`a_tracker_named_only_inside_the_proxy_brings_the_peer_through_it`,
  `a_tracker_redirect_to_a_host_name_is_followed_through_the_proxy`,
  `through_the_proxy_a_web_seeds_name_is_resolved_by_the_proxy_only`);
* **anonymous mode** is on: no local addresses in announces, a generic client
  name;
* the DHT, local discovery, UPnP and NAT-PMP, uTP both ways and incoming TCP
  are off; the session listens on nothing but loopback, and the engine reports
  no port. libtorrent keeps one UDP socket for a proxy's UDP relay; it sends
  nothing and answers nothing (`through_the_proxy_nothing_listens_and_no_udp_leaves`);
* **UDP trackers are left out** of the list libtorrent is given, from the
  torrent, the magnet link and the user's list alike. Only HTTP and HTTPS
  trackers (by address or by name) are kept, and libtorrent is told to use only
  those (`through_socks5_no_tracker_is_reached_or_looked_up_outside_the_proxy`).
  The torrent's own bytes, and so its info hash, are not changed.

**No way around it.** A torrent left with no way to find peers through the
proxy (its only trackers are UDP, no web seed) is refused at once, saying why
and suggesting an HTTP(S) tracker or turning the proxy off
(`through_socks5_with_no_safe_way_to_find_peers_it_fails_closed`). A proxy that
stops answering stops the transfer; nothing goes around it
(`when_the_socks5_proxy_dies_nothing_goes_around_it`). A wrong password reaches
nothing (`a_wrong_proxy_password_reaches_nothing`). A proxy password VoltGet
cannot read stops torrents rather than sending them direct.

**Other proxy kinds go direct, and the settings say so.** An HTTP or SOCKS4
proxy, or "follow Windows", cannot carry a torrent. Those settings apply to
HTTP, HTTPS, FTP and media downloads, and Options › Proxy states under the
proxy that torrent traffic goes directly. With a SOCKS5 proxy it says instead
what goes through and what is off.

**The proxy account.** The engine takes the account apart from the proxy
address (percent-decoded) and hands libtorrent the user name and password
separately; neither is ever printed (`a_proxy_address_is_read_with_its_account`,
`the_engine_config_never_prints_the_proxy_password`). The Core still accepts
only letters, digits and `- . _ ~ ! $ & ' ( ) * + ,` in a torrent proxy's user
name and password: an account with any other character (a `:`, `@`, `/`, `%` or
space, for example) is refused. Torrents then fail with a message saying why
and do not start at all, rather than going direct. HTTP downloads through the
same proxy are unaffected.

**Multi-WAN is never used through a proxy**: proxied traffic has one path.

**Changing the proxy while torrents run.** The engine takes the proxy when it
starts, so a change that alters how torrents go restarts it
(`reload_torrent_engine`; the same for port forwarding and encryption):

1. running torrents are told to wait in their queues and seeding stops;
2. the old engine shuts down — every torrent's resume data saved — with its
   slot held so that no torrent can be handed it;
3. once each old run has reported, the new engine starts and the torrents
   carry on where they were. Verified pieces are kept, and seeding resumes.

A proxy change that leaves torrents going the same way restarts nothing.

**Resume data cannot bring a tracker back.** Resume data holds no tracker or
web seed address, and every add gives libtorrent the list again, filtered for
the mode in force: a torrent saved without a proxy brings no UDP tracker into
a proxied session.

**Tested.** Engine tests download through a local SOCKS5 proxy with an account
and assert that every peer was reached through it, that a name only the proxy
can resolve was never looked up here, and that nothing listens
(`through_a_socks5_proxy_every_peer_connection_goes_through_it`,
`voltget-torrent/tests/privacy.rs`). A Core test starts a torrent with an HTTP
proxy set (no tunnel through it) and switches to SOCKS5 mid-download. The
torrent is requeued, never failed, and it completes through the proxy with the
account accepted (`a_socks5_proxy_carries_torrents_from_the_moment_it_is_set`).

## Add-ons (Torrent program S11)

**Web seeds** (BEP 19, `url-list` and magnet `ws=`). A web seed's bytes go
through the same piece picker and hash check as a peer's, and are counted
once, as verified bytes, whichever source a piece came from; what failed its
hash is never counted (`failed_bytes` says what it cost). A web seed whose
data fails is dropped (`ban_web_seeds`, set explicitly). Padding (BEP 47: v2
and hybrid torrents pad every file to a piece) is never fetched and never
counted as downloaded. Ranges, no ranges, lying ranges, a file changed under
the seed, a cut connection, a stall, a redirect, a restart, Multi-WAN (the
web seed reached over the torrent's adapters, its bytes charged to the adapter
that carried them) and a proxy (a host name resolved by the proxy only) are
tested (`voltget-torrent/tests/webseed.rs`, WS-01…WS-18). libtorrent's SSRF
guard stays on (`ssrf_mitigation`, set explicitly). As libtorrent 2.1.2
implements it (`settings_pack.hpp`, `http_tracker_connection.cpp`,
`torrent.cpp`): an HTTP(S) tracker on loopback is called only on an
`/announce` path, a redirect to loopback included; a web seed on the local
network (a private range) is never called with a query string; and a web seed
on a public address may not redirect into the local network. A
host name resolved by a SOCKS5 proxy cannot be checked by it (the address is
never known here) — that is the proxy's network. BEP 17 HTTP seeds
(`httpseeds`) are not in this libtorrent build and are never used. A web seed
whose address carries a secret is kept DPAPI-sealed with the job and given to
the engine in memory only; after a restart it comes back through DPAPI, and
when the sealed copy cannot be opened nothing is asked of it at all
(`tests/torrent_secrets.rs`).

**Super seeding** (BEP 16). A per-torrent choice, kept with the job and given
to libtorrent on every add — whatever its resume data says — and live:
while it seeds, each peer is offered a piece or two at a time (libtorrent
keeps two on offer per peer), different ones to each where it can; a peer
never sees a seed. No effect while downloading; not faster for anyone; it
keeps a private torrent private, survives a pause and a restart, and keeps the
upload cap (`tests/super_seed.rs`, `torrent_create.rs`).

**Encryption** (message stream encryption). One setting for every torrent:
**Allow** (libtorrent's default: encrypted or plain as the peer prefers),
**Prefer** (when a peer offers both, the encrypted stream rather than an
encrypted handshake over a plain one — in this protocol the side receiving the
connection chooses, so it shows on incoming connections), **Require**
(encrypted only, in and out: a peer that cannot encrypt is never connected;
fewer peers). It is not anonymity. Changing it restarts the engine, so no
connection made under the old choice carries on; it is kept over a restart.
Applied the same through a proxy and on the Multi-WAN session
(`tests/encryption.rs`, `torrent_policy.rs`).

**IP filter.** A list (addresses, CIDR blocks, ranges, P2P/PeerGuardian and
eMule DAT formats; a million ranges read in about 3 s in a debug build) is
merged into ranges and handed to libtorrent whole. Lines that cannot be read
are counted, not fatal; a list with no rule at all is refused. It covers peers
in and out however they were found (given, tracker, magnet `x.pe`, resume
data, PEX, DHT), trackers and web seeds by address, both sessions, through a
proxy (a peer known by address is never asked of it). Each session is built
with the filter already in force, so after a restart no blocked peer from the
resume data is ever dialled. A change applies live and closes connections it
now blocks. Kept beside the settings (`torrent-ipfilter.bin`, checksummed):
if it cannot be read, torrents stay stopped rather than run unfiltered. Not
covered: a host name a SOCKS5 proxy resolves (`tests/ipfilter.rs`,
`torrent_policy.rs`).

**Bad peers.** Every piece is hash-checked; nothing that fails reaches the
file or the count of downloaded bytes. libtorrent's parole (`use_parole_mode`,
set explicitly): after a piece fails, every peer that sent part of it may only
fill whole pieces alone, so a peer's next bad piece is its own and bans it; a
piece that fails with one sender bans that sender. Parole governs the pieces
asked for after a failure: pieces already in flight then may all fail, so bad
data costs at most those and the liar's own one. Honest peers come off parole
with good pieces, but libtorrent also takes two trust points from every peer
in a failed piece and bans at -7: an honest peer that took part in four failed
pieces before passing one is banned too (seen with very large pieces shared by
slow peers; dependency behaviour, not a VoltGet choice). libtorrent 2.1.2 as
released could also stall a torrent for good after a failure (BP-01): the
blocks of the failed piece still in flight came back, were recorded under the
peers that sent them, all on parole, and a peer on parole may only pick a piece
whose blocks are all its own — so nobody picked it again. VoltGet's build of
libtorrent carries a patch that drops those blocks on arrival (see "libtorrent
patch" below): the piece is restored empty and a peer on parole takes it
alone. Hash checks, bans, parole and trust are libtorrent's, unchanged; no peer
is disconnected. A banned peer is
never dialled again in the session (bans are libtorrent's, kept with the
torrent's peers; its resume data keeps them too). Bans are shown per torrent.
libtorrent's smart ban (which compares block hashes once a failed piece
passes) is in the plugin set, but in our shared-piece scenarios it did not ban
the liar on any disk back end — it is not relied on; parole is what is proven.
For v2 and hybrid torrents libtorrent creates no smart ban (their per-block
hashes name the bad block) (`tests/bad_peer.rs`).

**Moving a torrent's data.** VoltGet moves the files itself, with the
torrent out of the engine: renamed on the same volume, copied (forced to the
disk, original time kept) and renamed into place on another, the original
removed only once its copy is complete. The move is journaled with the job:
one that stops part-way (a file in use, a full disk, VoltGet closing) is
finished before the torrent runs or seeds again, or moved back. Nothing at the
destination is ever replaced (refused before anything moves); running and
seeding torrents carry on afterwards; what was verified comes along when every
file arrived intact (else the next start checks them). Tested on one volume
(both modes) and to a second physical disk (`tests/torrent_move.rs`,
`torrent_move` unit tests).

**Categories and tags** are the Core's own, for torrents as for any download:
kept over a restart, changed in bulk, searched; a relabel never moves data; a
move keeps both; a torrent added again by another of its identities is the
same job with its labels untouched. A magnet's automatic category (decided
from its link, which says little) is decided again from its files when they
arrive, before anything is written; one the user chose never is
(`tests/torrent_organize.rs`).

**Share mode: not offered.** libtorrent's share mode downloads pieces only to
upload them, aiming at a share ratio; it never sets out to have the torrent.
Measured (`tests/share_mode.rs`): beside an ordinary peer that fetched the
whole file, a share-mode torrent fetched nothing at all and libtorrent called
it "finished"; where it does fetch, it keeps only the pieces it can pass on —
fragments of files. That fits neither VoltGet's job model (fetch this,
verified, to here; "finished" must mean the file) nor its accounting, and it
would upload content the user never chose to have. VoltGet never sets the
flag.

## Add-ons (Torrent program S12)

### Connections and upload slots
Every torrent shares one connection limit and one count of peers uploaded to at once (libtorrent's 200 and 8 unless
set). With a Multi-WAN session running beside the standard one, both numbers are split between them by how many
torrents each runs, so together they never exceed what was set (never below 2 connections and 1 slot each). A torrent
may have its own, lower limits. All four of a torrent's limits (download and upload rate, connections, upload slots)
are given to libtorrent together on every change: changing one never resets the others. What libtorrent holds is
read back, not VoltGet's record of what it asked.

### Alternative speed
Other speed limits for torrents only (HTTP and other downloads keep theirs): Never, Always, or At set times (days,
from–to in local time; a window that ends before it starts runs past midnight; daylight saving is followed both
ways). Switched by hand while on a schedule, the switch holds until the schedule's next start or end, then the
schedule carries on. After a restart, sleep or a clock jump it is decided again from the time it is.

### Health and the piece map
Read from what libtorrent knows while the torrent runs: seeds and peers connected, copies among them, pieces missing
and how many of those no connected peer has. "Reported" numbers are what trackers said (never scraped on the user's
behalf, never seen by VoltGet). The rule: complete (nothing missing); available (every missing piece is on a connected
peer); partial (some are on none, but a tracker reports seeds); stalled (some are on none and no tracker reports a
seed). The piece map shows at most 1 024 cells, each the pieces it stands for: verified, downloading, missing, on no
peer, not chosen.

### Tracker addresses never leave the Core
Properties shows every tracker address masked (a passkey, a login or a token as •••), and the live tracker list
carries the same masked address: the address itself never reaches the window. Editing the list sends a hidden line
back as it was shown; the Core puts the address it stands for in its place. A hidden line that was changed is refused
— the whole address must be typed again. Through a SOCKS5 proxy, a tracker the proxy cannot carry is marked "not
used"; which ones is the Core's answer, from the very rule the engine applies to the announce list (http or https with
a host; UDP never goes through the proxy), never worked out by the window — and one it has no answer for is shown as not
used (TD-18, S13).

### Renaming files
A file's path below the torrent's folder can be changed while it downloads or seeds. The name is checked as given
(nothing trimmed): no absolute path, no `..`, no reserved or Windows-invalid name, nothing that already exists (letter
case aside; a rename by letter case only goes through a temporary name). Every rename is journalled first; one VoltGet
did not see finish is settled from what is on disk before the torrent runs again. The torrent's own name stays its
identity (export, magnet link, seeding to others).

### Category rules
A category may have its own torrent limits and seeding rule. A torrent's own choice comes first, then its category's,
then the global one. Applying a change to the torrents already in the category is a choice; nothing is ever moved.

### RSS and Atom feeds
Each feed is read on its schedule (5 minutes to 7 days) and when asked, with a conditional GET (ETag / Last-Modified).
Feeds are read with a reader that never expands entities and refuses a DOCTYPE. Items are magnet links or `.torrent`
links (a page link is listed, never followed); rules pick items by words in the title. An item is added once: it is
remembered by its GUID, its info hash and its link (as hashes, never the link itself), across restarts. A `.torrent`
link may reach only the feed's own origin when that is a local address the user typed; anywhere else, never a local
address. A feed address that may carry a passkey is kept only sealed for the current Windows user (DPAPI), shown
masked; one that cannot be sealed is not added; one that cannot be opened later asks for its address again. A failing
feed waits longer each time (or as long as the server's Retry-After), alone.

### More files of a finished torrent
Choosing more files of a finished torrent downloads them: it goes back to downloading, what it has is checked (not
fetched again), and it finishes again when every chosen file's verified bytes are there — libtorrent's own "finished"
is not enough on its own around such a change (new priorities land after a disk round trip). It dials again the seeds
it knows (libtorrent 2.1.2 did not: see "libtorrent patch"). While it seeds, the change is refused (stop seeding
first).

### IPv6
Proven over `::1`: peers dialled and accepted, IPv6 trackers, the IP filter's IPv6 ranges, IPv6 through the SOCKS5
proxy. The DHT over IPv6 cannot be shown on loopback (libtorrent runs no DHT node on a loopback or link-local listen
socket): EXTERNAL, as are a LAN and a public IPv6 swarm.

**Every session has its IPv6 listen socket** (S15). libtorrent 2.1.2 loads
Windows' adapter-list API (`GetAdaptersAddresses`) lazily, and its loader marks
the library checked before it has loaded it: a second session listing its
adapters at that moment got no API and fell back to an IPv4-only list without
adapter names. Such a session had no IPv6 listen socket (while the port it
reported suggested it had), treated every socket as local network (no DHT
node, no announce to internet trackers), and kept that for the process's life.
Two sessions can start together in the app (standard and Multi-WAN), and load
widened the window (5 stalls in 30 runs under full CPU load). VoltGet's shim
now lists the adapters and routes once, on one thread, before any session is
created (`load_network_apis`); no libtorrent patch. Deterministic regression:
`ipv6.rs` `every_session_starts_after_the_adapter_list_api_is_loaded`; under
the same load the fallback went from 8 sessions in 270 to 0 in 330.

## libtorrent patch

VoltGet builds libtorrent **2.1.2** (tag `v2.1.2`, commit `6da363d2994f17c0b3c0450d124cf73a31a73847`; source
archive `arvidn-libtorrent-v2.1.2.tar.gz`, SHA-512 `682109eb…76bcea` as pinned by the vcpkg port, SHA-256
`894760cc0a17ea9c678a582d62b027b62ba2514d77bd0a6e31f461444c0a6b32`) from the vcpkg port at commit `c72a20fe`, with
two patches of its own, through an overlay port: `native/ports/libtorrent/` (the pinned port plus
`voltget-bp01-failed-piece-attempt.patch`, SHA-256 `4f82863b55706ac13003bef6ffded89483d09fbd1db6f3db254da04e721279a6`,
and, applied after it, `voltget-redial-after-more-files.patch`, SHA-256
`c357cbbfcceea4c170032931f5cac33eff60e5f0014265d101a57b39c6bc024f`, +18 lines). `native/build-native.ps1` builds with it; `native/native-libs.sha256` records the libraries built.

**What it changes** (all on the path of a piece that failed its hash check):
`include/libtorrent/aux_/torrent.hpp` and `src/torrent.cpp` — a per-piece failure generation
(`torrent::piece_fail_generation`), bumped in `torrent::piece_failed`; `torrent::on_piece_sync` no longer re-marks the
failed piece's queued requests as downloading. `include/libtorrent/aux_/peer_connection.hpp` and
`src/peer_connection.cpp` — every request (`pending_block`) records its piece's failure generation when made
(`add_request`, and the unrequested-block path); `peer_connection::incoming_piece` drops a block whose request predates
its piece's latest failure, as it drops a block already downloaded (not written; counted redundant). It follows
libtorrent's own `m_picker_generation` idiom.

**Why** (BP-01): after a failure, blocks of the failed attempt still in flight were written and recorded under their
senders — all now on parole — and a peer on parole may only pick a partial piece in which every block is its own: with
two senders' blocks in it and every peer on parole, nobody could pick it again; the torrent stalled for good, about
half the time in `tests/bad_peer.rs` BP-01. VoltGet-side recoveries using public libtorrent calls were tried first and
measured (s11/bp01 in the program evidence): flushing the disk cache released 0 of 3 stalls; a bounded silent
pause/resume released 0 of 3 (the same peers come back, still on parole); a full recheck released them but took about
90 s and once got an honest peer banned. A VoltGet-side reset of libtorrent's internal piece picker worked but made the
app depend on libtorrent internals; the fix belongs in libtorrent, and an upstream report and patch are prepared.

**Proof:** BP-01 (`tests/bad_peer.rs`, six rounds, each from fresh engines, with a leech only relays can reach) stalls
with the released 2.1.2 and completes every round with the patch; every bad-peer test and mutant passes with it.

**The second patch: a finished torrent dials its seeds again** (RN-08, S12). Finished, a torrent's peer list leaves
seeds out of the peers worth dialling, and `torrent::want_peers()` trusts that cached count; nothing recounted it when
the torrent became incomplete again (more files chosen), so with only seeds known it never dialled anyone until a peer
it had never seen turned up. `peer_list::finished_changed()` recounts when the finished state the count was made under
has changed; `torrent::resume_download()` calls it and `update_want_peers()`. No setting, filter, ban, fail count or
limit changes. Proof: `tests/more_files.rs` `a_finished_torrent_left_by_its_seed_dials_it_again_for_more_files`
stalls 3 runs of 3 with only the BP-01 patch and passes with both; the Core's RN-08 went from 4 stalls in 8 to 6 of 6.
An upstream report and patch are prepared, not submitted.

**Upgrading libtorrent** — mandatory, before any other version ships: rebase or drop each patch (drop one only if
upstream has fixed its defect), rebuild, rerun each patch's proof against the new library *without* it (BP-01 must
stall; the redial test must stall — or the patch is shown unnecessary) and *with* it (both pass), then the full torrent
qualification (every engine and Core torrent suite, the bad-peer mutants, the gate). A libtorrent version is never
shipped on the strength of an earlier version's evidence.

## Building

`voltget-torrent` always builds the engine: `voltget-torrent-lt` with its
`native` feature, which compiles the shim and links libtorrent, Boost and
OpenSSL statically. It needs:

1. **MSVC** (the toolset `cc` finds).
2. **The native tree**, built once by `native/build-native.ps1` (Windows
   PowerShell) from the pinned manifest `native/vcpkg.json` (libtorrent 2.1.2
   without its default features, OpenSSL 3.6.5, Boost 1.92.0) and vcpkg at
   the pinned commit `c72a20fe`, through the overlay port
   `native/ports/libtorrent` and the overlay triplet
   **`x64-windows-static-rel`** (`native/triplets/`: static libraries, the
   static C/C++ runtime, release only, and no source file names compiled in).
   The result is `native/vcpkg_installed/x64-windows-static-rel`, which
   `build.rs` finds by itself; `VOLTGET_LIBTORRENT_ROOT` names another tree
   built the same way. A cold build takes about 11 minutes; with a warm binary
   cache, about a minute. Nothing is downloaded at VoltGet's build time, only
   by this script.
3. **The static C runtime** for Rust code too (`+crt-static`,
   `.cargo/config.toml`): `build.rs` refuses to link libtorrent into a binary
   built against the DLL runtime. VoltGet.exe therefore needs no Visual C++
   Redistributable.

The shim's compile definitions must match the ones libtorrent was built with
(`TORRENT_ABI_VERSION=100`, `TORRENT_USE_RTC=0` and the rest, in `build.rs`).
A mismatch compiles but sees a different ABI. WebTorrent is not built
(`TORRENT_USE_RTC=0`).

**Licences** of what is linked in: libtorrent BSD-3-Clause; Boost BSL-1.0;
OpenSSL 3 Apache-2.0; and, as the port declares, Zlib, APSL-2.0 and
BSD-4-Clause portions (`aux_/route.h` among them: a BSD/macOS routing header).
`route.h` is not compiled into the Windows build: `enum_net.cpp` includes it
only under `TORRENT_USE_SYSCTL` for the iPhone SDK, and `config.hpp` sets
`TORRENT_USE_SYSCTL` only for BSD and Apple targets (checked against the
2.1.2 source, MP3 Phase O). The port's declared licence string still names it:
**the licensing review before release decides the notice text**.

## What was deliberately not built

* **Share mode** (see S11).
* **A manual ban or kick control.** Bans are libtorrent's (parole, hash
  failures) and the IP filter covers the rest.
* **Checking a running torrent.** "Check Files Again" is refused while it runs;
  the user pauses it first. A check racing live writes is an integrity risk.
* **Per-torrent seeding rules.** The rule is global or the category's; a
  torrent can be seeded or stopped by hand.
* **UDP through a SOCKS5 proxy** (UDP ASSOCIATE). libtorrent could tunnel UDP
  trackers that way; VoltGet keeps UDP off under a proxy: many proxies do not
  support it, and there is less to prove.
* **The DHT, local discovery and port mapping on the Multi-WAN session**, until
  each is measured per adapter (`TORRENT-MULTIWAN.md`).
* **Scrape requests.** Trackers' seed and peer counts come from their announce
  replies.
* **BEP 17 HTTP seeds**, **WebTorrent**, **I2P** and a built-in torrent search.

(`magnet:` and `.torrent` registration with Windows was built in the
protocol-registration work; see PROTOCOL-REGISTRATION.md.)

## Validation

Everything above is tested against real swarms built on loopback: torrents
made on the spot, seeders from librqbit (an independent implementation) or
from libtorrent itself, local trackers, relays that count what passes, peers
that send bad data, a local web origin and a local SOCKS5 proxy. Two loopback addresses
stand in for two adapters. Downloading from a public swarm fetches data from
third parties, and is not done without the user's explicit permission. That
check, with a well-seeded public torrent over DHT and UDP trackers, is
**pending that permission** (**PUBLIC SWARM VALIDATION PENDING**).

The test swarm's torrents are made by librqbit 9.0.1, whose `create_torrent`
writes one piece hash too many when the content is a whole number of pieces;
libtorrent and VoltGet's reader rightly refuse such a file, so test content is
never an exact multiple of the piece length. VoltGet's own Torrent Creator
uses libtorrent.

**Hostile input and endurance** (Torrent program S15). The differential fuzzer
above (seed corpus of real v1, private, v2 and hybrid torrents, magnet links
and bencode; 15 minutes per target in the counted run); peers serving the
metadata of hostile torrents (`../` paths, a Windows device name, two files
Windows would merge: refused, nothing created); a hostile tracker (HT-01); and
an endurance test that runs every torrent feature together on the Core —
rename while downloading, pause and resume, move, Multi-WAN over two adapters,
seeding, Check Files Again, the alternative speed, removal — checking every
round byte for byte and failing on any monotonic growth of handles, private
memory or threads (`voltget-app-api/tests/torrent_endurance.rs`). It ran for
**2 hours** (624 rounds; handles 358 → 359, private memory 32.0 → 33.2 MiB,
threads 35 → 35): an owner-approved reduction of the original 8-hour
requirement, which has **not** been run and is not claimed. A 2-hour run cannot
rule out slow growth that 8 hours would have shown.

**How the evidence is counted.** Every stage of the Torrent program counted its
runs, mutants and gates only from one frozen tree, fingerprinted before and
after; a chain with any failure was not counted, whatever else it proved. The
final revalidation (S16) ran on the S15 tree (`7d4ad2b`, tree `87bc179d`,
libtorrent `938037188a14517a`, patch set `0e15bc45ff67e0f0`): 58 of 58
deterministic mutants caught, the whole Core suite and every torrent suite
green, a release build with a clean release binary check. The final report,
with every stage's evidence, is the development records.

### Maturity matrix

| Capability | State | Evidence |
|---|---|---|
| `.torrent` file, magnet | tested | `tests/torrent.rs`: `a_torrent_file_downloads_into_its_own_folder_and_verifies`, `a_magnet_link_finds_its_details_before_it_downloads_anything` |
| Metadata from a peer, a file as its own metadata | tested | `a_torrent_file_is_its_own_metadata_even_with_no_peer_to_ask`; magnet search progress: `a_metadata_search_says_which_peers_it_has_found` |
| v1, v2, hybrid; one job per torrent | tested | `tests/torrent_v2.rs`, `a_hybrid_torrent_is_found_by_either_of_its_identities` |
| Local swarm (loopback seeders, SOCKS5 proxy) | tested | `voltget-torrent/tests/local_swarm.rs` |
| Public swarm, DHT, UDP/HTTP trackers on the Internet | **external validation pending** (permission) | — |
| A peer that goes away and comes back | tested | `a_peer_that_goes_away_and_comes_back_is_picked_up_again`, `a_peer_leaving_and_returning_again_and_again_does_not_fail_the_torrent` |
| Restart mid-transfer, crash | tested | `a_torrent_survives_a_restart_without_downloading_it_again`, `a_held_torrent_comes_back_after_a_restart_with_what_it_verified`, `verified_pieces_survive_repeated_stops_and_restarts`, `a_kill_and_a_clean_stop_mid_download_end_whole`; loops CR-01/02/11 (`tests/crash.rs`, run by round count) |
| Completion only once on disk | tested | `complete_only_after_the_flush_the_sync_and_the_resume_data_that_follow_it`, `a_finished_torrents_files_are_forced_to_the_disk_and_the_round_recorded` |
| Trackers: all tiers, events, interval floor, user's list, announce now | tested | `a_tracker_finds_the_peer_and_a_dead_one_beside_it_does_no_harm`, `a_tracker_hears_started_completed_and_stopped`, `a_tracker_asking_for_one_second_intervals_is_not_obeyed`, `the_users_trackers_replace_the_torrents_own`, `a_torrents_trackers_can_be_set_kept_and_cleared` |
| Private torrents: trackers only | flags tested; packets not yet observed | `a_private_torrent_uses_no_dht_pex_or_local_discovery` |
| Incoming peers over IPv6 | tested on loopback | `peers_connect_in_over_ipv6_and_ipv4_alike`, `voltget-torrent/tests/ipv6.rs`; DHT over IPv6, LAN and public IPv6: EXTERNAL |
| Preview while downloading | tested | the largest chosen media file, its start fetched first: `a_files_start_comes_first_when_wanted_and_only_verified_bytes_are_copied`, `a_torrents_film_can_be_previewed_while_it_downloads`; `docs/PREVIEW.md` |
| File selection, changed while running | tested | `only_the_chosen_files_are_downloaded_and_counted` |
| Per-file priority (Skip, Low, Normal, High, Max), live | tested | `a_high_priority_file_arrives_before_a_normal_one`, `file_priorities_are_kept_and_skip_is_not_downloaded` |
| Piece order (rarest, in order, first and last) | tested | `in_order_pieces_arrive_from_the_start`, `first_and_last_pieces_arrive_first`, `a_torrents_download_order_is_kept_and_shown` |
| Port forwarding (UPnP, NAT-PMP / PCP), its status, a fixed port | tested without a router (off by default; never through a proxy); **real-router validation pending** | `the_routers_latest_answer_per_way_of_asking_is_kept`, `port_forwarding_is_a_kept_choice_that_starts_nothing`, `the_torrent_port_can_be_fixed_and_its_status_read` |
| Seeding: off by default, ratio, time, by hand, active-seed limit, across a restart | tested | `seeding_stops_by_default_and_by_ratio_after_sharing_with_a_peer`, `seeding_for_a_time_stops_by_itself_when_the_time_is_up`, `seeding_by_hand_takes_no_slot_stops_on_request_and_survives_a_restart`, `seeding_by_the_rule_waits_for_a_free_slot_in_the_order_torrents_finished` |
| One download limit shared with HTTP | tested | `http_and_a_torrent_share_one_download_limit` |
| Limits split between the two sessions | tested | `two_sessions_never_get_more_than_the_cap_together`, `the_shared_limits_are_split_between_the_sessions` |
| A torrent's own limits, live | tested | `a_running_torrents_own_download_limit_changes_at_once`, `a_seeding_torrents_own_upload_limit_changes_at_once`, `a_torrents_own_upload_limit_holds_what_it_gives_back` (measured at the receiving peer) |
| Queue limits | tested | `a_queue_runs_one_torrent_at_a_time_when_that_is_what_it_allows` |
| Data quotas | global, queue and adapter quotas count network-verified bytes only | `a_torrents_bytes_count_against_the_quota_of_the_adapter_it_used`, `check_again_charges_only_the_piece_it_fetched_again`; `docs/QUOTAS.md` |
| Adapters: route guard on the standard session | tested | `a_torrent_never_runs_over_an_adapter_the_user_excluded`, `a_seeding_torrent_waits_while_its_route_is_ruled_out_and_seeds_again_after`, `a_quieted_session_closes_its_listener_and_gets_its_port_back` |
| Adapters: Torrent Multi-WAN (a second libtorrent session bound to the eligible adapters; setting off by default) | LOOPBACK tested; **PHYSICAL-MW: EXTERNAL** | `voltget-app-api/tests/torrent_multiwan.rs`, `voltget-torrent-lt/tests/multiwan.rs`, `scheduler.rs`; `docs/TORRENT-MULTIWAN.md` |
| Strict SOCKS5 proxy | tested | `a_socks5_proxy_carries_torrents_from_the_moment_it_is_set`, `through_a_socks5_proxy_every_peer_connection_goes_through_it`, `voltget-torrent/tests/privacy.rs`, `when_the_socks5_proxy_dies_nothing_goes_around_it` |
| Encryption, IP filter, web seeds, super seeding, bad peers, moving data | tested | see S11 |
| Check again (recheck) repairs damage | tested | `check_again_finds_damage_and_repairs_it` |
| A write error recovers | tested | `a_file_error_clears_when_the_torrent_is_resumed` |
| A failure that may pass is retried | tested | `a_torrent_that_fails_for_now_is_retried_rather_than_parked` |
| Torrents from VoltGet 0.x (librqbit) | tested | `torrents_from_voltget_0x_carry_on_in_this_build`, `a_store_written_by_voltget_0x_carries_on`, `voltget-torrent/tests/migration.rs` |
| Magnet whose peers are only in its link, or found by its search | tested | `magnet_start.rs` MS-01…MS-03 (MS-02 with Multi-WAN), Core MS-05; a private torrent is handed no peer |
| Hostile input: reader parity with libtorrent, hostile metadata, hostile tracker | tested, fuzzed | `fuzz_inputs.rs` (differential), `hostile_peers.rs` HM-01…HM-04, HT-01; BitComet padding torrents download (HM-04) |
| Every session listens on IPv6 (adapter-list race) | tested | `every_session_starts_after_the_adapter_list_api_is_loaded` |
| Endurance, every feature together | **2 h** (owner-approved deviation); 8 h **not claimed** | `voltget-app-api/tests/torrent_endurance.rs` (ignored in a normal run; `VOLTGET_SOAK_MINUTES`) |
| Real router, public swarm, DHT, physical Multi-WAN, clean Windows VM | **EXTERNAL** (owner-run or permission pending) | see Validation and `TORRENT-MULTIWAN.md` |

## Known limits

What is understood and left as it is, with the reason; none is a known defect of
VoltGet's own code.

* **The end-game tail with a silent peer** (S14.5). Near the end, libtorrent
  adds one already-requested block per pick, at random, and its snub needs
  download quota an idle socket does not have; no public setting moved the tail
  beyond run-to-run spread. Only a picker change in libtorrent would target it
  (a native patch: owner decision, not proposed on loopback evidence).
* **TCP-only peers start about 3 s later**: libtorrent dials uTP first
  (`utp_connect_timeout`), once in a magnet's search and again in the download.
  libtorrent's behaviour, and qBittorrent's.
* **A connection whose far end died without a reset** is kept until
  libtorrent's dead-peer rule (`peer_timeout`, 120 s). Seen only with every CPU
  core saturated (S15); no timeout changed.
* **IF-05 / IF-07**: "a torrent never got going" was seen twice in the program
  (S11 once, S14 once), never since (0 of 53 targeted repeats, none in S15's
  hunt or S16). Not fixed, not proven harmless: its cause is **unproven**.
* **Multi-WAN outgoing order**: in a small swarm the first connections can all
  leave over one adapter until a paid rebalance (`TORRENT-MULTIWAN.md`,
  "Outgoing order").
* **Private torrents**: their DHT, PEX and local-discovery flags are read back
  off from libtorrent; their packets have not been observed on a wire.
* **`aux_/route.h` licensing** (see Building): not compiled on Windows; the
  notice text is for the licensing review before release.
