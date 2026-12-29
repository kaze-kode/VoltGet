// SPDX-License-Identifier: AGPL-3.0-only
//! The torrent engine, as the Core drives it: libtorrent.
//!
//! One engine per Core, started when the first torrent needs it and shut down
//! with the Core. Everything the Core asks for is a plain call — add, pause,
//! resume, remove, select files, read a snapshot — and nothing is pushed back:
//! the Core polls [`TorrentEngine::snapshot`] on its own progress interval, as
//! it does for a file download. A torrent swarm produces events by the
//! thousand per second; none of them reach VoltGet's windows.
//!
//! **Sessions.** libtorrent's adapter settings are session-wide, so the
//! engine runs up to two sessions:
//!
//! * the **standard** session follows Windows' own routing — a user's VPN
//!   keeps carrying torrents — or, with a SOCKS5 proxy set, sends everything
//!   through the proxy and nothing else (no listener, no DHT, no local
//!   discovery, no port mapping, no uTP, no UDP tracker);
//! * the **Multi-WAN** session is pinned to the adapters the Core's policy
//!   allows and spreads each torrent's peers over them.
//!
//! A torrent lives in one of them for as long as it is in the engine:
//! downloading, finished and seeding are states of one handle, never a second
//! add. Moving between sessions (Multi-WAN turned on or off) carries the
//! torrent's fresh resume data across, so nothing is hashed again.
//!
//! **What VoltGet keeps.** Identity, persistence of the job, queueing and the
//! seeding rules stay the Core's. The engine keeps libtorrent's resume data
//! (which pieces are verified) under the Core's state folder, by the
//! torrent's key, and believes it only while the files are as they were
//! ([`crate::resume`]).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
pub use voltget_torrent_lt::Encryption;
use voltget_torrent_lt::{LtAdd, LtConfig, LtEvent, LtId, LtSession, Socks5};

use crate::input::{InfoHash, InfoHashes, MagnetLink, TorrentInfo};
use crate::resume::{SessionMarker, Store};
use crate::{TorrentError, TorrentResult};

/// The engine's id for one torrent. Only the Core's job id is ever shown.
pub type TorrentHandleId = usize;

/// How the engine is set up for this machine.
#[derive(Clone)]
pub struct TorrentEngineConfig {
    /// Where the engine keeps its own state: resume data and the DHT's
    /// routing table. Never the torrent data.
    pub state_dir: PathBuf,
    /// Keep verified pieces across stops and restarts (resume data), so a
    /// torrent is hashed once rather than every time it starts.
    pub fast_resume: bool,
    /// Everything through this SOCKS5 proxy (`socks5://[user:pass@]host:port`,
    /// account percent-encoded). With one set, nothing listens and the DHT,
    /// local discovery, port mapping, uTP and UDP trackers are off: they
    /// would reach the network around the proxy.
    pub socks5_proxy: Option<String>,
    /// The port to listen on for peers; `None` asks the OS for one.
    pub listen_port: Option<u16>,
    /// Find peers through the DHT as well as through trackers.
    pub dht: bool,
    /// How often the session's state (the DHT nodes it knows) is saved while
    /// it runs, besides at a clean shutdown: a crash then loses at most this
    /// much of it.
    pub session_state_every: Duration,
    /// Announce on the local network.
    pub local_discovery: bool,
    /// Ask the router (UPnP, NAT-PMP/PCP) to forward the listening port. Off
    /// unless the user turns it on: it changes the router's settings. Never
    /// with a proxy (nothing listens then).
    pub port_forwarding: bool,
    /// How long a magnet link may look for its metadata before VoltGet gives
    /// up and says so.
    pub metadata_timeout: Duration,
    /// Peers to try immediately, for a test that runs both ends itself.
    pub initial_peers: Vec<SocketAddr>,
    /// Never contact a tracker. Tests set this; users do not.
    pub disable_trackers: bool,
    /// Several peers share one address (a test swarm on 127.0.0.1).
    /// Tests set this; users do not.
    pub local_test_swarm: bool,
    /// How libtorrent reads and writes the files (S8 decides the default).
    pub disk_io: voltget_torrent_lt::DiskIo,
    /// Peer connection encryption, for every session.
    pub encryption: voltget_torrent_lt::Encryption,
    /// Addresses no peer, tracker or web seed may use, in force from each
    /// session's first moment ([`crate::ipfilter`]). Empty: none.
    pub ip_filter: Arc<Vec<voltget_torrent_lt::IpRange>>,
    /// No IPv6 address may be used either, from each session's first moment.
    /// The Core changes it live ([`TorrentEngine::set_ipv6_blocked`]).
    pub block_ipv6: bool,
    /// Peer connections open at once over every torrent, and peers uploaded
    /// to at once (`None`: libtorrent's own, 200 and 8). Shared between the
    /// sessions, so together they never exceed it.
    pub connections_limit: Option<u32>,
    pub upload_slots: Option<u32>,
    /// The addresses the standard session may listen on, when the user's
    /// adapter rules rule some adapters out; `None` listens on every
    /// adapter (`0.0.0.0` and `[::]`). libtorrent makes one listen socket
    /// per adapter and announces to trackers, runs a DHT node, local
    /// discovery and port mapping from each, so a ruled-out adapter must
    /// have no socket at all (O-TOR-D1). An empty list listens on loopback
    /// only. The Core changes it live ([`TorrentEngine::set_standard_listen`]).
    pub listen_only: Option<Vec<IpAddr>>,
}

impl std::fmt::Debug for TorrentEngineConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The proxy address may carry an account: never printed.
        f.debug_struct("TorrentEngineConfig")
            .field("state_dir", &self.state_dir)
            .field("fast_resume", &self.fast_resume)
            .field("socks5_proxy", &self.socks5_proxy.as_ref().map(|_| "<set>"))
            .field("listen_port", &self.listen_port)
            .field("session_state_every", &self.session_state_every)
            .field("dht", &self.dht)
            .field("local_discovery", &self.local_discovery)
            .field("port_forwarding", &self.port_forwarding)
            .field("metadata_timeout", &self.metadata_timeout)
            .field("initial_peers", &self.initial_peers)
            .field("disable_trackers", &self.disable_trackers)
            .field("local_test_swarm", &self.local_test_swarm)
            .field("disk_io", &self.disk_io)
            .field("encryption", &self.encryption)
            .field("ip_filter_ranges", &self.ip_filter.len())
            .field("block_ipv6", &self.block_ipv6)
            .field("connections_limit", &self.connections_limit)
            .field("upload_slots", &self.upload_slots)
            .field("listen_only", &self.listen_only.as_ref().map(Vec::len))
            .finish()
    }
}

impl Default for TorrentEngineConfig {
    fn default() -> Self {
        Self {
            state_dir: std::env::temp_dir(),
            listen_port: None,
            session_state_every: Duration::from_secs(600),
            dht: true,
            local_discovery: true,
            port_forwarding: false,
            metadata_timeout: Duration::from_secs(180),
            initial_peers: Vec::new(),
            disable_trackers: false,
            local_test_swarm: false,
            fast_resume: true,
            socks5_proxy: None,
            disk_io: voltget_torrent_lt::DiskIo::Default,
            encryption: voltget_torrent_lt::Encryption::Allow,
            ip_filter: Arc::new(Vec::new()),
            block_ipv6: false,
            connections_limit: None,
            upload_slots: None,
            listen_only: None,
        }
    }
}

/// A torrent's metadata and the bytes it came in, so a magnet never has to
/// ask the swarm twice — not on the next start, and not after a restart.
#[derive(Debug, Clone)]
pub struct ResolvedTorrent {
    pub info: TorrentInfo,
    pub torrent_bytes: Bytes,
}

/// What phase a torrent is in, as far as the engine can tell.
///
/// This is not VoltGet's download state: the Core maps it onto one, together
/// with what it knows itself (whether the user paused it, whether its queue
/// is running). These are only the engine's own facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentPhase {
    /// Hashing what is already on disk, before transferring anything.
    Checking,
    /// Connected, or looking for peers.
    Downloading,
    /// Every selected file is complete, verified and on disk.
    Complete,
    /// Paused inside the engine.
    Paused,
    /// The engine gave up on this torrent.
    Error,
}

/// Verified bytes that came over one local address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterBytes {
    pub local: IpAddr,
    /// Blocks of pieces that passed their hash check (exact; no duplicate,
    /// no failed piece, nothing read from disk).
    pub verified: u64,
    /// Blocks of pieces that failed their hash check, by the adapter they
    /// came over (never counted as downloaded).
    pub failed: u64,
    pub connections: u32,
    pub download_bps: u64,
}

/// Which ways of finding peers beyond its trackers a torrent may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TorrentDiscovery {
    /// The DHT (BEP 5).
    pub dht: bool,
    /// Peer exchange (BEP 11).
    pub pex: bool,
    /// Local service discovery (BEP 14).
    pub lsd: bool,
}

/// What a magnet link's metadata search has found so far: the peers it is
/// connected to (any of them may send the metadata) and the peers it knows of.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetadataSearch {
    pub peers_connected: u32,
    pub peers_known: u32,
}

/// Offer a search's finding to its listener when it differs from the last
/// one the listener recorded. It counts as told only once recorded: a listener
/// that was busy (the Core's state locked) is offered it again next time.
fn offer_search(told: &mut MetadataSearch, now: MetadataSearch, on_search: &mut impl FnMut(MetadataSearch) -> bool) {
    if now != *told && on_search(now) {
        *told = now;
    }
}

/// Searches whose peers are kept at most, peers kept per search, and for how
/// long they wait for their download.
const FOUND_SEARCHES: usize = 16;
const FOUND_PEERS: usize = 200;
const FOUND_FOR: Duration = Duration::from_secs(600);

/// The peers a magnet link's metadata search reached, kept for the download
/// that follows it. The search's own torrent is removed once it has the
/// metadata, and its peers with it: without these the download starts with no
/// one to ask but what a tracker or the DHT finds again — and a peer only the
/// link named (`x.pe`) is never asked at all (S14.5). No `Debug`: peer
/// addresses are never printed.
#[derive(Default)]
struct FoundPeers {
    /// Oldest first: (torrent key, peers, when found).
    searches: std::collections::VecDeque<(String, Vec<SocketAddr>, Instant)>,
}

impl FoundPeers {
    /// Keep `peers` for the torrent `key`, in place of any kept before.
    fn keep(&mut self, key: &str, peers: Vec<SocketAddr>, now: Instant) {
        self.searches.retain(|(k, _, _)| k != key);
        if peers.is_empty() {
            return;
        }
        if self.searches.len() >= FOUND_SEARCHES {
            self.searches.pop_front();
        }
        self.searches.push_back((key.to_string(), peers, now));
    }

    /// The peers kept for `key`, once: none when they are older than
    /// [`FOUND_FOR`].
    fn take(&mut self, key: &str, now: Instant) -> Vec<SocketAddr> {
        let Some(i) = self.searches.iter().position(|(k, _, _)| k == key) else { return Vec::new() };
        let (_, peers, at) = self.searches.remove(i).expect("present");
        if now.saturating_duration_since(at) <= FOUND_FOR { peers } else { Vec::new() }
    }
}

/// The peers a search hands on: the ones the link named, then every peer it
/// is connected to having dialled it, then the peers its peer list holds
/// (`listed`: libtorrent's own choice of the ones worth dialling, as it saves
/// them in resume data). Not web seeds, and not peers that dialled in (their
/// address is a port they connect from, not one they listen on). Each once, at
/// most [`FOUND_PEERS`].
///
/// The peer list matters: once the metadata is in, the search's torrent (in
/// upload mode) and a seed have nothing for each other, and libtorrent closes
/// that connection at once (`close_redundant_connections`), often before the
/// connected peers are read; the list keeps them.
fn search_peers(named: &[SocketAddr], reached: &[voltget_torrent_lt::LtPeer], listed: &[SocketAddr]) -> Vec<SocketAddr> {
    let dialled = reached.iter().filter(|p| p.outgoing && !p.web_seed).filter_map(|p| p.remote);
    let mut out: Vec<SocketAddr> = Vec::new();
    for a in named.iter().copied().chain(dialled).chain(listed.iter().copied()) {
        if out.len() == FOUND_PEERS {
            break;
        }
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

/// The peers a torrent's resume data lists (`peers`, `peers6`: compact
/// address-and-port strings). Anything malformed is skipped.
fn resume_peers(resume: &[u8]) -> Vec<SocketAddr> {
    let Ok(v) = crate::bencode::decode(resume, crate::bencode::Limits::default()) else { return Vec::new() };
    let mut out = Vec::new();
    if let Some(b) = v.get("peers").and_then(|x| x.bytes()) {
        for c in b.chunks_exact(6) {
            out.push(SocketAddr::from(([c[0], c[1], c[2], c[3]], u16::from_be_bytes([c[4], c[5]]))));
        }
    }
    if let Some(b) = v.get("peers6").and_then(|x| x.bytes()) {
        for c in b.chunks_exact(18) {
            let ip: [u8; 16] = c[..16].try_into().expect("16 bytes");
            out.push(SocketAddr::from((ip, u16::from_be_bytes([c[16], c[17]]))));
        }
    }
    out
}

/// The longest a search waits for its peer list (resume data) once it has
/// the metadata: it is on the way from the search to the download.
const PEER_LIST_WAIT: Duration = Duration::from_millis(500);

/// What a search hands its download, given whether the torrent turned out
/// private: nothing then (BEP 27: a private torrent finds peers only through
/// its trackers, and the search could not know it was private).
fn handed_on(found: Vec<SocketAddr>, private: bool) -> Vec<SocketAddr> {
    if private { Vec::new() } else { found }
}

/// One reading of a torrent, taken by the Core on its progress interval.
#[derive(Debug, Clone)]
pub struct TorrentSnapshot {
    pub phase: TorrentPhase,
    /// Downloaded and verified, within the selected files.
    pub downloaded_bytes: u64,
    /// What the selected files add up to. Zero while still checking.
    pub selected_bytes: u64,
    /// Sent to peers over the torrent's whole life (every run).
    pub uploaded_bytes: u64,
    pub download_bps: u64,
    pub upload_bps: u64,
    /// Peers connected right now, and peers the swarm has offered at all.
    pub peers_connected: u32,
    pub peers_known: u32,
    /// Seeds among the connected peers.
    pub seeds_connected: u32,
    /// Verified bytes per file, in the torrent's own file order.
    pub file_progress: Vec<u64>,
    /// Bytes of pieces downloaded from the network and verified while this
    /// handle has been in the engine. Never includes pieces found on disk by a
    /// check: the only number a data quota may be charged with.
    pub network_verified_bytes: u64,
    /// Bytes of pieces that arrived and failed their hash check (thrown away
    /// and fetched again): what bad data cost. Never counted as progress.
    pub failed_bytes: u64,
    /// Payload received for pieces the torrent already had (duplicate
    /// requests, the end game) and thrown away: what the swarm's overhead
    /// cost, over the torrent's whole life. Diagnostics (Phase G).
    pub redundant_bytes: u64,
    /// Every payload byte received over the torrent's whole life, useful or
    /// not: the wire's own count, to set against the file size. Diagnostics.
    pub wire_downloaded_bytes: u64,
    /// The same, by the local address it came over (Multi-WAN torrents).
    pub adapters: Vec<AdapterBytes>,
    pub error: Option<String>,
    /// Complete, every piece verified, but this could not be confirmed: a
    /// file could not be forced from the system's cache to the disk, or its
    /// resume data was not saved. Said to the user, never passed over.
    pub unconfirmed: Option<String>,
}

/// One peer a running torrent is connected to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSnapshot {
    /// `ip:port`, as the engine knows it.
    pub address: String,
    /// What the peer says it runs, if it said.
    pub client: Option<String>,
    /// `tcp`, `utp`, `socks` or `web`: how the connection was made.
    pub connection: Option<String>,
    /// Received from this peer and sent to it, this session.
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    /// Payload received from it and sent to it per second now, as
    /// libtorrent measures them.
    pub download_bps: u64,
    pub upload_bps: u64,
    /// The local address the connection uses (which adapter).
    pub local: Option<String>,
    pub seed: bool,
    /// Encrypted in any way: the whole stream (RC4) or only the handshake.
    pub encrypted: bool,
    /// The whole stream encrypted (RC4), not only the handshake.
    pub stream_encrypted: bool,
    /// How much of the torrent the peer has, in millionths.
    pub progress_ppm: u32,
    /// It connected to us (rather than we to it).
    pub incoming: bool,
    /// It has sent nothing for a while although we asked.
    pub snubbed: bool,
    /// Pieces it took part in that failed their hash check.
    pub hashfails: u32,
    /// On parole after a failed piece: it may only fill whole pieces alone.
    pub on_parole: bool,
    /// How it was found: `tracker`, `dht`, `pex`, `lsd`, `resume`.
    pub found_via: Vec<&'static str>,
}

/// One libtorrent peer as the engine reports it; `None` for one without a
/// remote address.
fn peer_snapshot(p: voltget_torrent_lt::LtPeer, proxied: bool) -> Option<PeerSnapshot> {
    let connection = if p.web_seed {
        "web"
    } else if proxied {
        "socks"
    } else if p.utp {
        "utp"
    } else {
        "tcp"
    };
    Some(PeerSnapshot {
        address: p.remote?.to_string(),
        client: Some(p.client).filter(|c| !c.trim().is_empty()),
        connection: Some(connection.to_string()),
        downloaded_bytes: p.downloaded,
        uploaded_bytes: p.uploaded,
        download_bps: p.download_bps,
        upload_bps: p.upload_bps,
        local: p.local.map(|l| l.ip().to_string()),
        seed: p.seed,
        encrypted: p.rc4 || p.plaintext_encrypted,
        stream_encrypted: p.rc4,
        progress_ppm: if p.seed { 1_000_000 } else { p.progress_ppm.min(1_000_000) },
        incoming: !p.outgoing,
        snubbed: p.snubbed,
        hashfails: p.hashfails,
        on_parole: p.on_parole,
        found_via: peer_sources(p.source),
    })
}

/// libtorrent's peer source flags, by name (BEP 5 DHT, BEP 11 PEX, BEP 14
/// local discovery; `resume`: an address it was given — saved with the torrent
/// last time, or named by its magnet link; libtorrent does not tell them apart).
fn peer_sources(flags: u32) -> Vec<&'static str> {
    [(0x1, "tracker"), (0x2, "dht"), (0x4, "pex"), (0x8, "lsd"), (0x10, "resume")]
        .into_iter()
        .filter(|(bit, _)| flags & bit != 0)
        .map(|(_, name)| name)
        .collect()
}

/// Where a tracker stands with a running torrent, as libtorrent last heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackerState {
    /// Not asked yet (a later tier, or waiting for its turn).
    NotContacted,
    /// Being asked now.
    Contacting,
    /// Answered the last time it was asked.
    Working,
    /// Did not answer, or refused, the last time it was asked.
    Failing,
}

/// One tracker a running torrent announces to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerSnapshot {
    pub url: String,
    pub tier: u8,
    pub state: TrackerState,
    /// What it last said: its failure reason when failing, else any warning.
    /// Addresses are taken out (a reply can echo the announce URL, passkey
    /// and all).
    pub message: Option<String>,
    /// Seconds until the next announce, when one is scheduled.
    pub next_announce_secs: Option<u64>,
    /// Seeds and other peers it reported, when it did.
    pub seeds: Option<u32>,
    pub peers: Option<u32>,
}

/// A piece's state, as the piece map shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceState {
    /// Downloaded and its hash checked.
    Verified,
    /// Being downloaded now.
    Downloading,
    /// Wanted, not here yet, and on at least one connected peer.
    Missing,
    /// Wanted, not here yet, and on no connected peer.
    Unavailable,
    /// Only in files the user did not choose.
    Skipped,
}

/// A run of pieces in the piece map: how many of them are in each state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PieceCell {
    pub verified: u32,
    pub downloading: u32,
    pub missing: u32,
    pub unavailable: u32,
    pub skipped: u32,
}

/// A torrent's pieces at a glance: at most as many cells as asked for, the
/// pieces split evenly between them in order, and the totals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PieceMap {
    pub pieces: u32,
    pub cells: Vec<PieceCell>,
    pub totals: PieceCell,
    /// Over the wanted pieces still missing: the fewest connected peers that
    /// have one, and the mean, in hundredths (`None`: nothing missing).
    pub availability_min: Option<u32>,
    pub availability_mean_x100: Option<u32>,
}

impl PieceMap {
    /// Build from each piece's state and availability.
    pub fn of(states: &[(PieceState, i32)], cells: usize) -> Self {
        let n = states.len();
        let k = cells.clamp(1, 1024).min(n.max(1));
        let mut map = PieceMap { pieces: u32::try_from(n).unwrap_or(u32::MAX), cells: vec![PieceCell::default(); if n == 0 { 0 } else { k }], ..Default::default() };
        let (mut least, mut sum, mut count) = (i64::MAX, 0i64, 0i64);
        for (p, (state, avail)) in states.iter().enumerate() {
            let bump = |c: &mut PieceCell| match state {
                PieceState::Verified => c.verified += 1,
                PieceState::Downloading => c.downloading += 1,
                PieceState::Missing => c.missing += 1,
                PieceState::Unavailable => c.unavailable += 1,
                PieceState::Skipped => c.skipped += 1,
            };
            bump(&mut map.cells[p * k / n]);
            bump(&mut map.totals);
            if matches!(state, PieceState::Downloading | PieceState::Missing | PieceState::Unavailable) {
                let a = i64::from((*avail).max(0));
                least = least.min(a);
                sum += a;
                count += 1;
            }
        }
        if count > 0 {
            map.availability_min = u32::try_from(least).ok();
            map.availability_mean_x100 = u32::try_from(sum * 100 / count).ok();
        }
        map
    }
}

/// What a torrent can count on to finish, from what libtorrent knows now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TorrentHealth {
    pub seeds_connected: u32,
    pub peers_connected: u32,
    /// libtorrent's distributed copies of the torrent among the connected
    /// peers, in thousandths (1000: every piece at least once).
    pub distributed_copies_milli: u32,
    /// Pieces of the chosen files it does not have yet.
    pub missing_pieces: u32,
    /// Of those, the ones no connected peer has.
    pub unavailable_pieces: u32,
    /// The most seeds and other peers any tracker reported (`None`: no
    /// tracker said). What trackers report, not what was seen.
    pub reported_seeds: Option<u32>,
    pub reported_peers: Option<u32>,
}

/// The order a torrent asks for its pieces in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PieceMode {
    /// libtorrent's own: rarest first, best for the whole swarm.
    #[default]
    Rarest,
    /// From the start of the torrent onwards, so a file can be played while it
    /// arrives. It can slow a torrent few peers share.
    Sequential,
    /// The first and last stretch of each wanted file before the rest: enough
    /// for a player to read a header and an index kept at the end (an MP4's
    /// `moov`). The rest comes rarest first.
    FirstLast,
}

/// What a router said to one way of asking it to forward the listening port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapResult {
    /// Forwarded: peers outside reach this machine on that external port.
    Mapped(u16),
    /// Refused or not answered, in the router's or libtorrent's words.
    Failed(String),
}

/// Whether the engine asks the router to forward its port, and what each way
/// of asking (UPnP, NAT-PMP / PCP) has come back with so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortMapping {
    pub requested: bool,
    pub upnp: Option<MapResult>,
    pub natpmp: Option<MapResult>,
}

impl PortMapping {
    /// Take one of libtorrent's port-mapping events into account (transport
    /// 0 is NAT-PMP / PCP, 1 is UPnP; the latest answer stands).
    pub fn apply(&mut self, ev: &LtEvent) {
        let (transport, result) = match ev {
            LtEvent::PortMapped { transport, external_port } => {
                (*transport, MapResult::Mapped(u16::try_from(*external_port).unwrap_or(0)))
            }
            LtEvent::PortMapError { transport, message } => (*transport, MapResult::Failed(message.clone())),
            _ => return,
        };
        match transport {
            0 => self.natpmp = Some(result),
            1 => self.upnp = Some(result),
            _ => {}
        }
    }
}

/// A torrent's own choices that libtorrent applies when it is added and
/// that can change while it runs. Kept by the Core with the job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TorrentOptions {
    /// Super seeding (BEP 16 "initial seeding"): while it seeds, each peer is
    /// offered one piece at a time, a different one to each where it can, and
    /// the next only once that piece has been seen passed on. Meant for the
    /// first seed of a new torrent; it is not faster for anyone. No effect
    /// while it downloads (libtorrent applies it only to a seed).
    pub super_seeding: bool,
    /// Its own peer connections at most (`None`: only the session's limit).
    pub max_connections: Option<u32>,
    /// Peers it uploads to at once at most (`None`: only the session's).
    pub max_uploads: Option<u32>,
}

/// Whether a torrent may write its files (A-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Writes {
    #[default]
    Allowed,
    /// It has everything, and shares it: a piece that turns out to be missing
    /// is not fetched. Its resume data is kept only while nothing is missing.
    Never,
    /// Not before its files were looked at ([`TorrentEngine::let_write`]).
    /// Until then nothing is kept of it: what is there may be someone else's,
    /// and must not be taken for its own at its next start.
    NotYet,
}

/// What to add, and how.
#[derive(Debug, Clone, Default)]
pub struct AddSpec {
    /// The `.torrent` bytes. A magnet's are fetched first, by [`TorrentEngine::resolve`].
    pub torrent_bytes: Bytes,
    /// The exact folder the files go in. The engine adds nothing to it, so
    /// the torrent's own folder is the Core's decision, made once.
    pub output_dir: PathBuf,
    /// File indices to download; `None` means all of them.
    pub only_files: Option<Vec<usize>>,
    pub paused: bool,
    /// This torrent's own caps, in bytes per second.
    pub download_limit_bps: Option<u64>,
    pub upload_limit_bps: Option<u64>,
    /// Trackers from the magnet link, which the `.torrent` bytes may not have.
    pub trackers: Vec<String>,
    /// `trackers` is the whole list (the user's): the torrent's own are not
    /// added to it, so a tracker the user took out is never asked.
    pub replace_trackers: bool,
    /// Torrent Multi-WAN over these adapter addresses. `None`, or a proxy:
    /// the standard session.
    pub multi_wan: Option<Vec<IpAddr>>,
    /// What it uploaded before (all runs), for a torrent the engine has no
    /// resume data for: libtorrent's total then carries on from it.
    pub uploaded_before: u64,
    /// Its own choices (super seeding), applied whatever its resume data says.
    pub options: TorrentOptions,
    /// Files the user renamed: index, and its path below the torrent's own
    /// folder (components, already checked). Given on every add.
    pub renamed: Vec<(usize, Vec<String>)>,
    /// Whether its files are written, or only read: checked, and what is
    /// there shared. An add that allows it lets a torrent already held write.
    pub writes: Writes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Standard,
    MultiWan,
}

struct Entry {
    side: Side,
    lt: LtId,
    key: InfoHash,
    hashes: InfoHashes,
    save_path: PathBuf,
    /// Every real file's place on disk, for the resume description.
    disk: Vec<PathBuf>,
    /// Each file's size (padding included, in the engine's order) and
    /// whether it is wanted: progress is counted over these, exactly.
    sizes: Vec<u64>,
    wanted: Vec<bool>,
    /// The Core wants it running (download or seed).
    run_wanted: bool,
    /// Whether its files are written ([`AddSpec::writes`]).
    writes: Writes,
    /// Completion bookkeeping: `Flushing` once a flush was asked after it
    /// finished; `Syncing` while its files are forced to the disk after the
    /// flush; `Saving(g)` once resume data newer than `g` was asked after
    /// that. `Complete` only when that resume data has arrived.
    completion: Completion,
    /// The last file sync asked for, and the last one done (a sync thread
    /// raises it; one from an earlier round can never satisfy a later one).
    sync_asked: u64,
    sync_done: SyncDone,
    /// How many times the step `completion` waits for was asked for, and when
    /// it was last ([`overdue`]).
    step_asked: u32,
    step_since: Instant,
    /// What could not be confirmed on the way to complete, though nothing of
    /// the torrent is missing; and what stops it from being complete.
    unconfirmed: Option<String>,
    not_safe: Option<String>,
    /// The order its pieces are asked for in.
    piece_mode: PieceMode,
    /// First-and-last deadlines still to be asked for: libtorrent keeps none
    /// set before the torrent downloads (no piece picker while it is paused or
    /// checking), so the pump asks once it does.
    deadlines_pending: bool,
    /// Addresses banned for sending bad data, while it has been in the
    /// engine (libtorrent keeps a ban for the session; the newest kept here).
    banned: Vec<IpAddr>,
    /// Its own caps and counts, all four given to libtorrent together on
    /// every change (one changed alone must never reset the others).
    caps: (Option<u64>, Option<u64>),
    options: TorrentOptions,
    /// Files renamed (index, path below its folder), and what libtorrent
    /// last answered to a rename asked of it (by file index).
    renamed: Vec<(usize, Vec<String>)>,
    rename_answers: HashMap<usize, Result<(), String>>,
}

/// The most bans kept per torrent (diagnostics).
const BANS_KEPT: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Completion {
    NotFinished,
    Flushing,
    Syncing,
    Saving(i64),
}

type Entries = Arc<Mutex<HashMap<TorrentHandleId, Entry>>>;

/// The Multi-WAN session and its scheduler.
struct MultiWanSide {
    lt: Arc<LtSession>,
    driver: Mutex<voltget_torrent_lt::multiwan::MultiWan>,
    eligible: Mutex<Vec<IpAddr>>,
}

pub struct TorrentEngine {
    config: TorrentEngineConfig,
    /// Taken (and closed) by [`TorrentEngine::shutdown`].
    standard: Mutex<Option<Arc<LtSession>>>,
    multiwan: Mutex<Option<Arc<MultiWanSide>>>,
    /// The Multi-WAN session's background task.
    multiwan_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    entries: Entries,
    next: AtomicU64,
    store: Arc<Store>,
    marker: SessionMarker,
    unclean: bool,
    stopped: Arc<AtomicBool>,
    /// The global caps the Core asked for, split between the sessions.
    caps: Mutex<(Option<u64>, Option<u64>)>,
    /// The one file start being fetched first, for a preview.
    wanted: Mutex<Option<(TorrentHandleId, usize)>>,
    pump: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The standard session's own-traffic settings as it began, and whether
    /// they are quieted now (the Core's route rule).
    standard_traffic: Vec<voltget_torrent_lt::Setting>,
    standard_quiet: AtomicBool,
    /// The standard session's port, and the addresses it may listen on
    /// (`None`: every adapter). See [`TorrentEngineConfig::listen_only`].
    standard_port: u16,
    standard_listen: Mutex<Option<Vec<IpAddr>>>,
    /// What the router said about forwarding the standard session's port.
    port_map: Arc<Mutex<PortMapping>>,
    /// The IP filter in force now, for every session (a Multi-WAN session
    /// started later starts with it).
    ip_filter: Mutex<FilterNow>,
    /// Held while the filter changes, so two changes at once reach the
    /// sessions in the order they were made. Never taken with another held.
    filter_change: Mutex<()>,
    /// The connection limit and upload slots asked for, over every torrent.
    counts: Mutex<(Option<u32>, Option<u32>)>,
    /// Peers magnet searches reached, for the downloads that follow them.
    found: Mutex<FoundPeers>,
}

/// What no session may reach now: what the user blocked, and all of IPv6
/// while the Core says so ([`TorrentEngine::set_ipv6_blocked`]).
struct FilterNow {
    ranges: Arc<Vec<voltget_torrent_lt::IpRange>>,
    block_ipv6: bool,
}

impl FilterNow {
    /// As one list. IPv6 comes last: a later rule wins over an earlier one.
    fn in_force(&self) -> Arc<Vec<voltget_torrent_lt::IpRange>> {
        if !self.block_ipv6 {
            return self.ranges.clone();
        }
        let mut all = self.ranges.to_vec();
        all.push(voltget_torrent_lt::IpRange {
            first: IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
            last: IpAddr::V6(std::net::Ipv6Addr::from(u128::MAX)),
            blocked: true,
        });
        Arc::new(all)
    }
}

/// The longest a file's start is fetched first.
pub const WANT_START_FOR: Duration = Duration::from_secs(600);

/// How often running torrents' resume data is refreshed.
const RESUME_EVERY: Duration = Duration::from_secs(60);

/// How often one whose resume data could not be written is asked for it again.
const RESUME_AGAIN: Duration = Duration::from_secs(10);

/// The longest a resume save is waited for when a torrent stops.
const RESUME_WAIT: Duration = Duration::from_secs(5);

/// Parse `socks5://[user[:pass]@]host:port` (user and password percent-encoded).
fn socks5_of(url: &str) -> TorrentResult<Socks5> {
    let bad = || TorrentError::EngineStart("the SOCKS5 proxy address could not be read".into());
    let u = url::Url::parse(url).map_err(|_| bad())?;
    if !matches!(u.scheme(), "socks5" | "socks5h") {
        return Err(bad());
    }
    let host = u.host_str().ok_or_else(bad)?.trim_start_matches('[').trim_end_matches(']').to_string();
    let port = u.port().ok_or_else(bad)?;
    let username = (!u.username().is_empty()).then(|| percent_decode(u.username()));
    let password = u.password().map(percent_decode);
    Ok(Socks5 { host, port, username, password })
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if let Some(v) = b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn engine_err(e: voltget_torrent_lt::LtError) -> TorrentError {
    match e {
        // The torrent, not the engine: it would be written under names
        // VoltGet never checked (F27).
        voltget_torrent_lt::LtError::NamesDiffer(why) => TorrentError::InvalidTorrentFile(why),
        e => TorrentError::Engine(e.to_string()),
    }
}

/// The standard session's settings that carry traffic of its own, restored
/// as they began when it is let go again ([`TorrentEngine::set_standard_traffic`]).
const QUIET_NAMES: &[&str] = &["enable_dht", "enable_lsd", "enable_upnp", "enable_natpmp", "listen_interfaces"];

/// The standard session's listen addresses: every adapter, or only those
/// given (O-TOR-D1), all on one port; none allowed is loopback only.
fn listen_addrs(only: Option<&[IpAddr]>, port: u16) -> Vec<SocketAddr> {
    match only {
        None => vec![SocketAddr::from(([0, 0, 0, 0], port)), SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port))],
        Some([]) => vec![SocketAddr::from(([127, 0, 0, 1], 0))],
        Some(ips) => ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect(),
    }
}

/// What the standard session is.
fn standard_config(config: &TorrentEngineConfig) -> TorrentResult<LtConfig> {
    let socks5 = config.socks5_proxy.as_deref().map(socks5_of).transpose()?;
    let proxied = socks5.is_some();
    // One port for IPv4 and IPv6 alike: two sockets each asked for "any"
    // port would get two different ones, and peers know only one.
    let port = match config.listen_port {
        Some(p) => p,
        None if !proxied => free_dual_stack_port(),
        None => 0,
    };
    Ok(LtConfig {
        // Dual-stack: peers in over IPv4 and IPv6 alike.
        listen: if proxied {
            Vec::new()
        } else {
            listen_addrs(config.listen_only.as_deref(), port)
        },
        outgoing: Vec::new(),
        dht: config.dht && !proxied,
        local_discovery: config.local_discovery && !proxied,
        port_mapping: config.port_forwarding && !proxied,
        // libtorrent's 60 s would leave a torrent with few peers idle for a
        // minute after the user resumes it (every peer was just disconnected).
        // A peer that keeps failing still waits longer each time (10, 20, 30 s,
        // then it is dropped).
        min_reconnect_secs: if config.local_test_swarm { 1 } else { 10 },
        socks5,
        multiple_connections_per_ip: config.local_test_swarm,
        utp: !proxied,
        incoming: !proxied,
        account_blocks: false,
        disk_io: config.disk_io,
        encryption: config.encryption,
        connections_limit: config.connections_limit,
        upload_slots: config.upload_slots,
        ..Default::default()
    })
}

impl TorrentEngine {
    /// Start the engine. One per Core.
    pub async fn start(config: TorrentEngineConfig) -> TorrentResult<Self> {
        let dir = config.state_dir.join("lt");
        let lt_config = standard_config(&config)?;
        let store = Arc::new(Store::new(dir.clone()));
        let (marker, unclean) = SessionMarker::take(&dir);
        let state = std::fs::read(dir.join("session.dat")).ok();
        let settings = lt_config.settings();
        let standard_traffic = settings.iter().filter(|s| QUIET_NAMES.contains(&s.name())).cloned().collect();
        let standard_port = lt_config.listen.first().map_or(0, SocketAddr::port);
        let standard_listen = Mutex::new(config.listen_only.clone());
        let filter_now = FilterNow { ranges: config.ip_filter.clone(), block_ipv6: config.block_ipv6 && config.socks5_proxy.is_none() };
        let filter = filter_now.in_force();
        let standard = tokio::task::spawn_blocking(move || LtSession::start_with_filter(&settings, state.as_deref(), &filter))
            .await
            .map_err(|e| TorrentError::EngineStart(e.to_string()))?
            .map_err(|e| TorrentError::EngineStart(e.to_string()))?;
        if unclean {
            tracing::info!("the torrent engine did not stop cleanly last time; torrents that were running are checked again");
        }
        let ip_filter = Mutex::new(filter_now);
        let counts = Mutex::new((config.connections_limit, config.upload_slots));
        let engine = Self {
            config,
            ip_filter,
            filter_change: Mutex::new(()),
            counts,
            standard: Mutex::new(Some(Arc::new(standard))),
            multiwan: Mutex::new(None),
            multiwan_task: Mutex::new(None),
            entries: Arc::new(Mutex::new(HashMap::new())),
            next: AtomicU64::new(1),
            store,
            marker,
            unclean,
            stopped: Arc::new(AtomicBool::new(false)),
            caps: Mutex::new((None, None)),
            wanted: Mutex::new(None),
            pump: Mutex::new(None),
            standard_traffic,
            standard_quiet: AtomicBool::new(false),
            standard_port,
            standard_listen,
            port_map: Arc::new(Mutex::new(PortMapping::default())),
            found: Mutex::new(FoundPeers::default()),
        };
        engine.port_map.lock().unwrap().requested = engine.port_forwarding();
        engine.ensure_pump();
        Ok(engine)
    }

    /// Background work for the standard session: events and fresh resume data.
    fn ensure_pump(&self) {
        let mut pump = self.pump.lock().unwrap();
        if pump.is_none() {
            if let Some(standard) = self.std_lt() {
                *pump = Some(tokio::spawn(pump_loop(
                    standard,
                    self.entries.clone(),
                    self.store.clone(),
                    self.stopped.clone(),
                    self.port_map.clone(),
                    self.config.session_state_every,
                )));
            }
        }
    }

    /// Quiet the standard session's own traffic, or let it go again. Quiet:
    /// no DHT, no local discovery, no port mapping, and no listener but one
    /// on loopback. The Core does this while Windows routes the Internet over
    /// an adapter the user ruled out for torrents (TD-04); its torrents are
    /// held by the Core already. Back on, everything is as the session began,
    /// the listening port included. The Multi-WAN session is pinned to its own
    /// adapters and is not affected.
    pub fn set_standard_traffic(&self, on: bool) {
        if self.standard_quiet.swap(!on, Ordering::AcqRel) == !on {
            return;
        }
        let Some(lt) = self.std_lt() else { return };
        let r = if on {
            // As it began, but listening only where the user's adapter
            // rules allow now (O-TOR-D1).
            let mut back: Vec<voltget_torrent_lt::Setting> = self.standard_traffic.iter().filter(|s| s.name() != "listen_interfaces").cloned().collect();
            if !self.proxied() {
                back.push(voltget_torrent_lt::Setting::Str("listen_interfaces", self.standard_listen_list()));
            } else if let Some(l) = self.standard_traffic.iter().find(|s| s.name() == "listen_interfaces") {
                back.push(l.clone());
            }
            lt.apply(&back)
        } else {
            use voltget_torrent_lt::Setting::{Bool, Str};
            lt.apply(&[
                Bool("enable_dht", false),
                Bool("enable_lsd", false),
                Bool("enable_upnp", false),
                Bool("enable_natpmp", false),
                Str("listen_interfaces", "127.0.0.1:0".into()),
            ])
        };
        match r {
            Ok(()) => tracing::info!(on, "the torrent engine's own traffic"),
            Err(e) => tracing::warn!(on, error = %e, "the torrent engine's own traffic could not be changed"),
        }
    }

    /// The `listen_interfaces` value for the standard session as the user's
    /// adapter rules stand (quiet aside).
    fn standard_listen_list(&self) -> String {
        let only = self.standard_listen.lock().unwrap().clone();
        voltget_torrent_lt::listen_list(&listen_addrs(only.as_deref(), self.standard_port))
    }

    /// Listen only on these addresses (`None`: on every adapter). The Core
    /// gives the addresses of the adapters its rules do not rule out,
    /// whenever they change, so no ruled-out adapter has a listen socket of
    /// its own (O-TOR-D1). Applied at once unless the session is quiet
    /// (quiet listens on loopback only and wins); a SOCKS5 session listens
    /// on loopback only anyway and is left alone.
    pub fn set_standard_listen(&self, only: Option<Vec<IpAddr>>) {
        {
            let mut cur = self.standard_listen.lock().unwrap();
            if *cur == only {
                return;
            }
            *cur = only;
        }
        if self.proxied() || self.standard_quiet.load(Ordering::Acquire) {
            return;
        }
        let Some(lt) = self.std_lt() else { return };
        let list = self.standard_listen_list();
        match lt.apply(&[voltget_torrent_lt::Setting::Str("listen_interfaces", list.clone())]) {
            Ok(()) => tracing::info!(addresses = list.split(',').count(), "the torrent engine listens only on the adapters the rules allow"),
            Err(e) => tracing::warn!(error = %e, "the torrent engine's listen addresses could not be changed"),
        }
    }

    /// Whether the standard session's own traffic is quiet now.
    pub fn standard_traffic_quiet(&self) -> bool {
        self.standard_quiet.load(Ordering::Acquire)
    }

    /// Whether this build can run a torrent over several adapters (always:
    /// libtorrent is the engine).
    pub const fn multi_wan_available() -> bool {
        true
    }

    /// Whether `id` is a Multi-WAN torrent.
    pub fn is_multi_wan(&self, id: TorrentHandleId) -> bool {
        self.entries.lock().unwrap().get(&id).is_some_and(|e| e.side == Side::MultiWan)
    }

    /// The adapters Multi-WAN torrents may use now. Taking one away stops its
    /// traffic at once; an empty list pauses every Multi-WAN torrent until an
    /// adapter returns. Nothing happens before the first Multi-WAN torrent.
    pub fn set_multi_wan_adapters(&self, adapters: Vec<IpAddr>) {
        if let Some(side) = self.multiwan_side() {
            let changed = {
                let mut e = side.eligible.lock().unwrap();
                let changed = *e != adapters;
                *e = adapters;
                changed
            };
            // A loss must not wait for the next tick.
            if changed {
                tick_side(&side, &self.entries);
            }
        }
    }

    /// The adapters Multi-WAN torrents may use now: what their session
    /// listens on. `None` before the first Multi-WAN torrent.
    pub fn multi_wan_adapters(&self) -> Option<Vec<IpAddr>> {
        self.multiwan_side().map(|s| s.eligible.lock().unwrap().clone())
    }

    /// Whether the Multi-WAN session is moved off every adapter now, because
    /// none is eligible. `None` before the first Multi-WAN torrent.
    pub fn multi_wan_parked(&self) -> Option<bool> {
        self.multiwan_side().map(|s| s.driver.lock().unwrap().parked())
    }

    /// How new Multi-WAN connections are shared out now: slots per adapter.
    pub fn multi_wan_plan(&self) -> Option<Vec<(IpAddr, u32)>> {
        self.multiwan_side().and_then(|s| s.driver.lock().unwrap().plan().map(|p| p.slots.clone()))
    }

    fn std_lt(&self) -> Option<Arc<LtSession>> {
        self.standard.lock().unwrap().clone()
    }

    fn multiwan_side(&self) -> Option<Arc<MultiWanSide>> {
        self.multiwan.lock().unwrap().clone()
    }

    /// The Multi-WAN session, started on `adapters` if it is not running yet.
    /// `None` when Multi-WAN cannot be used: no adapters, or a proxy.
    ///
    /// Running already, with other Multi-WAN torrents on it: the torrents
    /// share the session, so it keeps only the adapters both they and this
    /// one may use, applied at once — never this one's list in place of
    /// theirs, which let them run over an adapter their own policy excludes
    /// until the Core's next adapter check (TOR-D4). Nothing in common
    /// leaves the session on no adapter: every Multi-WAN torrent pauses.
    fn multiwan_for(&self, adapters: &[IpAddr]) -> TorrentResult<Option<Arc<MultiWanSide>>> {
        if adapters.is_empty() || self.config.socks5_proxy.is_some() {
            return Ok(None);
        }
        let mut slot = self.multiwan.lock().unwrap();
        if let Some(side) = slot.clone() {
            drop(slot);
            let others = self.entries.lock().unwrap().values().any(|e| e.side == Side::MultiWan && e.run_wanted);
            let changed = {
                let mut eligible = side.eligible.lock().unwrap();
                let next: Vec<IpAddr> = if others {
                    eligible.iter().copied().filter(|a| adapters.contains(a)).collect()
                } else {
                    adapters.to_vec()
                };
                let changed = *eligible != next;
                *eligible = next;
                changed
            };
            if changed {
                tick_side(&side, &self.entries);
            }
            return Ok(Some(side));
        }
        let filter = self.ip_filter.lock().unwrap().in_force();
        let lt = LtSession::start_filtered(&LtConfig {
            listen: adapters.iter().map(|a| SocketAddr::new(*a, 0)).collect(),
            outgoing: adapters.to_vec(),
            // The DHT, local discovery and port mapping are not yet measured
            // per adapter (G3); trackers and peers the torrent names are.
            dht: false,
            local_discovery: false,
            port_mapping: false,
            multiple_connections_per_ip: self.config.local_test_swarm,
            utp: false,
            account_blocks: true,
            disk_io: self.config.disk_io,
            encryption: self.config.encryption,
            ..Default::default()
        }, &filter)
        .map_err(|e| TorrentError::EngineStart(e.to_string()))?;
        let side = Arc::new(MultiWanSide {
            lt: Arc::new(lt),
            driver: Mutex::new(voltget_torrent_lt::multiwan::MultiWan::new(Default::default())),
            eligible: Mutex::new(adapters.to_vec()),
        });
        *slot = Some(side.clone());
        drop(slot);
        let (entries, stopped, store, ticking) = (self.entries.clone(), self.stopped.clone(), self.store.clone(), side.clone());
        *self.multiwan_task.lock().unwrap() = Some(tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_millis(250));
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let (mut last_tick, mut last_resume, mut last_again) = (Instant::now(), Instant::now(), Instant::now());
            loop {
                every.tick().await;
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                drain_events(&ticking.lt, Side::MultiWan, &entries, &store, None);
                ask_pending_deadlines(&ticking.lt, Side::MultiWan, &entries);
                if last_tick.elapsed() >= Duration::from_secs(2) {
                    last_tick = Instant::now();
                    tick_side(&ticking, &entries);
                }
                if last_resume.elapsed() >= RESUME_EVERY {
                    last_resume = Instant::now();
                    refresh_resume(&ticking.lt, Side::MultiWan, &entries);
                }
                if last_again.elapsed() >= RESUME_AGAIN {
                    last_again = Instant::now();
                    resume_again(&ticking.lt, Side::MultiWan, &entries, &store);
                }
            }
        }));
        Ok(Some(side))
    }

    fn lt_of(&self, side: Side) -> Option<Arc<LtSession>> {
        match side {
            Side::Standard => self.std_lt(),
            Side::MultiWan => self.multiwan_side().map(|s| s.lt.clone()),
        }
    }

    fn get(&self, id: TorrentHandleId) -> TorrentResult<(Arc<LtSession>, LtId, Side)> {
        let (side, lt) = {
            let e = self.entries.lock().unwrap();
            let e = e.get(&id).ok_or(TorrentError::Engine("that torrent is not running".into()))?;
            (e.side, e.lt)
        };
        let s = self.lt_of(side).ok_or(TorrentError::Engine("that torrent is not running".into()))?;
        Ok((s, lt, side))
    }

    /// [`Self::resolve`], over the Multi-WAN adapters when given (and usable).
    pub async fn resolve_with(&self, magnet: &MagnetLink, multi_wan: Option<&[IpAddr]>, cancelled: impl Fn() -> bool) -> TorrentResult<ResolvedTorrent> {
        self.resolve_watching(magnet, multi_wan, cancelled, |_| true).await
    }

    /// The same, telling `on_search` each time the peers it is connected to
    /// or knows of change (so a row can say the search is getting somewhere).
    pub async fn resolve_watching(
        &self,
        magnet: &MagnetLink,
        multi_wan: Option<&[IpAddr]>,
        cancelled: impl Fn() -> bool,
        on_search: impl FnMut(MetadataSearch) -> bool,
    ) -> TorrentResult<ResolvedTorrent> {
        let side = self.multiwan_for(multi_wan.unwrap_or_default())?;
        if side.is_some() {
            let trackers = if self.config.disable_trackers { 0 } else { self.trackers(&magnet.trackers).len() };
            self.discovery_on_multiwan(trackers + magnet.peers.len())?;
        }
        let lt = match side {
            Some(s) => s.lt.clone(),
            None => self.std_lt().ok_or(TorrentError::Engine("the torrent engine has stopped".into()))?,
        };
        self.resolve_on(lt, magnet, cancelled, on_search).await
    }

    /// Whether this engine asks the router to forward its port.
    pub fn port_forwarding(&self) -> bool {
        self.config.port_forwarding && self.config.socks5_proxy.is_none()
    }

    /// What the router has said about forwarding the listening port so far.
    pub fn port_mapping(&self) -> PortMapping {
        self.port_map.lock().unwrap().clone()
    }

    /// The port peers reach this machine on, once it is known.
    pub fn listen_addr(&self) -> Option<SocketAddr> {
        if self.proxied() {
            return None;
        }
        self.std_lt()?.listen_port().map(|p| SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, p)))
    }

    /// Fetch a magnet link's metadata from the swarm.
    ///
    /// Nothing is downloaded and nothing is kept: the torrent is added only
    /// to ask for its details (upload mode, a scratch folder) and removed
    /// again. `cancelled` is polled while waiting, so the user closing the
    /// window or cancelling the job stops this within the moment.
    pub async fn resolve(&self, magnet: &MagnetLink, cancelled: impl Fn() -> bool) -> TorrentResult<ResolvedTorrent> {
        let lt = self.std_lt().ok_or(TorrentError::Engine("the torrent engine has stopped".into()))?;
        self.resolve_on(lt, magnet, cancelled, |_| true).await
    }

    async fn resolve_on(
        &self,
        lt: Arc<LtSession>,
        magnet: &MagnetLink,
        cancelled: impl Fn() -> bool,
        mut on_search: impl FnMut(MetadataSearch) -> bool,
    ) -> TorrentResult<ResolvedTorrent> {
        let trackers = if self.config.disable_trackers { Vec::new() } else { self.trackers(&magnet.trackers) };
        // A web seed cannot give a torrent's metadata: only trackers and peers count here.
        self.discovery_through_proxy(trackers.len() + magnet.peers.len(), 0)?;
        // The link handed over carries only what a proxy can carry (O3-11):
        // no UDP tracker goes around it with the hash.
        let carried = MagnetLink { trackers: trackers.clone(), ..magnet.clone() };
        let uri = carried.to_uri();
        let scratch = self.config.state_dir.join("lt").join("resolving");
        let _ = std::fs::create_dir_all(&scratch);
        let mut peers = self.config.initial_peers.clone();
        peers.extend(magnet.peers.iter().copied());
        let id = {
            let lt = lt.clone();
            tokio::task::spawn_blocking(move || {
                lt.add(LtAdd {
                    magnet: Some(&uri),
                    save_path: Some(&scratch),
                    upload_mode: true,
                    peers,
                    only_given_trackers: true,
                    trackers,
                    ..Default::default()
                })
            })
            .await
            .map_err(|e| TorrentError::Engine(e.to_string()))?
            .map_err(engine_err)?
        };
        let deadline = Instant::now() + self.config.metadata_timeout;
        let mut told = MetadataSearch::default();
        let out = loop {
            if cancelled() {
                break Err(TorrentError::Cancelled);
            }
            if Instant::now() >= deadline {
                break Err(TorrentError::MetadataTimeout);
            }
            if let Some(bytes) = lt.torrent_file(id) {
                // Read by VoltGet's own reader before anything is created: a
                // hostile peer's metadata is refused here.
                break TorrentInfo::from_bytes(&bytes).map(|info| ResolvedTorrent { info, torrent_bytes: bytes.into() });
            }
            if let Some(st) = lt.status(id) {
                let now = MetadataSearch { peers_connected: st.peers, peers_known: st.list_peers.max(st.peers) };
                offer_search(&mut told, now, &mut on_search);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        // Its peers go to the download that follows, before this torrent
        // (and its connections) is removed.
        if let Ok(r) = &out {
            let reached = lt.peers(id);
            let mut listed = Vec::new();
            if lt.request_resume(id, false).is_ok() {
                let until = Instant::now() + PEER_LIST_WAIT;
                while Instant::now() < until && !cancelled() {
                    if let Some(resume) = lt.resume_data(id) {
                        listed = resume_peers(&resume);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            let peers = search_peers(&magnet.peers, &reached, &listed);
            self.found.lock().unwrap().keep(&r.info.info_hash.to_hex(), peers, Instant::now());
        }
        let _ = lt.remove(id, false);
        out
    }

    /// Add a torrent and begin, unless `paused`.
    ///
    /// A torrent the engine already holds carries on with what it verified;
    /// its file choice and caps become the ones given now (all of them apply
    /// live). A torrent asked for on the other session (Multi-WAN turned on
    /// or off) moves there with its fresh resume data.
    pub async fn add(&self, spec: AddSpec) -> TorrentResult<TorrentHandleId> {
        // Read by VoltGet first: hostile metadata never reaches native code.
        let info = TorrentInfo::from_bytes(&spec.torrent_bytes)?;
        let want_side = match self.multiwan_for(spec.multi_wan.as_deref().unwrap_or_default())? {
            Some(_) => Side::MultiWan,
            None => Side::Standard,
        };
        let priorities = priorities(&info, spec.only_files.as_deref());
        if let Some(id) = self.find_hashes(&info.hashes()) {
            // One that a failed write left in error (or in upload mode, when
            // VoltGet did not ask for it): libtorrent's piece state is not to
            // be trusted after it, so it is dropped — files kept — and added
            // afresh below, its files checked as after a restart (TD-07).
            let asked = self.only_reads(id);
            let broken = self.get(id).ok().and_then(|(lt, lid, _)| lt.status(lid)).is_some_and(|s| s.error.is_some() || (s.flags.upload_mode && !asked));
            if broken {
                tracing::info!(torrent = %info.info_hash.to_hex(), "a torrent stopped by an error starts again from its files");
                self.detach(id);
                self.store.forget(&info.info_hash.to_hex());
            }
        }
        if let Some(id) = self.find_hashes(&info.hashes()) {
            let side = self.entries.lock().unwrap().get(&id).map(|e| e.side);
            if side == Some(want_side) {
                let (lt, lid, _) = self.get(id)?;
                self.set_writes(id, spec.writes).await?;
                lt.set_file_priorities(lid, &priorities).map_err(engine_err)?;
                if let Some(e) = self.entries.lock().unwrap().get_mut(&id) {
                    e.wanted = priorities.iter().map(|p| *p > 0).collect();
                }
                if let Some(e) = self.entries.lock().unwrap().get_mut(&id) {
                    e.caps = (spec.download_limit_bps, spec.upload_limit_bps);
                }
                self.set_options(id, spec.options)?;
                if !spec.paused {
                    // Run again (more of it wanted after it finished, or
                    // resumed): `set_running` offers the peers it was given
                    // again (libtorrent drops its connections to other seeds
                    // at completion), and its trackers are asked now.
                    self.set_running(id, true)?;
                    let _ = lt.reannounce(lid, None, true);
                }
                return Ok(id);
            }
            // Moving between sessions: keep what it verified.
            self.hold(id).await?;
            self.detach(id);
        }
        let key = info.info_hash.to_hex();
        // The peers its magnet search reached, if one just ran (none for a
        // private torrent: `handed_on`).
        let found = handed_on(self.found.lock().unwrap().take(&key, Instant::now()), info.private);
        let disk = disk_paths_renamed(&spec.output_dir, &info, &spec.renamed);
        let resume = if self.config.fast_resume {
            match self.store.load(&key, &spec.output_dir, &disk, self.unclean) {
                Ok(r) => Some(r),
                Err(why) => {
                    if self.store.has(&key) {
                        tracing::info!(torrent = %key, ?why, "resume data not believed; the files are checked");
                    }
                    None
                }
            }
        } else {
            None
        };
        // Under a proxy, only web seeds it can carry (HTTP, HTTPS); libtorrent
        // sends them through it like a tracker.
        let web_seeds = self.trackers(&info.web_seeds);
        let trackers = self.torrent_trackers(&info, &spec.trackers, spec.replace_trackers, web_seeds.len())?;
        // A Multi-WAN torrent added afresh needs a source of its own; one with
        // resume data knows the peers it had.
        if want_side == Side::MultiWan && resume.is_none() {
            self.discovery_on_multiwan(trackers.len() + web_seeds.len() + found.len())?;
        }
        let lt = self.lt_of(want_side).ok_or(TorrentError::Engine("the Multi-WAN session is not running".into()))?;
        let mut peers = self.config.initial_peers.clone();
        peers.extend(found.into_iter().filter(|a| !self.config.initial_peers.contains(a)));
        let (bytes, out_dir) = (spec.torrent_bytes.clone(), spec.output_dir.clone());
        let (private, mw) = (info.private, want_side == Side::MultiWan);
        let (down, up, paused, uploaded_before) = (spec.download_limit_bps, spec.upload_limit_bps, spec.paused, spec.uploaded_before);
        let only_read = spec.writes != Writes::Allowed;
        let options = spec.options;
        let renamed: Vec<(usize, String)> = spec.renamed.iter().map(|(i, p)| (*i, p.join("/"))).collect();
        // Every file where VoltGet read, showed and will scan and mark it: the
        // engine refuses the torrent, before its session has it, if it would
        // write any of them elsewhere (audit run 3, F27).
        let expect_names = expected_names(&info, &spec.renamed);
        let prios = priorities.clone();
        let lid = {
            let lt = lt.clone();
            tokio::task::spawn_blocking(move || {
                let add = |resume: Option<&[u8]>| {
                    lt.add(LtAdd {
                        torrent: resume.is_none().then_some(&bytes[..]),
                        resume,
                        save_path: Some(&out_dir),
                        file_priorities: prios.clone(),
                        paused,
                        // As given here, never what the resume data held.
                        upload_mode: only_read,
                        private,
                        peers: peers.clone(),
                        only_given_trackers: true,
                        trackers: trackers.clone(),
                        url_seeds: web_seeds.clone(),
                        download_bps: down,
                        upload_bps: up,
                        // The Core names the exact folder; the engine adds nothing.
                        flatten_root: true,
                        account_blocks: mw,
                        uploaded_before,
                        // The Core's choice, never what the resume data held.
                        super_seeding: options.super_seeding,
                        max_connections: options.max_connections,
                        max_uploads: options.max_uploads,
                        renamed: renamed.clone(),
                        expect_names: expect_names.clone(),
                        ..Default::default()
                    })
                };
                // Resume data that no longer loads is dropped: the files are checked instead.
                match resume.as_deref().map(|r| add(Some(r))) {
                    Some(Ok(id)) => Ok(id),
                    _ => add(None),
                }
            })
            .await
            .map_err(|e| TorrentError::Engine(e.to_string()))?
            .map_err(engine_err)?
        };
        // The engine must read the torrent exactly as VoltGet did: same files,
        // same sizes, same padding. Anything else is refused.
        let theirs = lt.files(lid);
        let same = theirs.len() == info.files.len() && theirs.iter().zip(&info.files).all(|(a, b)| a.size == b.length && a.pad == b.pad);
        if !same {
            let _ = lt.remove(lid, false);
            let first = theirs.iter().zip(&info.files).position(|(a, b)| a.size != b.length || a.pad != b.pad).unwrap_or(theirs.len().min(info.files.len()));
            let pads = |n: usize, p: usize| format!("{n} entries, {p} padding");
            return Err(TorrentError::InvalidTorrentFile(format!(
                "the engine reads this torrent differently from VoltGet (VoltGet: {}; engine: {}; first difference at entry {first})",
                pads(info.files.len(), info.files.iter().filter(|f| f.pad).count()),
                pads(theirs.len(), theirs.iter().filter(|f| f.pad).count()),
            )));
        }
        // Every file is written under the engine's own reading of its name:
        // it must be the name VoltGet checked and will scan and mark (SEC-08
        // for a single file, audit run 3 F27 for several), unless the user
        // renamed it. The shim already refused, before its session had the
        // torrent, any it would write elsewhere (`expect_names`); this is the
        // same question asked of the torrent as the session holds it.
        if let Some(i) = engine_name_mismatch(&info, &theirs, &spec.renamed) {
            let _ = lt.remove(lid, false);
            return Err(TorrentError::InvalidTorrentFile(format!("the engine would save file {i} of this torrent under another name than VoltGet checked")));
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed) as TorrentHandleId;
        self.entries.lock().unwrap().insert(
            id,
            Entry {
                side: want_side,
                lt: lid,
                key: info.info_hash,
                hashes: info.hashes(),
                save_path: spec.output_dir.clone(),
                disk,
                sizes: info.files.iter().map(|f| f.length).collect(),
                wanted: priorities.iter().map(|p| *p > 0).collect(),
                run_wanted: !spec.paused,
                writes: spec.writes,
                completion: Completion::NotFinished,
                sync_asked: 0,
                sync_done: SyncDone::default(),
                step_asked: 0,
                step_since: Instant::now(),
                unconfirmed: None,
                not_safe: None,
                piece_mode: PieceMode::Rarest,
                deadlines_pending: false,
                banned: Vec::new(),
                caps: (spec.download_limit_bps, spec.upload_limit_bps),
                options: spec.options,
                renamed: spec.renamed.clone(),
                rename_answers: HashMap::new(),
            },
        );
        self.rebalance_caps();
        if want_side == Side::MultiWan {
            if let Some(side) = self.multiwan_side() {
                tick_side(&side, &self.entries);
            }
        }
        Ok(id)
    }

    /// Which trackers a torrent may use: its own and the magnet's, only those
    /// a proxy can carry when there is one, none when trackers are off.
    /// `web_seeds` (already filtered) count as a source of their own.
    fn torrent_trackers(&self, info: &TorrentInfo, extra: &[String], replace: bool, web_seeds: usize) -> TorrentResult<Vec<String>> {
        if self.config.disable_trackers {
            self.discovery_through_proxy(0, web_seeds)?;
            return Ok(Vec::new());
        }
        let mut all = if replace { Vec::new() } else { info.trackers.clone() };
        for t in extra {
            if !all.contains(t) {
                all.push(t.clone());
            }
        }
        let kept = self.trackers(&all);
        self.discovery_through_proxy(kept.len(), web_seeds)?;
        Ok(kept)
    }

    fn set_running(&self, id: TorrentHandleId, run: bool) -> TorrentResult<()> {
        let (lt, lid, side) = self.get(id)?;
        if let Some(e) = self.entries.lock().unwrap().get_mut(&id) {
            e.run_wanted = run;
        }
        if run {
            // A failed write leaves a torrent in error and in upload mode (it
            // asks for nothing more; libtorrent itself would try again only
            // after ten minutes), and may leave pieces counted that never
            // reached the file. Resumed, it is at least never wrong: error
            // cleared, upload mode off, files verified anew. Starting it again
            // with `add` (what the Core does) is the full recovery (TD-07).
            // One whose files are only read keeps the upload mode VoltGet
            // asked for.
            let asked = self.only_reads(id);
            if lt.status(lid).is_some_and(|s| s.error.is_some() || (s.flags.upload_mode && !asked)) {
                let _ = lt.clear_error(lid);
                if !asked {
                    let _ = upload_mode(&lt, lid, false);
                }
                let _ = lt.recheck(lid);
            }
            lt.resume(lid).map_err(engine_err)?;
            for p in &self.config.initial_peers {
                let _ = lt.connect_peer(lid, *p);
            }
            // libtorrent keeps no piece deadline asked for while paused: the
            // piece mode is asked for again on every start.
            self.apply_piece_mode(id);
        } else {
            lt.pause(lid).map_err(engine_err)?;
            if side == Side::MultiWan {
                if let Some(s) = self.multiwan_side() {
                    s.driver.lock().unwrap().release(lid);
                }
            }
        }
        self.rebalance_caps();
        Ok(())
    }

    /// Whether VoltGet asked for this torrent's files to be only read.
    fn only_reads(&self, id: TorrentHandleId) -> bool {
        self.entries.lock().unwrap().get(&id).is_some_and(|e| e.writes != Writes::Allowed)
    }

    /// Its files are only read from now on, or written again. Waits until
    /// libtorrent's status says so too: read before that, upload mode would
    /// be taken for what a failed write leaves.
    async fn set_writes(&self, id: TorrentHandleId, writes: Writes) -> TorrentResult<()> {
        let (lt, lid, _) = self.get(id)?;
        let (was, on) = (self.only_reads(id), writes != Writes::Allowed);
        let say = || {
            if let Some(e) = self.entries.lock().unwrap().get_mut(&id) {
                e.writes = writes;
            }
        };
        if on {
            say();
        }
        if was != on {
            upload_mode(&lt, lid, on).map_err(engine_err)?;
            let until = Instant::now() + Duration::from_secs(5);
            while lt.status(lid).is_some_and(|s| s.flags.upload_mode != on) && Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        say();
        Ok(())
    }

    /// A torrent added with [`Writes::NotYet`] may write its files now: it
    /// goes on with what the check found, and fetches the rest.
    pub async fn let_write(&self, id: TorrentHandleId) -> TorrentResult<()> {
        self.set_writes(id, Writes::Allowed).await
    }

    /// Of each file of a torrent (in its order, padding included), how many
    /// of the pieces it has bytes in are verified, and how many those are.
    /// Asked of libtorrent itself, never of a reading that may be late.
    /// `None` when the engine does not hold it.
    pub async fn verified_by_file(&self, id: TorrentHandleId) -> Option<Vec<(usize, usize)>> {
        let (lt, lid, _) = self.get(id).ok()?;
        let files = self.entries.lock().unwrap().get(&id)?.sizes.len();
        tokio::task::spawn_blocking(move || {
            let (state, _) = lt.pieces(lid)?;
            (0..files)
                .map(|f| {
                    let (off, size, plen, _) = lt.file_span(lid, f).ok()?;
                    if size == 0 {
                        return Some((0, 0));
                    }
                    let (first, last) = (off / plen, (off + size - 1) / plen);
                    let good = (first..=last).filter(|p| usize::try_from(*p).ok().and_then(|p| state.get(p)).is_some_and(|s| s & 1 != 0)).count();
                    Some((good, (last - first + 1) as usize))
                })
                .collect()
        })
        .await
        .ok()?
    }

    /// Which of a torrent's files (by index) are as they were when its resume
    /// data was last saved: there, of the same length, written at the same
    /// time ([`Store::as_left`]). Reads the disk.
    pub fn as_left(&self, info: &TorrentInfo, renamed: &[(usize, Vec<String>)], output_dir: &Path) -> Vec<usize> {
        let real = (0..info.files.len()).filter(|i| !info.files[*i].pad);
        let left = self.store.as_left(&info.info_hash.to_hex(), output_dir, &disk_paths_renamed(output_dir, info, renamed));
        real.zip(left).filter_map(|(i, same)| same.then_some(i)).collect()
    }

    /// Stop a torrent but keep it, with what it has verified, for next time:
    /// paused, flushed, and its fresh resume data saved.
    pub async fn hold(&self, id: TorrentHandleId) -> TorrentResult<()> {
        if self.stopped.load(Ordering::Acquire) || self.get(id).is_err() {
            return Ok(());
        }
        self.set_running(id, false)?;
        self.save_resume(id, false).await;
        Ok(())
    }

    /// Ask for fresh resume data and write it (waits up to [`RESUME_WAIT`]
    /// for the writes already queued, then as long again for the data).
    async fn save_resume(&self, id: TorrentHandleId, active: bool) {
        let Ok((lt, lid, _)) = self.get(id) else { return };
        settle_writes(&[(lt.clone(), lid)], Instant::now() + RESUME_WAIT).await;
        let before = lt.status(lid).map(|s| s.resume_gen).unwrap_or(0);
        if lt.request_resume(lid, false).is_err() {
            return;
        }
        let deadline = Instant::now() + RESUME_WAIT;
        while Instant::now() < deadline {
            if lt.status(lid).is_some_and(|s| s.resume_gen > before) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        write_resume(&self.store, &self.entries, id, &lt, lid, Some(active));
    }

    /// How saving the torrents' resume data goes: `None` before the first try,
    /// `Err` with why while the last save of any torrent failed (it is tried
    /// again every few seconds).
    pub fn resume_saves(&self) -> Option<Result<(), String>> {
        self.store.saves()
    }

    /// Every torrent the engine holds, by identity.
    pub fn held(&self) -> Vec<(TorrentHandleId, InfoHash)> {
        self.entries.lock().unwrap().iter().map(|(id, e)| (*id, e.key)).collect()
    }

    /// Drop a torrent the engine holds, keeping its files, and drop what was
    /// kept of it: the next start hashes them again from nothing. For a
    /// torrent the user removed, and for "check again" — whether or not it
    /// is in the engine now.
    pub async fn forget(&self, info_hash: InfoHash) -> TorrentResult<()> {
        if let Some(id) = self.find(info_hash) {
            self.remove(id, false).await?;
        }
        self.store.forget(&info_hash.to_hex());
        Ok(())
    }

    /// Rename file `file` of a running torrent to `to` (components below its
    /// own folder, already checked by the caller), and wait for libtorrent to
    /// say it was done. libtorrent renames the file on disk itself (it holds
    /// it open). Kept for every later add.
    pub async fn rename_file(&self, id: TorrentHandleId, file: usize, to: &[String]) -> TorrentResult<()> {
        let (lt, lid, _) = self.get(id)?;
        if let Some(e) = self.entries.lock().unwrap().get_mut(&id) {
            e.rename_answers.remove(&file);
        }
        // In the system's own separator: a backslash is a separator on Windows
        // only, and an ordinary character of a file's name elsewhere.
        lt.rename_file(lid, file, &to.join(std::path::MAIN_SEPARATOR_STR)).map_err(engine_err)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let answer = self.entries.lock().unwrap().get_mut(&id).and_then(|e| e.rename_answers.remove(&file));
            match answer {
                Some(Ok(())) => break,
                Some(Err(why)) => return Err(TorrentError::Engine(format!("the file could not be renamed: {why}"))),
                None if Instant::now() > deadline => return Err(TorrentError::Engine("the engine did not say whether the file was renamed".into())),
                None => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        // Its place among the real files (padding is never on disk).
        let at = lt.files(lid).iter().take(file).filter(|f| !f.pad).count();
        let mut entries = self.entries.lock().unwrap();
        if let Some(e) = entries.get_mut(&id) {
            e.renamed.retain(|(i, _)| *i != file);
            e.renamed.push((file, to.to_vec()));
            // The resume description and the completion sync use it.
            let place = to.iter().fold(e.save_path.clone(), |acc, c| acc.join(c));
            if let Some(slot) = e.disk.get_mut(at) {
                *slot = place;
            }
        }
        Ok(())
    }

    /// A torrent's files were moved from folder `from` to `to` (the engine
    /// does not hold it): what it verified is carried to the new place when
    /// every file arrived as it was, else forgotten (the next start checks).
    /// Returns whether it was carried.
    pub fn relocate(&self, info: &TorrentInfo, renamed: &[(usize, Vec<String>)], from: &Path, to: &Path) -> bool {
        let moved: Vec<(PathBuf, PathBuf)> = disk_paths_renamed(from, info, renamed).into_iter().zip(disk_paths_renamed(to, info, renamed)).collect();
        self.store.relocate(&info.info_hash.to_hex(), from, to, &moved)
    }

    /// Find a torrent the engine is holding, by its identity.
    pub fn find(&self, info_hash: InfoHash) -> Option<TorrentHandleId> {
        self.entries.lock().unwrap().iter().find(|(_, e)| e.key == info_hash || e.hashes.contains(&info_hash)).map(|(id, _)| *id)
    }

    fn find_hashes(&self, h: &InfoHashes) -> Option<TorrentHandleId> {
        self.entries.lock().unwrap().iter().find(|(_, e)| e.hashes.same(h)).map(|(id, _)| *id)
    }

    /// Read where a torrent has got to. `None` once it has been removed.
    pub fn snapshot(&self, id: TorrentHandleId) -> Option<TorrentSnapshot> {
        let (lt, lid, side) = self.get(id).ok()?;
        let s = lt.status(lid)?;
        // The chosen files' own verified bytes: libtorrent's wanted total
        // counts whole pieces, so a piece shared with a file not chosen would
        // count beyond the choice.
        let file_progress = lt.file_progress(lid);
        let (done, selected) = {
            let entries = self.entries.lock().unwrap();
            let e = entries.get(&id)?;
            let selected: u64 = e.sizes.iter().zip(&e.wanted).filter(|(_, w)| **w).map(|(s, _)| *s).sum();
            let done: u64 = file_progress.iter().zip(&e.wanted).filter(|(_, w)| **w).map(|(d, _)| *d).sum();
            // Before the first per-file reading, libtorrent's own count (capped).
            let done = if file_progress.is_empty() { s.total_wanted_done.min(selected) } else { done.min(selected) };
            (done, selected)
        };
        // Finished only when libtorrent says so AND every wanted file's
        // verified bytes are all there: right after more of it is wanted,
        // libtorrent can still say finished (new priorities land after a disk
        // round trip). A late per-file reading delays this; never the reverse.
        let all_there = !file_progress.is_empty() && done >= selected;
        let finished = (s.finished || s.seeding) && all_there && !s.paused && !s.state.checking();
        // "Complete" means verified, on disk, and its resume data saved after
        // the flush — never before (G3: finished before flushed). What does
        // not come is asked for again, a few times, and then said (F06):
        // never waited for without end, and never taken for done.
        let (complete, unconfirmed, not_safe) = {
            let mut entries = self.entries.lock().unwrap();
            let e = entries.get_mut(&id)?;
            let synced = {
                let done = e.sync_done.lock().unwrap_or_else(|p| p.into_inner());
                if done.round >= e.sync_asked && e.completion == Completion::Syncing {
                    e.unconfirmed = done.unconfirmed.clone();
                    e.not_safe = done.failed.clone();
                }
                done.round >= e.sync_asked
            };
            let (mut next, mut ask, mut complete) = completion_step(e.completion, finished, s.flushed, synced, s.resume_gen);
            if next == Completion::NotFinished {
                (e.unconfirmed, e.not_safe) = (None, None);
            } else if e.not_safe.is_some() {
                // Said below as the torrent's error; starting it again looks
                // at its files afresh.
                (next, ask, complete) = (e.completion, None, false);
            } else if next == e.completion && !complete {
                match overdue(next, e.step_since.elapsed(), e.step_asked) {
                    Overdue::Wait => {}
                    Overdue::Again(again) => ask = Some(again),
                    Overdue::GiveUp => match next {
                        Completion::Syncing => {
                            e.unconfirmed = Some("the system did not say in time that its files are on the disk".into());
                            (next, ask) = (Completion::Saving(s.resume_gen), Some(Ask::SaveResume));
                        }
                        Completion::Saving(_) => {
                            e.unconfirmed.get_or_insert_with(|| "where it got to could not be saved, so its files may be checked again at its next start".into());
                            complete = true;
                        }
                        _ => e.not_safe = Some("every piece was verified, but the last ones were never confirmed as written to the disk; resume it to check and finish it".into()),
                    },
                }
            }
            if ask.is_some() {
                e.step_asked = if next == e.completion { e.step_asked + 1 } else { 1 };
                e.step_since = Instant::now();
            }
            e.completion = next;
            match ask {
                Some(Ask::Flush) => {
                    let _ = lt.flush(lid);
                }
                Some(Ask::Sync) => {
                    e.sync_asked += 1;
                    // The chosen files must be there; the rest may be.
                    let layout = lt.files(lid);
                    let real = layout.iter().enumerate().filter(|(_, f)| !f.pad).map(|(i, _)| i);
                    let files = real.zip(&e.disk).map(|(i, path)| (path.clone(), e.wanted.get(i) == Some(&true) && e.sizes.get(i).is_some_and(|s| *s > 0))).collect();
                    sync_files(files, e.sync_asked, e.sync_done.clone());
                }
                Some(Ask::SaveResume) => {
                    let _ = lt.request_resume(lid, false);
                }
                None => {}
            }
            (complete, e.unconfirmed.clone().filter(|_| complete), e.not_safe.clone())
        };
        let error = s.error.or(not_safe);
        let phase = phase_of(error.is_some(), s.paused, s.state.checking(), finished, complete);
        let adapters = if side == Side::MultiWan {
            lt.adapters(lid)
                .into_iter()
                .filter_map(|a| Some(AdapterBytes { local: a.local?, verified: a.verified, failed: a.failed, connections: a.connections, download_bps: a.download_bps }))
                .collect()
        } else {
            Vec::new()
        };
        Some(TorrentSnapshot {
            phase,
            downloaded_bytes: done,
            selected_bytes: if s.state.checking() { 0 } else { selected },
            uploaded_bytes: s.uploaded,
            download_bps: s.download_bps,
            upload_bps: s.upload_bps,
            peers_connected: s.peers,
            peers_known: s.peers.max(s.list_peers),
            seeds_connected: s.seeds,
            file_progress,
            network_verified_bytes: s.net_verified,
            failed_bytes: s.net_failed,
            redundant_bytes: s.redundant_bytes,
            wire_downloaded_bytes: s.downloaded,
            adapters,
            error,
            unconfirmed,
        })
    }

    /// Whether libtorrent itself says every wanted piece of this torrent is
    /// verified. [`Self::snapshot`] asks more: the per-file counts come a
    /// reading later than that word, and until they do (a torrent just taken
    /// up again from its resume data) it reads as downloading although nothing
    /// is missing.
    pub fn says_finished(&self, id: TorrentHandleId) -> bool {
        let Ok((lt, lid, _)) = self.get(id) else { return false };
        lt.status(lid).is_some_and(|s| (s.finished || s.seeding) && !s.state.checking())
    }

    /// Each piece's state and how many connected peers have it. `None`
    /// when the engine does not hold it or has no metadata yet.
    async fn piece_states(&self, id: TorrentHandleId) -> Option<Vec<(PieceState, i32)>> {
        let (lt, lid, _) = self.get(id).ok()?;
        let wanted: Vec<bool> = self.entries.lock().unwrap().get(&id)?.wanted.clone();
        let (pieces, spans) = tokio::task::spawn_blocking(move || {
            let pieces = lt.pieces(lid);
            let spans: Vec<(u64, u64, u64)> = wanted
                .iter()
                .enumerate()
                .filter(|(_, w)| **w)
                .filter_map(|(f, _)| lt.file_span(lid, f).ok().map(|(off, size, plen, _)| (off, size, plen)))
                .collect();
            (pieces, spans)
        })
        .await
        .ok()?;
        let (state, avail) = pieces?;
        // A piece is wanted when any chosen file has bytes in it.
        let mut needed = vec![false; state.len()];
        for (off, size, plen) in spans {
            if size == 0 || plen == 0 {
                continue;
            }
            for p in off / plen..=(off + size - 1) / plen {
                if let Some(n) = usize::try_from(p).ok().and_then(|p| needed.get_mut(p)) {
                    *n = true;
                }
            }
        }
        Some(
            state
                .iter()
                .enumerate()
                .map(|(p, bits)| {
                    let a = avail.get(p).copied().unwrap_or(0);
                    let s = if bits & 1 != 0 {
                        PieceState::Verified
                    } else if !needed[p] {
                        PieceState::Skipped
                    } else if bits & 2 != 0 {
                        PieceState::Downloading
                    } else if a <= 0 {
                        PieceState::Unavailable
                    } else {
                        PieceState::Missing
                    };
                    (s, a)
                })
                .collect(),
        )
    }

    /// A running torrent's piece map, in at most `cells` cells (1 to 1024).
    /// `None` when the engine does not hold it or has no metadata yet.
    pub async fn piece_map(&self, id: TorrentHandleId, cells: usize) -> Option<PieceMap> {
        self.piece_states(id).await.map(|s| PieceMap::of(&s, cells))
    }

    /// What a running torrent can count on to finish: connected seeds and
    /// peers, how many copies of it they hold, which of its missing pieces no
    /// connected peer has, and what its trackers report. `None` when the
    /// engine does not hold it or has no metadata yet. VoltGet never asks a
    /// tracker for this on its own (no scrape requests): it reads what
    /// announces brought back.
    pub async fn health(&self, id: TorrentHandleId) -> Option<TorrentHealth> {
        let (lt, lid, _) = self.get(id).ok()?;
        let states = self.piece_states(id).await?;
        let missing = states.iter().filter(|(s, _)| matches!(s, PieceState::Downloading | PieceState::Missing | PieceState::Unavailable)).count();
        let unavailable = states.iter().filter(|(s, _)| *s == PieceState::Unavailable).count();
        let s = lt.status(lid)?;
        let trackers = self.tracker_status(id).await;
        Some(TorrentHealth {
            seeds_connected: s.seeds,
            peers_connected: s.peers,
            distributed_copies_milli: if s.distributed_copies.is_finite() && s.distributed_copies > 0.0 { (s.distributed_copies * 1000.0) as u32 } else { 0 },
            missing_pieces: u32::try_from(missing).unwrap_or(u32::MAX),
            unavailable_pieces: u32::try_from(unavailable).unwrap_or(u32::MAX),
            reported_seeds: trackers.iter().filter_map(|t| t.seeds).max(),
            reported_peers: trackers.iter().filter_map(|t| t.peers).max(),
        })
    }

    /// The trackers a running torrent announces to, and how each answered.
    /// Empty when the engine does not hold it. Under a proxy only the ones
    /// it can carry were ever given to libtorrent.
    pub async fn tracker_status(&self, id: TorrentHandleId) -> Vec<TrackerSnapshot> {
        let Ok((lt, lid, _)) = self.get(id) else { return Vec::new() };
        let list = tokio::task::spawn_blocking(move || lt.trackers(lid)).await.unwrap_or_default();
        list.into_iter().map(tracker_snapshot).collect()
    }

    /// The peers a torrent is connected to now; empty when it is not live.
    pub async fn peers(&self, id: TorrentHandleId) -> Vec<PeerSnapshot> {
        let Ok((lt, lid, _)) = self.get(id) else { return Vec::new() };
        let proxied = self.proxied();
        let peers = tokio::task::spawn_blocking(move || lt.peers(lid)).await.unwrap_or_default();
        let mut out: Vec<PeerSnapshot> = peers.into_iter().filter_map(|p| peer_snapshot(p, proxied)).collect();
        out.sort_by(|a, b| a.address.cmp(&b.address));
        out
    }

    /// Stop transferring, keeping what is on disk and what the engine knows.
    pub async fn pause(&self, id: TorrentHandleId) -> TorrentResult<()> {
        self.set_running(id, false)
    }

    /// Start transferring again after [`Self::pause`].
    pub async fn resume(&self, id: TorrentHandleId) -> TorrentResult<()> {
        self.set_running(id, true)
    }

    /// Take a torrent out of the engine.
    ///
    /// `delete_files` is passed on only when the user asked for the data to
    /// go; every other caller — pausing, queueing, shutting down — leaves the
    /// files exactly where they are.
    pub async fn remove(&self, id: TorrentHandleId, delete_files: bool) -> TorrentResult<()> {
        let Ok((lt, lid, side)) = self.get(id) else { return Ok(()) };
        let key = self.entries.lock().unwrap().get(&id).map(|e| e.key);
        self.stop_wanting(Some(id));
        if side == Side::MultiWan {
            if let Some(s) = self.multiwan_side() {
                s.driver.lock().unwrap().release(lid);
            }
        }
        self.entries.lock().unwrap().remove(&id);
        lt.remove(lid, delete_files).map_err(engine_err)?;
        if delete_files {
            if let Some(k) = key {
                self.store.forget(&k.to_hex());
            }
        }
        self.rebalance_caps();
        Ok(())
    }

    /// Out of the engine without deleting its resume data (moving sessions).
    fn detach(&self, id: TorrentHandleId) {
        if let Ok((lt, lid, _)) = self.get(id) {
            let _ = lt.remove(lid, false);
        }
        self.entries.lock().unwrap().remove(&id);
    }

    /// Change which files a running torrent downloads.
    pub async fn select_files(&self, id: TorrentHandleId, files: &[usize]) -> TorrentResult<()> {
        let (lt, lid, _) = self.get(id)?;
        let theirs = lt.files(lid);
        let prios: Vec<u8> = theirs.iter().enumerate().map(|(i, f)| if !f.pad && files.contains(&i) { 4 } else { 0 }).collect();
        lt.set_file_priorities(lid, &prios).map_err(engine_err)?;
        if let Some(e) = self.entries.lock().unwrap().get_mut(&id) {
            e.wanted = prios.iter().map(|p| *p > 0).collect();
        }
        self.apply_piece_mode(id);
        Ok(())
    }

    /// Replace a running torrent's trackers with `urls` (each its own tier,
    /// in order; through a proxy only those it can carry).
    pub fn set_trackers(&self, id: TorrentHandleId, urls: &[String]) -> TorrentResult<()> {
        let (lt, lid, _) = self.get(id)?;
        let urls = if self.config.disable_trackers { &[][..] } else { urls };
        let kept: Vec<(String, u8)> = self.trackers(urls).into_iter().enumerate().map(|(i, u)| (u, u8::try_from(i).unwrap_or(u8::MAX))).collect();
        lt.replace_trackers(lid, &kept).map_err(engine_err)
    }

    /// Which ways of finding peers beyond its trackers a torrent may use, as
    /// libtorrent holds it: a private torrent may use none of them (BEP 27).
    /// `None` when the engine does not hold it.
    pub fn discovery(&self, id: TorrentHandleId) -> Option<TorrentDiscovery> {
        let (lt, lid, _) = self.get(id).ok()?;
        let f = lt.status(lid)?.flags;
        Some(TorrentDiscovery { dht: !f.no_dht, pex: !f.no_pex, lsd: !f.no_lsd })
    }

    /// Apply a torrent's own choices live, on whichever session holds it.
    pub fn set_options(&self, id: TorrentHandleId, options: TorrentOptions) -> TorrentResult<()> {
        let (lt, lid, _) = self.get(id)?;
        let caps = {
            let mut entries = self.entries.lock().unwrap();
            let e = entries.get_mut(&id).ok_or(TorrentError::Engine("that torrent is not running".into()))?;
            e.options = options;
            e.caps
        };
        let off = voltget_torrent_lt::TFlags::default();
        let mask = voltget_torrent_lt::TFlags { super_seeding: true, ..off };
        lt.set_flags(lid, voltget_torrent_lt::TFlags { super_seeding: options.super_seeding, ..off }, mask).map_err(engine_err)?;
        lt.set_torrent_limits_full(lid, caps.0, caps.1, options.max_connections, options.max_uploads).map_err(engine_err)
    }

    /// The choices libtorrent holds for a torrent now (what it applied, not
    /// what was asked). `None` when the engine does not hold it.
    pub fn options(&self, id: TorrentHandleId) -> Option<TorrentOptions> {
        let (lt, lid, _) = self.get(id).ok()?;
        let (max_connections, max_uploads) = lt.torrent_counts(lid)?;
        Some(TorrentOptions { super_seeding: lt.status(lid)?.flags.super_seeding, max_connections, max_uploads })
    }

    /// A torrent's own download and upload rate limits as libtorrent holds
    /// them (`None`: none of its own).
    pub fn torrent_rates(&self, id: TorrentHandleId) -> Option<(Option<u64>, Option<u64>)> {
        let (lt, lid, _) = self.get(id).ok()?;
        lt.torrent_rates(lid)
    }

    /// Change the connection limit and upload slots shared by every torrent,
    /// live (`None`: libtorrent's own). Split between the sessions as the
    /// speed caps are.
    pub fn set_connection_limits(&self, connections: Option<u32>, slots: Option<u32>) {
        *self.counts.lock().unwrap() = (connections, slots);
        self.rebalance_caps();
    }

    /// What libtorrent holds now, per running session (standard first): its
    /// download and upload rate limits (`None`: no limit).
    pub fn session_rates(&self) -> Vec<(Option<i64>, Option<i64>)> {
        let limit = |v: Option<i64>| v.filter(|v| *v > 0);
        [self.std_lt(), self.multiwan_side().map(|s| s.lt.clone())]
            .into_iter()
            .flatten()
            .map(|lt| (limit(lt.setting_int("download_rate_limit")), limit(lt.setting_int("upload_rate_limit"))))
            .collect()
    }

    /// The port the Multi-WAN session listens on (on each of its adapters'
    /// addresses only), while it runs.
    pub fn multi_wan_listen_port(&self) -> Option<u16> {
        self.multiwan_side()?.lt.listen_port()
    }

    /// What libtorrent holds now for an int or bool setting of the standard
    /// or the Multi-WAN session (`None`: no such session, or no such
    /// setting): proof of what was applied, for diagnostics and tests.
    pub fn session_setting(&self, multi_wan: bool, name: &str) -> Option<i64> {
        let lt = if multi_wan { self.multiwan_side()?.lt.clone() } else { self.std_lt()? };
        lt.setting_int(name)
    }

    /// What libtorrent holds now, per running session (standard first): its
    /// connection limit and upload slots.
    pub fn session_counts(&self) -> Vec<(Option<i64>, Option<i64>)> {
        [self.std_lt(), self.multiwan_side().map(|s| s.lt.clone())]
            .into_iter()
            .flatten()
            .map(|lt| (lt.setting_int("connections_limit"), lt.setting_int("unchoke_slots_limit")))
            .collect()
    }

    /// Announce to every tracker now, whatever their intervals say (the
    /// user asked).
    pub fn reannounce(&self, id: TorrentHandleId) -> TorrentResult<()> {
        let (lt, lid, _) = self.get(id)?;
        lt.reannounce(lid, None, true).map_err(engine_err)
    }

    /// A torrent's own limits, live (`None`: none of its own; the session's
    /// global limits still apply). On whichever session holds it.
    pub fn set_limits(&self, id: TorrentHandleId, download_bps: Option<u64>, upload_bps: Option<u64>) -> TorrentResult<()> {
        let (lt, lid, _) = self.get(id)?;
        let options = {
            let mut entries = self.entries.lock().unwrap();
            let e = entries.get_mut(&id).ok_or(TorrentError::Engine("that torrent is not running".into()))?;
            e.caps = (download_bps, upload_bps);
            e.options
        };
        lt.set_torrent_limits_full(lid, download_bps, upload_bps, options.max_connections, options.max_uploads).map_err(engine_err)
    }

    /// Set each file's priority, live: 0 skip, 1 low, 4 normal, 6 high, 7
    /// max (libtorrent's levels), one per file in the torrent's order. Pad
    /// files are always skipped; a missing level reads as normal for a real
    /// file, one above 7 as 7. What the torrent counts as wanted follows.
    pub async fn set_file_levels(&self, id: TorrentHandleId, levels: &[u8]) -> TorrentResult<()> {
        let (lt, lid, _) = self.get(id)?;
        let theirs = lt.files(lid);
        let prios: Vec<u8> = theirs
            .iter()
            .enumerate()
            .map(|(i, f)| if f.pad { 0 } else { levels.get(i).copied().map_or(4, |l| l.min(7)) })
            .collect();
        lt.set_file_priorities(lid, &prios).map_err(engine_err)?;
        if let Some(e) = self.entries.lock().unwrap().get_mut(&id) {
            e.wanted = prios.iter().map(|p| *p > 0).collect();
        }
        self.apply_piece_mode(id);
        Ok(())
    }

    /// Copy the start of file `file` of a torrent, as far as it has arrived
    /// unbroken, into a new file `to`: at most `max` bytes. Returns how many.
    ///
    /// Pieces land on disk in any order, with gaps between them, so the file
    /// itself cannot say where its start ends. The copy is read back through
    /// libtorrent, which serves only pieces that passed their hash check (and
    /// sees writes not yet on disk), and it stops at the first piece that
    /// has not arrived.
    pub async fn copy_file_start(&self, id: TorrentHandleId, file: usize, to: &Path, max: u64) -> TorrentResult<u64> {
        let (lt, lid, _) = self.get(id)?;
        let to = to.to_path_buf();
        tokio::task::spawn_blocking(move || lt.copy_file_start(lid, file, &to, max))
            .await
            .map_err(|e| TorrentError::Engine(e.to_string()))?
            .map_err(engine_err)
    }

    /// Fetch the start of file `file` before the rest of the torrent, up to
    /// `bytes`, so a preview has something to show: the pieces it lies in get
    /// deadlines, earliest first, over the connections the torrent already
    /// has. Only one start is wanted at a time: asking for another replaces it.
    pub async fn want_file_start(&self, id: TorrentHandleId, file: usize, bytes: u64) -> TorrentResult<()> {
        let (lt, lid, _) = self.get(id)?;
        let previous = self.wanted.lock().unwrap().replace((id, file));
        if let Some((pid, _)) = previous.filter(|p| *p != (id, file)) {
            if let Ok((plt, plid, _)) = self.get(pid) {
                let _ = plt.clear_deadlines(plid);
            }
        }
        lt.want_file_start(lid, file, bytes).map_err(engine_err)
    }

    /// Stop fetching a file's start first: for `id`, or whichever it is.
    /// Its piece mode is asked for again (clearing the preview's deadlines
    /// cleared a first-and-last's too).
    fn stop_wanting(&self, id: Option<TorrentHandleId>) {
        let taken = {
            let mut wanted = self.wanted.lock().unwrap();
            if wanted.as_ref().is_some_and(|(w, _)| id.is_none_or(|id| id == *w)) { wanted.take() } else { None }
        };
        if let Some((w, _)) = taken {
            if let Ok((lt, lid, _)) = self.get(w) {
                let _ = lt.clear_deadlines(lid);
                self.apply_piece_mode(w);
            }
        }
    }

    /// The web seeds libtorrent still uses for a torrent: one that sent bad
    /// data is dropped for good (`ban_web_seeds`), one that failed otherwise
    /// only for a while. Raw addresses, which may carry a secret: for checks,
    /// never shown.
    pub fn web_seeds(&self, id: TorrentHandleId) -> Vec<String> {
        self.get(id).map(|(lt, lid, _)| lt.url_seeds(lid)).unwrap_or_default()
    }

    /// Ask for a torrent's pieces in this order from now on (and on every
    /// later change of its files). Kept by the Core across runs.
    pub fn set_piece_mode(&self, id: TorrentHandleId, mode: PieceMode) -> TorrentResult<()> {
        let before = {
            let mut entries = self.entries.lock().unwrap();
            let e = entries.get_mut(&id).ok_or(TorrentError::Engine("that torrent is not running".into()))?;
            std::mem::replace(&mut e.piece_mode, mode)
        };
        if before == PieceMode::FirstLast && mode != PieceMode::FirstLast && !self.previewing(id) {
            if let Ok((lt, lid, _)) = self.get(id) {
                let _ = lt.clear_deadlines(lid);
            }
        }
        self.apply_piece_mode(id);
        Ok(())
    }

    /// Whether a preview is fetching one of this torrent's file starts now.
    fn previewing(&self, id: TorrentHandleId) -> bool {
        self.wanted.lock().unwrap().as_ref().is_some_and(|(w, _)| *w == id)
    }

    /// Tell libtorrent the order a torrent's pieces are wanted in: the
    /// sequential flag at once, first-and-last deadlines by the pump as soon
    /// as the torrent downloads ([`ask_pending_deadlines`]).
    fn apply_piece_mode(&self, id: TorrentHandleId) {
        let Ok((lt, lid, _)) = self.get(id) else { return };
        let mode = {
            let mut entries = self.entries.lock().unwrap();
            let Some(e) = entries.get_mut(&id) else { return };
            e.deadlines_pending = e.piece_mode == PieceMode::FirstLast;
            e.piece_mode
        };
        let off = voltget_torrent_lt::TFlags::default();
        let seq = voltget_torrent_lt::TFlags { sequential: true, ..off };
        let _ = lt.set_flags(lid, if mode == PieceMode::Sequential { seq } else { off }, seq);
    }

    /// The addresses banned for sending bad data while this torrent has been
    /// in the engine (bans last for the session, as libtorrent keeps them).
    pub fn banned_peers(&self, id: TorrentHandleId) -> Vec<IpAddr> {
        self.entries.lock().unwrap().get(&id).map(|e| e.banned.clone()).unwrap_or_default()
    }

    /// Which of a torrent's pieces are verified, in order. Empty when the
    /// engine does not hold it or has no metadata yet.
    pub async fn verified_pieces(&self, id: TorrentHandleId) -> Vec<bool> {
        let Ok((lt, lid, _)) = self.get(id) else { return Vec::new() };
        tokio::task::spawn_blocking(move || lt.pieces(lid))
            .await
            .ok()
            .flatten()
            .map(|(state, _)| state.into_iter().map(|s| s & 1 != 0).collect())
            .unwrap_or_default()
    }

    /// The caps every torrent shares, changed while they run: VoltGet's
    /// global speed limit (its torrent share) and the upload budget.
    ///
    /// With torrents in both sessions the caps are split between them by how
    /// many each runs, so together they never exceed what the user set.
    pub fn set_global_limits(&self, download_bps: Option<u64>, upload_bps: Option<u64>) {
        let changed = {
            let mut caps = self.caps.lock().unwrap();
            let changed = *caps != (download_bps, upload_bps);
            *caps = (download_bps, upload_bps);
            changed
        };
        if changed {
            self.rebalance_caps();
        }
    }

    fn rebalance_caps(&self) {
        let (down, up) = *self.caps.lock().unwrap();
        let (std_n, mw_n) = {
            let e = self.entries.lock().unwrap();
            let n = |s: Side| e.values().filter(|x| x.side == s && x.run_wanted).count() as u64;
            (n(Side::Standard), n(Side::MultiWan))
        };
        let split = |cap: Option<u64>| cap.map(|c| split_cap(c, std_n, mw_n)).unwrap_or((None, None));
        let (d_std, d_mw) = split(down);
        let (u_std, u_mw) = split(up);
        if let Some(s) = self.std_lt() {
            s.set_limits(d_std, u_std);
        }
        if let Some(s) = self.multiwan_side() {
            s.lt.set_limits(d_mw, u_mw);
        }
        // The connection limit and upload slots, shared the same way while a
        // Multi-WAN session runs (never below 2 connections and 1 slot each);
        // all of it to the standard session otherwise.
        let (conns, slots) = *self.counts.lock().unwrap();
        let mw_runs = self.multiwan_side().is_some();
        let share = |v: Option<u32>, floor: u32| match v {
            None => (None, None),
            Some(v) if !mw_runs => (Some(v.max(floor)), None),
            Some(v) => {
                let (a, b) = split_count(v, std_n, mw_n, floor);
                (Some(a), Some(b))
            }
        };
        let (c_std, c_mw) = share(conns, 2);
        let (u_std, u_mw) = share(slots, 1);
        let apply = |lt: &LtSession, c: Option<u32>, u: Option<u32>| {
            // `None`: libtorrent's own again.
            let s = [
                voltget_torrent_lt::Setting::Int("connections_limit", i64::from(c.unwrap_or(200))),
                voltget_torrent_lt::Setting::Int("unchoke_slots_limit", i64::from(u.unwrap_or(8))),
            ];
            let _ = lt.apply(&s);
        };
        if let Some(s) = self.std_lt() {
            apply(&s, c_std, u_std);
        }
        if let Some(s) = self.multiwan_side() {
            apply(&s.lt, c_mw, u_mw);
        }
    }

    /// Stop everything and let go of the port. Every torrent's resume data is
    /// saved first; torrents keep their files; nothing is deleted.
    pub async fn shutdown(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        let ids: Vec<TorrentHandleId> = self.entries.lock().unwrap().keys().copied().collect();
        // Everything paused, its queued writes landed, then fresh resume data
        // for everything, together, then one wait.
        let mut held: Vec<(TorrentHandleId, Arc<LtSession>, LtId)> = Vec::new();
        for id in ids {
            if let Ok((lt, lid, _)) = self.get(id) {
                let _ = lt.pause(lid);
                held.push((id, lt, lid));
            }
        }
        {
            // Its own scope: these hold the sessions, which must be let go
            // before they are closed below (or the close waits, then fails).
            let all: Vec<(Arc<LtSession>, LtId)> = held.iter().map(|(_, lt, lid)| (lt.clone(), *lid)).collect();
            settle_writes(&all, Instant::now() + Duration::from_secs(10)).await;
        }
        let mut asked: Vec<(TorrentHandleId, Arc<LtSession>, LtId, i64)> = Vec::new();
        for (id, lt, lid) in held {
            let writes = self.entries.lock().unwrap().get(&id).map(|e| e.writes).unwrap_or_default();
            if !may_keep(writes, &lt, lid) {
                continue;
            }
            let g = lt.status(lid).map(|s| s.resume_gen).unwrap_or(0);
            if lt.request_resume(lid, false).is_ok() {
                asked.push((id, lt, lid, g));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !asked.iter().all(|(_, lt, lid, g)| lt.status(*lid).is_some_and(|s| s.resume_gen > *g)) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut clean = asked.iter().all(|(_, lt, lid, g)| lt.status(*lid).is_some_and(|s| s.resume_gen > *g));
        // Keep the blobs, then close every session — which closes (and so
        // flushes) every file — before describing the files: a description
        // taken while libtorrent still had them open could be outdated by its
        // last writes, and the next start would distrust it. A new engine must
        // never find this one's files still open.
        let blobs: Vec<(TorrentHandleId, Option<Vec<u8>>)> = asked.iter().map(|(id, lt, lid, _)| (*id, lt.resume_data(*lid))).collect();
        drop(asked);
        let dht = match self.std_lt() {
            Some(s) => tokio::task::spawn_blocking(move || s.state()).await.ok().flatten(),
            None => None,
        };
        let tasks: Vec<tokio::task::JoinHandle<()>> =
            [self.pump.lock().unwrap().take(), self.multiwan_task.lock().unwrap().take()].into_iter().flatten().collect();
        for t in tasks {
            t.abort();
            let _ = t.await;
        }
        let sessions: Vec<Arc<LtSession>> =
            [self.standard.lock().unwrap().take(), self.multiwan.lock().unwrap().take().map(|m| m.lt.clone())].into_iter().flatten().collect();
        for lt in sessions {
            // Anyone still holding the session (a call in flight) lets go
            // within moments; past that, it closes when the last one does.
            let deadline = Instant::now() + Duration::from_secs(5);
            while Arc::strong_count(&lt) > 1 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            match Arc::try_unwrap(lt) {
                Ok(lt) => {
                    let _ = tokio::task::spawn_blocking(move || lt.close()).await;
                }
                Err(_) => clean = false,
            }
        }
        let entries = self.entries.lock().unwrap();
        for (id, blob) in blobs {
            let (Some(blob), Some(e)) = (blob, entries.get(&id)) else {
                clean = false;
                continue;
            };
            if self.store.save(&e.key.to_hex(), &blob, &e.save_path, &e.disk, false).is_err() {
                clean = false;
            }
        }
        drop(entries);
        if let Some(d) = dht {
            let _ = crate::resume::write_atomic(&self.store.dir().join("session.dat"), &d);
        }
        if clean {
            self.marker.release();
        }
    }

    /// Through a proxy, refuse a torrent with no way left to find peers that
    /// stays inside it, rather than add one that waits for nothing. DHT and
    /// local discovery are off there, so what is left is `trackers` it can
    /// carry and the peers configured. Without a proxy, nothing changes.
    fn discovery_through_proxy(&self, trackers: usize, web_seeds: usize) -> TorrentResult<()> {
        let usable = (trackers > 0 && !self.config.disable_trackers) || web_seeds > 0;
        if self.config.socks5_proxy.is_none() || usable || !self.config.initial_peers.is_empty() {
            return Ok(());
        }
        Err(TorrentError::NoSafeDiscovery(
            "Through the SOCKS5 proxy this torrent has no way to find peers: its only trackers use UDP, which would go \
             around the proxy. Add an HTTP or HTTPS tracker, or turn the proxy off."
                .into(),
        ))
    }

    /// With Multi-WAN, a torrent with no source of its own (`sources`: its
    /// trackers, web seeds and named peers) can find no one: that session uses
    /// no DHT, LSD or port mapping. Refused at once, saying why.
    fn discovery_on_multiwan(&self, sources: usize) -> TorrentResult<()> {
        if sources > 0 || !self.config.initial_peers.is_empty() {
            return Ok(());
        }
        Err(TorrentError::NoMultiWanDiscovery(
            "With Multi-WAN this torrent has no way to find peers: it names no tracker, and Multi-WAN does not use DHT. \
             Add a tracker, or turn Multi-WAN off for this download."
                .into(),
        ))
    }

    /// Trackers (or web seeds), keeping only what a configured proxy can carry.
    fn trackers(&self, given: &[String]) -> Vec<String> {
        given
            .iter()
            .filter(|t| self.config.socks5_proxy.is_none() || crate::strict::proxyable_tracker(t))
            .cloned()
            .collect()
    }

    /// Replace the IP filter on every session, live: a connection to an
    /// address it now blocks is closed, and none is made again.
    pub fn set_ip_filter(&self, ranges: Arc<Vec<voltget_torrent_lt::IpRange>>) -> TorrentResult<()> {
        let _one_at_a_time = self.filter_change.lock().unwrap();
        self.ip_filter.lock().unwrap().ranges = ranges;
        self.push_filter()
    }

    /// Block every IPv6 address on every session, live, beside the user's own
    /// filter, or lift that again. The Core does this while a VPN that
    /// carries no IPv6 is the way out: a peer, tracker or web seed over IPv6
    /// would be reached by the network card, outside the VPN (A-01). Through
    /// a SOCKS5 proxy all of them are reached by the proxy: never then.
    pub fn set_ipv6_blocked(&self, blocked: bool) -> TorrentResult<()> {
        let blocked = blocked && !self.proxied();
        let _one_at_a_time = self.filter_change.lock().unwrap();
        if self.ipv6_blocked() == blocked {
            return Ok(());
        }
        self.ip_filter.lock().unwrap().block_ipv6 = blocked;
        if let Err(e) = self.push_filter() {
            // Not in force: asked for again, it is tried again.
            self.ip_filter.lock().unwrap().block_ipv6 = !blocked;
            return Err(e);
        }
        if blocked {
            tracing::info!("torrents use no IPv6 now: the VPN on the way out does not carry it");
        } else {
            tracing::info!("torrents may use IPv6 again");
        }
        Ok(())
    }

    /// Whether every IPv6 address is blocked now ([`Self::set_ipv6_blocked`]).
    pub fn ipv6_blocked(&self) -> bool {
        self.ip_filter.lock().unwrap().block_ipv6
    }

    /// Give every session the filter as it is now.
    fn push_filter(&self) -> TorrentResult<()> {
        let filter = self.ip_filter.lock().unwrap().in_force();
        for lt in [self.std_lt(), self.multiwan_side().map(|s| s.lt.clone())].into_iter().flatten() {
            lt.set_ip_filter(&filter).map_err(engine_err)?;
        }
        Ok(())
    }

    /// How many ranges the user's IP filter in force blocks.
    pub fn ip_filter_ranges(&self) -> usize {
        self.ip_filter.lock().unwrap().ranges.len()
    }

    /// The peer encryption every session of this engine was started with.
    /// Changing it means a new engine: connections made under the old one
    /// must not carry on (a plain connection under "Require").
    pub fn encryption(&self) -> voltget_torrent_lt::Encryption {
        self.config.encryption
    }

    /// Whether this engine sends everything through a proxy.
    pub fn proxied(&self) -> bool {
        self.config.socks5_proxy.is_some()
    }
}

impl Drop for TorrentEngine {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        for t in [self.pump.lock().unwrap().take(), self.multiwan_task.lock().unwrap().take()].into_iter().flatten() {
            t.abort();
        }
    }
}

/// One Multi-WAN scheduling decision over the torrents the Core wants running.
fn tick_side(side: &MultiWanSide, entries: &Mutex<HashMap<TorrentHandleId, Entry>>) {
    let ids: Vec<LtId> = entries.lock().unwrap().values().filter(|e| e.side == Side::MultiWan && e.run_wanted).map(|e| e.lt).collect();
    let eligible = side.eligible.lock().unwrap().clone();
    if let Err(e) = side.driver.lock().unwrap().tick(&side.lt, &ids, &eligible, Instant::now()) {
        tracing::warn!(error = %e, "Multi-WAN scheduling failed");
    }
}

/// Wait (until `deadline`) for the disk writes already queued for these
/// paused torrents to land. libtorrent counts a piece only once its blocks
/// are written, and resume data asked for before that leaves the piece out
/// — so a restart fetched it again (found by the graceful-restart loop: a
/// clean stop kept only what the run had started with, its last pieces
/// listed as unfinished with no block written). Its flush is a fence behind
/// every job already queued for the torrent's files. One without metadata
/// has no files and nothing to wait for.
async fn settle_writes(torrents: &[(Arc<LtSession>, LtId)], deadline: Instant) {
    let asked: Vec<&(Arc<LtSession>, LtId)> =
        torrents.iter().filter(|(lt, lid)| lt.status(*lid).is_some_and(|s| s.has_metadata) && lt.flush(*lid).is_ok()).collect();
    while Instant::now() < deadline && !asked.iter().all(|(lt, lid)| lt.status(*lid).is_some_and(|s| s.flushed)) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Ask for the first-and-last deadlines of the torrents on `side` that are
/// waiting for them and now download (metadata, not paused, not checking).
fn ask_pending_deadlines(lt: &LtSession, side: Side, entries: &Mutex<HashMap<TorrentHandleId, Entry>>) {
    let pending: Vec<(TorrentHandleId, LtId, Vec<bool>)> = entries
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, e)| e.side == side && e.deadlines_pending)
        .map(|(id, e)| (*id, e.lt, e.wanted.clone()))
        .collect();
    for (id, lid, wanted) in pending {
        let Some(st) = lt.status(lid) else { continue };
        if !st.has_metadata || st.paused || st.state.checking() {
            continue;
        }
        for (file, _) in wanted.iter().enumerate().filter(|(_, w)| **w) {
            if let Ok((_, size, piece_len, _)) = lt.file_span(lid, file) {
                // Two pieces, or a hundredth of the file when that is more.
                let span = (2 * piece_len).max(size / 100);
                let _ = lt.want_file_ends(lid, file, span);
            }
        }
        if let Some(e) = entries.lock().unwrap().get_mut(&id) {
            e.deadlines_pending = false;
        }
    }
}

/// Background work for the standard session: events and fresh resume data.
async fn pump_loop(
    standard: Arc<LtSession>,
    entries: Entries,
    store: Arc<Store>,
    stopped: Arc<AtomicBool>,
    port_map: Arc<Mutex<PortMapping>>,
    state_every: Duration,
) {
    let mut every = tokio::time::interval(Duration::from_millis(250));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_resume = Instant::now();
    let mut last_again = Instant::now();
    let mut last_state = Instant::now();
    loop {
        every.tick().await;
        if stopped.load(Ordering::Acquire) {
            return;
        }
        drain_events(&standard, Side::Standard, &entries, &store, Some(&port_map));
        ask_pending_deadlines(&standard, Side::Standard, &entries);
        if last_state.elapsed() >= state_every {
            last_state = Instant::now();
            let lt = standard.clone();
            if let Ok(Some(state)) = tokio::task::spawn_blocking(move || lt.state()).await {
                if let Err(e) = crate::resume::write_atomic(&store.dir().join("session.dat"), &state) {
                    tracing::warn!(error = %e, "the torrent session's state could not be saved");
                }
            }
        }
        if last_resume.elapsed() >= RESUME_EVERY {
            last_resume = Instant::now();
            refresh_resume(&standard, Side::Standard, &entries);
        }
        if last_again.elapsed() >= RESUME_AGAIN {
            last_again = Instant::now();
            resume_again(&standard, Side::Standard, &entries, &store);
        }
    }
}

/// Ask for resume data of every running torrent that changed.
fn refresh_resume(lt: &LtSession, side: Side, entries: &Mutex<HashMap<TorrentHandleId, Entry>>) {
    let running: Vec<LtId> = entries.lock().unwrap().values().filter(|e| e.side == side && e.run_wanted).map(|e| e.lt).collect();
    for lid in running {
        let _ = lt.request_resume(lid, true);
    }
}

/// Ask again for the resume data of the torrents on `side` whose last save
/// failed: all of it, changed since or not, because to libtorrent what it
/// handed over is saved. A held torrent has its turn too.
fn resume_again(lt: &LtSession, side: Side, entries: &Mutex<HashMap<TorrentHandleId, Entry>>, store: &Store) {
    for key in store.failing() {
        let held = entries.lock().unwrap().values().find(|e| e.key.to_hex() == key).map(|e| (e.side, e.lt));
        match held {
            Some((s, lid)) if s == side => {
                let _ = lt.request_resume(lid, false);
            }
            Some(_) => {}
            None => store.let_go(&key),
        }
    }
}

/// Write the resume data that arrived; note the rest for the log.
fn drain_events(lt: &LtSession, side: Side, entries: &Mutex<HashMap<TorrentHandleId, Entry>>, store: &Store, port_map: Option<&Mutex<PortMapping>>) {
    for ev in lt.events() {
        match ev {
            LtEvent::PortMapped { .. } | LtEvent::PortMapError { .. } => {
                if let Some(m) = port_map {
                    m.lock().unwrap().apply(&ev);
                }
            }
            LtEvent::ResumeSaved { id: lid, .. } => {
                let id = entries.lock().unwrap().iter().find(|(_, e)| e.side == side && e.lt == lid).map(|(id, _)| *id);
                if let Some(id) = id {
                    write_resume(store, entries, id, lt, lid, None);
                }
            }
            LtEvent::FileRenamed { id: lid, file, .. } | LtEvent::FileRenameFailed { id: lid, file, .. } => {
                let answer = match &ev {
                    LtEvent::FileRenameFailed { message, .. } => Err(message.clone()),
                    _ => Ok(()),
                };
                let mut entries = entries.lock().unwrap();
                if let Some(e) = entries.values_mut().find(|e| e.side == side && e.lt == lid) {
                    e.rename_answers.insert(file, answer);
                }
            }
            LtEvent::PeerBanned { id: lid, peer } => {
                // Kept for the torrent (diagnostics); never logged.
                if let Ok(addr) = peer.parse::<SocketAddr>() {
                    let mut entries = entries.lock().unwrap();
                    if let Some(e) = entries.values_mut().find(|e| e.side == side && e.lt == lid) {
                        if !e.banned.contains(&addr.ip()) {
                            if e.banned.len() >= BANS_KEPT {
                                e.banned.remove(0);
                            }
                            e.banned.push(addr.ip());
                        }
                    }
                }
            }
            LtEvent::ResumeFailed { .. } | LtEvent::Error { .. } | LtEvent::HashFailed { .. } => {
                tracing::debug!(?side, event = %redacted(&ev), "torrent engine");
            }
            LtEvent::AlertsDropped(n) | LtEvent::EventsDropped(n) => {
                tracing::warn!(?side, dropped = n, "the torrent engine dropped events under load");
            }
            _ => {}
        }
    }
}

/// An event without tracker or web seed URLs (they may hold a passkey).
fn redacted(ev: &LtEvent) -> String {
    match ev {
        LtEvent::TrackerError { id, times_in_row, .. } => format!("TrackerError {{ id: {id:?}, times_in_row: {times_in_row} }}"),
        LtEvent::TrackerReply { id, peers, .. } => format!("TrackerReply {{ id: {id:?}, peers: {peers} }}"),
        LtEvent::WebSeedError { id, .. } => format!("WebSeedError {{ id: {id:?} }}"),
        other => format!("{other:?}"),
    }
}

/// Whether where a torrent is may be written down ([`Writes`]).
fn may_keep(writes: Writes, lt: &LtSession, lid: LtId) -> bool {
    match writes {
        Writes::Allowed => true,
        Writes::Never => lt.status(lid).is_some_and(|s| s.finished || s.seeding),
        Writes::NotYet => false,
    }
}

fn write_resume(store: &Store, entries: &Mutex<HashMap<TorrentHandleId, Entry>>, id: TorrentHandleId, lt: &LtSession, lid: LtId, active: Option<bool>) {
    // The generation is read while the torrent is still held: a forget
    // removes it from `entries` first, so a save that gets past this point
    // either lands before the forget or is refused after it.
    let (key, generation) = {
        let e = entries.lock().unwrap();
        let Some(e) = e.get(&id) else { return };
        let key = e.key.to_hex();
        let generation = store.generation(&key);
        (key, generation)
    };
    let Some(blob) = lt.resume_data(lid) else { return };
    let (save, disk, running, writes) = {
        let e = entries.lock().unwrap();
        let Some(e) = e.get(&id) else { return };
        (e.save_path.clone(), e.disk.clone(), e.run_wanted, e.writes)
    };
    if !may_keep(writes, lt, lid) {
        return;
    }
    // A failure is the store's to log and to keep (`Store::saves`).
    let _ = store.save_as_of(&key, generation, &blob, &save, &disk, active.unwrap_or(running));
}

/// The most of what a tracker said that the tracker list shows.
const TRACKER_MESSAGE_CHARS: usize = 200;

/// What a tracker said, as the tracker list shows it (S15): any address in it
/// reduced first (`redact::urls`, so a cut can never hide a secret from it),
/// then one line of plain text — control characters as spaces, the characters
/// that make text read as something it is not dropped
/// (`paths::is_deceptive`: a direction override turns "x tracker" into
/// something else), runs of spaces as one — at most
/// [`TRACKER_MESSAGE_CHARS`]. A tracker's own words are untrusted.
fn tracker_message(said: &str) -> Option<String> {
    let redacted = voltget_core::redact::urls(said);
    let plain: String = redacted
        .chars()
        .filter(|c| !voltget_core::paths::is_deceptive(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(line.chars().take(TRACKER_MESSAGE_CHARS).collect::<String>()).filter(|m| !m.is_empty())
}

/// One of libtorrent's tracker entries, as VoltGet reports it.
fn tracker_snapshot(t: voltget_torrent_lt::LtTracker) -> TrackerSnapshot {
    // It works when any of its endpoints does (libtorrent announces from each
    // listen endpoint; an IPv6 one cannot reach an IPv4 tracker).
    let state = if t.ok_endpoints > 0 {
        TrackerState::Working
    } else if t.updating {
        TrackerState::Contacting
    } else if t.failing_endpoints > 0 || t.fails > 0 {
        TrackerState::Failing
    } else {
        TrackerState::NotContacted
    };
    let said = if state == TrackerState::Failing && !t.last_error.trim().is_empty() { &t.last_error } else { &t.message };
    let message = tracker_message(said);
    TrackerSnapshot {
        url: t.url,
        tier: t.tier,
        state,
        message,
        next_announce_secs: t.next_announce_secs,
        seeds: t.scrape_complete,
        peers: t.scrape_incomplete,
    }
}

/// libtorrent's per-file priorities: 4 (normal) for the chosen files, 0 for
/// the rest and for padding.
fn priorities(info: &TorrentInfo, only: Option<&[usize]>) -> Vec<u8> {
    info.files
        .iter()
        .enumerate()
        .map(|(i, f)| if f.pad || only.is_some_and(|o| !o.contains(&i)) { 0 } else { 4 })
        .collect()
}

/// The first file the engine would write under another name than VoltGet
/// read for it (SEC-08, F27), if any. `theirs` is the engine's own file list
/// (`LtSession::files`: its reading of the metadata, before any rename),
/// entry for entry with `info.files`. A single file is its name; each of
/// several sits under the torrent's own folder, which is flattened away
/// whatever the engine made of its name. A file the user renamed has the
/// user's name, and padding is never written.
fn engine_name_mismatch(info: &TorrentInfo, theirs: &[voltget_torrent_lt::LtFile], renamed: &[(usize, Vec<String>)]) -> Option<usize> {
    if theirs.len() != info.files.len() {
        return Some(theirs.len().min(info.files.len()));
    }
    for (i, (ours, t)) in info.files.iter().zip(theirs).enumerate() {
        if ours.pad || renamed.iter().any(|(r, _)| *r == i) {
            continue;
        }
        let written = if info.single_file {
            Some(t.path.as_str())
        } else {
            t.path.split_once('/').map(|(_, rest)| rest)
        };
        if written != Some(ours.path.join("/").as_str()) {
            return Some(i);
        }
    }
    None
}

/// Where VoltGet expects the engine to write each entry of `info`, below the
/// folder ('/'-separated): its path there (the torrent's own folder
/// flattened away; a single file by its name), the user's for a file the
/// user renamed (as [`disk_paths_renamed`]), "" for padding.
fn expected_names(info: &TorrentInfo, renamed: &[(usize, Vec<String>)]) -> Vec<String> {
    info.files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if f.pad {
                return String::new();
            }
            renamed.iter().find(|(r, _)| *r == i).map_or(&f.path, |(_, p)| p).join("/")
        })
        .collect()
}

/// Every real file's place on disk under `out` (the torrent's own folder was
/// flattened away; a single file sits in `out` itself).
#[cfg(test)]
fn disk_paths(out: &Path, info: &TorrentInfo) -> Vec<PathBuf> {
    disk_paths_renamed(out, info, &[])
}

/// The same, with the user's renames (index, path below the folder).
fn disk_paths_renamed(out: &Path, info: &TorrentInfo, renamed: &[(usize, Vec<String>)]) -> Vec<PathBuf> {
    info.files
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.pad)
        .map(|(i, f)| {
            let path = renamed.iter().find(|(r, _)| *r == i).map_or(&f.path, |(_, p)| p);
            path.iter().fold(out.to_path_buf(), |p, c| p.join(c))
        })
        .collect()
}

/// Turn a torrent's upload mode on or off (it asks for nothing, so nothing of
/// it is written).
fn upload_mode(lt: &LtSession, id: LtId, on: bool) -> Result<(), voltget_torrent_lt::LtError> {
    let none = voltget_torrent_lt::TFlags::default();
    lt.set_flags(id, voltget_torrent_lt::TFlags { upload_mode: on, ..none }, voltget_torrent_lt::TFlags { upload_mode: true, ..none })
}

/// Split `cap` between two sessions by how many torrents each runs: all of it
/// to one when the other runs none, never less than 4 KiB/s to either.
fn split_cap(cap: u64, a: u64, b: u64) -> (Option<u64>, Option<u64>) {
    const FLOOR: u64 = 4 * 1024;
    let floor = FLOOR.min(cap);
    match (a, b) {
        (_, 0) => (Some(cap), Some(floor)),
        (0, _) => (Some(floor), Some(cap)),
        _ => {
            let share_a = (cap.saturating_mul(a) / (a + b)).clamp(floor, cap.saturating_sub(floor).max(floor));
            (Some(share_a), Some(cap.saturating_sub(share_a).max(floor)))
        }
    }
}

/// Split a count (connections, upload slots) between the two sessions by how
/// many torrents each runs, so that together they hold exactly the count (a
/// session running none keeps only `floor`); never below `floor` for either,
/// so a count under twice the floor is raised to it.
fn split_count(total: u32, a: u64, b: u64, floor: u32) -> (u32, u32) {
    let total = total.max(2 * floor);
    let x = match (a, b) {
        (_, 0) => total - floor,
        (0, _) => floor,
        _ => u32::try_from(u64::from(total) * a / (a + b)).unwrap_or(total).clamp(floor, total - floor),
    };
    (x, total - x)
}

/// Whether `port` can be listened on now, on 0.0.0.0 and [::] alike, with TCP
/// and with UDP. Windows keeps blocks of UDP ports for itself (Hyper-V, WSL,
/// Docker) that TCP can still have. On one of those libtorrent opens no
/// listener at all, and gives every peer up after three tries over uTP: no
/// torrent reaches a peer until the engine starts again on another port.
pub fn port_free(port: u16) -> bool {
    port != 0 && udp_free(port) && std::net::TcpListener::bind(("0.0.0.0", port)).is_ok_and(|_v4| v6_free(port))
}

/// Whether UDP can have `port`, on 0.0.0.0 and on [::]. One after the other:
/// off Windows a plain `[::]` socket takes IPv4 as well.
fn udp_free(port: u16) -> bool {
    let free = |ip: IpAddr| std::net::UdpSocket::bind((ip, port)).is_ok();
    free(std::net::Ipv4Addr::UNSPECIFIED.into()) && free(std::net::Ipv6Addr::UNSPECIFIED.into())
}

/// Whether `[::]:port` can be listened on beside a held `0.0.0.0:port`.
#[cfg(not(unix))]
fn v6_free(port: u16) -> bool {
    std::net::TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, port)).is_ok()
}

/// Whether `[::]:port` can be listened on beside a held `0.0.0.0:port`.
///
/// Off Windows an IPv6 socket takes IPv4 connections too unless it is told
/// not to, so a plain `[::]` beside `0.0.0.0` on one port never binds.
/// libtorrent's own IPv6 listener is IPv6-only, and so is this probe.
#[cfg(unix)]
fn v6_free(port: u16) -> bool {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    // SAFETY: plain socket calls on a descriptor this function owns; every
    // pointer names a local of the size passed beside it.
    unsafe {
        let fd = libc::socket(libc::AF_INET6, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return false;
        }
        let s = OwnedFd::from_raw_fd(fd);
        let on: libc::c_int = 1;
        let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let p = std::ptr::addr_of!(on).cast::<libc::c_void>();
        // As `TcpListener::bind` does on these systems, so a port in
        // TIME_WAIT counts as free here as it does for 0.0.0.0 above.
        if libc::setsockopt(s.as_raw_fd(), libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, p, len) != 0
            || libc::setsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_REUSEADDR, p, len) != 0
        {
            return false;
        }
        let mut a: libc::sockaddr_in6 = std::mem::zeroed();
        a.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        a.sin6_port = port.to_be();
        let alen = std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t;
        libc::bind(s.as_raw_fd(), std::ptr::addr_of!(a).cast::<libc::sockaddr>(), alen) == 0 && libc::listen(s.as_raw_fd(), 16) == 0
    }
}

/// A port free on both 0.0.0.0 and [::], for TCP and UDP (0 if none was
/// found: libtorrent picks).
fn free_dual_stack_port() -> u16 {
    let first = std::net::TcpListener::bind(("0.0.0.0", 0)).and_then(|l| l.local_addr()).map_or(49_152, |a| a.port());
    free_port_from(first)
}

/// `first`, or another port when that is not free: each next one far from the
/// last, because the ports Windows keeps for itself lie side by side.
fn free_port_from(first: u16) -> u16 {
    let others = (1..64u32).map(|i| (49_152 + (u32::from(first) + i * 997) % 16_384) as u16);
    std::iter::once(first).chain(others).find(|p| port_free(*p)).unwrap_or(0)
}

/// What the completion gate asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    Flush,
    Sync,
    SaveResume,
}

/// One step of the completion gate. "Complete" is said only after every
/// piece is verified, a flush asked for after that has finished (libtorrent
/// can report a torrent finished while its last writes are still queued — G3),
/// the files forced from the system's cache to the disk after the flush, and
/// resume data asked for after that has arrived. Pure, so the rule is tested
/// on its own.
fn completion_step(state: Completion, finished: bool, flushed: bool, synced: bool, resume_gen: i64) -> (Completion, Option<Ask>, bool) {
    match (finished, state) {
        (false, _) => (Completion::NotFinished, None, false),
        (true, Completion::NotFinished) => (Completion::Flushing, Some(Ask::Flush), false),
        (true, Completion::Flushing) if flushed => (Completion::Syncing, Some(Ask::Sync), false),
        (true, Completion::Flushing) => (Completion::Flushing, None, false),
        (true, Completion::Syncing) if synced => (Completion::Saving(resume_gen), Some(Ask::SaveResume), false),
        (true, Completion::Syncing) => (Completion::Syncing, None, false),
        (true, Completion::Saving(g)) => (Completion::Saving(g), None, resume_gen > g),
    }
}

/// How long a step of the completion gate is waited for before it is asked
/// for again, and how often it is asked for in all. A flush waits behind every
/// write already queued, on a slow disk minutes of them.
const STEP_PATIENCE: Duration = Duration::from_secs(60);
const STEP_ASKS: u32 = 5;
/// How long the system may take to force the files to the disk: it is working
/// all that time, or it is wedged (a share that went away).
const SYNC_PATIENCE: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overdue {
    Wait,
    Again(Ask),
    GiveUp,
}

/// What to do about a step that has been waited for this long since it was
/// last asked for, having been asked for this often (F06). Pure.
fn overdue(state: Completion, waited: Duration, asked: u32) -> Overdue {
    let again = match state {
        Completion::NotFinished => return Overdue::Wait,
        // Its thread cannot be asked twice: a second one would wait behind it.
        Completion::Syncing => return if waited < SYNC_PATIENCE { Overdue::Wait } else { Overdue::GiveUp },
        Completion::Flushing => Ask::Flush,
        Completion::Saving(_) => Ask::SaveResume,
    };
    match () {
        _ if waited < STEP_PATIENCE => Overdue::Wait,
        _ if asked < STEP_ASKS => Overdue::Again(again),
        _ => Overdue::GiveUp,
    }
}

/// The last round of [`sync_files`] that ended, and what it found.
#[derive(Debug, Default)]
struct Synced {
    round: u64,
    /// A chosen file is not there, or the disk refused to keep one.
    failed: Option<String>,
    /// A file could not be opened to force it to the disk: its bytes were
    /// verified and handed to the system, and no more can be said.
    unconfirmed: Option<String>,
}

type SyncDone = Arc<Mutex<Synced>>;

/// Force a finished torrent's files from the system's cache to the disk
/// (FlushFileBuffers), off the caller's thread, then record round `round` as
/// done, with what it found. `files`: each one's path, and whether it must be
/// there (the user chose it and it has bytes). One that was never chosen and
/// is not there is skipped. One that cannot be opened or forced is tried again
/// a few times: a torrent does not hang short of complete over a sync, and
/// what could not be done is said.
fn sync_files(files: Vec<(PathBuf, bool)>, round: u64, done: SyncDone) {
    std::thread::spawn(move || {
        let (mut failed, mut unconfirmed) = (None, 0usize);
        for (f, needed) in &files {
            for attempt in 0.. {
                let opened = std::fs::OpenOptions::new().write(true).open(f);
                let (e, forced) = match opened.map(|h| h.sync_all()) {
                    Ok(Ok(())) => break,
                    Ok(Err(e)) => (e, true),
                    Err(e) => (e, false),
                };
                let gone = !forced && e.kind() == std::io::ErrorKind::NotFound;
                if gone && !needed {
                    break;
                }
                if attempt >= 4 {
                    tracing::warn!(error = %e, "a finished torrent's file could not be forced to the disk");
                    if gone {
                        failed.get_or_insert_with(|| "a file of it was verified and is not there any more; resume it to check and download it again".to_string());
                    } else if forced {
                        failed.get_or_insert_with(|| format!("the disk did not keep a file of it: {e}; resume it to check and finish it"));
                    } else {
                        unconfirmed += 1;
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        let mut done = done.lock().unwrap_or_else(|p| p.into_inner());
        if round > done.round {
            let unconfirmed = (unconfirmed > 0).then(|| format!("{unconfirmed} of its files could not be confirmed as written to the disk: another program may have them open"));
            *done = Synced { round, failed, unconfirmed };
        }
    });
}

/// The phase the Core sees.
fn phase_of(error: bool, paused: bool, checking: bool, finished: bool, complete: bool) -> TorrentPhase {
    if error {
        TorrentPhase::Error
    } else if paused {
        TorrentPhase::Paused
    } else if checking {
        TorrentPhase::Checking
    } else if complete {
        TorrentPhase::Complete
    } else if finished {
        // Every piece verified; its last writes and resume data are being
        // made safe. Not "downloading": nothing is missing.
        TorrentPhase::Checking
    } else {
        TorrentPhase::Downloading
    }
}

/// Where the engine keeps its scratch state, under the Core's state folder.
pub fn engine_state_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("torrent")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The listening port is one that 0.0.0.0 and [::] can both take. Off
    /// Windows that needs the IPv6 probe to be IPv6-only: a plain `[::]`
    /// beside `0.0.0.0` never binds there, and no port was ever "free".
    #[test]
    fn a_port_is_free_on_both_families_only_while_nobody_listens_on_it() {
        let port = free_dual_stack_port();
        assert_ne!(port, 0, "no port free on 0.0.0.0 and [::] together");
        assert!(port_free(port));
        let held = std::net::TcpListener::bind(("0.0.0.0", port)).unwrap();
        assert!(!port_free(port), "held on IPv4");
        drop(held);
        let held = std::net::TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, port)).unwrap();
        assert!(!port_free(port), "held on IPv6");
        drop(held);
        assert!(!port_free(0));
    }

    /// libtorrent needs its port for UDP as well (uTP, the DHT): where it
    /// cannot have it, it opens no listener at all.
    #[test]
    fn a_port_is_free_only_where_udp_can_have_it_too() {
        let port = free_dual_stack_port();
        assert_ne!(port, 0);
        let held = std::net::UdpSocket::bind(("0.0.0.0", port)).unwrap();
        assert!(!port_free(port), "held on IPv4");
        drop(held);
        let held = std::net::UdpSocket::bind((std::net::Ipv6Addr::UNSPECIFIED, port)).unwrap();
        assert!(!port_free(port), "held on IPv6");
        drop(held);
        assert!(port_free(port));
    }

    /// Windows keeps UDP ports in blocks of a hundred, several side by side,
    /// and hands out TCP ports one after the other: the next ones are no
    /// better than the first.
    #[test]
    fn a_port_is_found_outside_the_block_it_was_looked_for_in() {
        let block = |first: u16| (first..first + 120).map(|p| std::net::UdpSocket::bind(("0.0.0.0", p)).ok()).collect::<Option<Vec<_>>>();
        let (first, held) = (50_100..65_000).step_by(120).find_map(|p| block(p).map(|h| (p, h))).expect("120 UDP ports in a row");
        let got = free_port_from(first);
        assert!(got != 0 && !(first..first + 120).contains(&got), "{got}, with {first} and the 119 after it taken");
        drop(held);
        assert!(port_free(got));
    }

    #[test]
    fn a_search_finding_is_offered_again_until_its_listener_records_it() {
        use std::cell::Cell;
        let found = MetadataSearch { peers_connected: 1, peers_known: 1 };
        let (busy, offers) = (Cell::new(true), Cell::new(0));
        let mut listener = |_: MetadataSearch| {
            offers.set(offers.get() + 1);
            !busy.get()
        };
        let mut told = MetadataSearch::default();
        offer_search(&mut told, found, &mut listener);
        assert_eq!((offers.get(), told), (1, MetadataSearch::default()), "busy: not recorded, not told");
        busy.set(false);
        offer_search(&mut told, found, &mut listener);
        assert_eq!((offers.get(), told), (2, found), "offered again, recorded, told");
        offer_search(&mut told, found, &mut listener);
        assert_eq!(offers.get(), 2, "nothing new: not offered");
    }

    fn peer(remote: &str, outgoing: bool, web_seed: bool) -> voltget_torrent_lt::LtPeer {
        voltget_torrent_lt::LtPeer {
            remote: remote.parse().ok(),
            local: None,
            downloaded: 0,
            uploaded: 0,
            download_bps: 0,
            upload_bps: 0,
            seed: true,
            utp: false,
            rc4: false,
            plaintext_encrypted: false,
            on_parole: false,
            snubbed: false,
            outgoing,
            web_seed,
            source: 0,
            progress_ppm: 0,
            hashfails: 0,
            client: String::new(),
        }
    }

    #[test]
    fn a_search_hands_on_the_peers_it_was_given_and_dialled_only() {
        let a: SocketAddr = "10.0.0.1:6881".parse().unwrap();
        let b: SocketAddr = "10.0.0.2:6881".parse().unwrap();
        let reached = [
            peer("10.0.0.2:6881", true, false),
            // Dialled in from a port it does not listen on.
            peer("10.0.0.3:51000", false, false),
            peer("10.0.0.4:80", true, true),
            // Named by the link and reached: once.
            peer("10.0.0.1:6881", true, false),
        ];
        assert_eq!(search_peers(&[a], &reached, &[]), vec![a, b]);
        // Its peer list too: a peer it was connected to but no longer is.
        let c: SocketAddr = "10.0.0.5:6881".parse().unwrap();
        assert_eq!(search_peers(&[a], &reached, &[b, c]), vec![a, b, c]);
        assert_eq!(search_peers(&[], &[], &[c]), vec![c]);
        let many: Vec<SocketAddr> = (0..300u16).map(|i| SocketAddr::from(([10, 1, (i / 256) as u8, (i % 256) as u8], 6881))).collect();
        assert_eq!(search_peers(&many, &[], &[]).len(), FOUND_PEERS, "bounded");
        assert_eq!(search_peers(&[], &[], &many).len(), FOUND_PEERS, "bounded");
    }

    #[test]
    fn a_peer_keeps_the_payload_rates_libtorrent_measured() {
        // RC2 issue 10B: the rates were read from libtorrent and dropped here.
        let mut p = peer("10.0.0.7:6881", true, false);
        p.downloaded = 9_000;
        p.uploaded = 1_000;
        p.download_bps = 123_456;
        p.upload_bps = 7_890;
        let s = peer_snapshot(p.clone(), false).expect("a peer with an address");
        assert_eq!((s.download_bps, s.upload_bps), (123_456, 7_890));
        assert_eq!((s.downloaded_bytes, s.uploaded_bytes), (9_000, 1_000), "the totals are not the rates");
        assert_eq!(s.connection.as_deref(), Some("tcp"));
        assert_eq!(peer_snapshot(p.clone(), true).unwrap().connection.as_deref(), Some("socks"));
        // A peer measured standing still is a measured 0.
        p.download_bps = 0;
        assert_eq!(peer_snapshot(p, false).unwrap().download_bps, 0);
        // No remote address: not a peer to list.
        assert_eq!(peer_snapshot(peer("not an address", true, false), false), None);
    }

    #[test]
    fn the_peer_list_is_read_from_resume_data() {
        let mut d = b"d5:peers12:".to_vec();
        d.extend_from_slice(&[10, 0, 0, 1, 0x1a, 0xe1, 10, 0, 0, 2, 0x1a, 0xe2]);
        d.extend_from_slice(b"6:peers618:");
        d.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0x1a, 0xe1]);
        d.push(b'e');
        let got = resume_peers(&d);
        assert_eq!(
            got,
            vec!["10.0.0.1:6881".parse().unwrap(), "10.0.0.2:6882".parse().unwrap(), "[2001:db8::1]:6881".parse::<SocketAddr>().unwrap()]
        );
        assert!(resume_peers(b"not bencode").is_empty());
        assert!(resume_peers(b"d4:infod4:name1:xee").is_empty(), "no list, no peers");
    }

    #[test]
    fn what_a_tracker_says_is_shown_as_one_line_of_plain_bounded_text() {
        // Control characters become spaces, direction overrides and other
        // deceptive characters go, runs of spaces become one.
        let said = "bad\u{1b}[31m\u{7}\u{202e}tracker\r\n\tsays\u{200b} hi";
        assert_eq!(tracker_message(said).as_deref(), Some("bad [31m tracker says hi"));
        // Bounded.
        let long = "word ".repeat(1000);
        assert_eq!(tracker_message(&long).unwrap().chars().count(), TRACKER_MESSAGE_CHARS);
        // Addresses reduced before anything is cut: a secret in one is gone
        // even when it sits past the limit.
        let secret = format!("{} see https://user:hunter2@t.example/announce/0123secret", "x".repeat(190));
        let shown = tracker_message(&secret).unwrap();
        assert!(!shown.contains("hunter2") && !shown.contains("0123secret") && !shown.contains("user"), "{shown}");
        assert!(tracker_message(" \u{202e}\r\n ").is_none(), "nothing left: no message");
    }

    #[test]
    fn a_private_torrent_is_handed_no_peer_by_its_search() {
        let a: SocketAddr = "10.0.0.1:6881".parse().unwrap();
        assert!(handed_on(vec![a], true).is_empty());
        assert_eq!(handed_on(vec![a], false), vec![a]);
    }

    #[test]
    fn a_search_s_peers_are_taken_once_by_their_own_torrent_while_fresh() {
        let t = Instant::now();
        let a: SocketAddr = "10.0.0.1:6881".parse().unwrap();
        let b: SocketAddr = "10.0.0.2:6881".parse().unwrap();
        let mut f = FoundPeers::default();
        f.keep("aa", vec![a], t);
        assert!(f.take("bb", t).is_empty(), "another torrent's");
        assert_eq!(f.take("aa", t), vec![a]);
        assert!(f.take("aa", t).is_empty(), "taken once");
        // A later search replaces an earlier one.
        f.keep("aa", vec![a], t);
        f.keep("aa", vec![b], t);
        assert_eq!(f.take("aa", t), vec![b]);
        // Too old: nothing.
        f.keep("aa", vec![a], t);
        assert!(f.take("aa", t + FOUND_FOR + Duration::from_secs(1)).is_empty());
        // Bounded: the oldest search is let go.
        for i in 0..=FOUND_SEARCHES {
            f.keep(&format!("k{i}"), vec![a], t);
        }
        assert!(f.take("k0", t).is_empty(), "the oldest went");
        assert_eq!(f.take(&format!("k{FOUND_SEARCHES}"), t), vec![a]);
        assert_eq!(f.searches.len(), FOUND_SEARCHES - 1);
    }

    #[test]
    fn the_routers_latest_answer_per_way_of_asking_is_kept() {
        let mut m = PortMapping { requested: true, ..Default::default() };
        m.apply(&LtEvent::PortMapError { transport: 1, message: "no router found".into() });
        assert_eq!(m.upnp, Some(MapResult::Failed("no router found".into())));
        assert_eq!(m.natpmp, None, "NAT-PMP has not answered");
        m.apply(&LtEvent::PortMapped { transport: 0, external_port: 51413 });
        m.apply(&LtEvent::PortMapped { transport: 1, external_port: 51413 });
        assert_eq!((m.upnp.clone(), m.natpmp.clone()), (Some(MapResult::Mapped(51413)), Some(MapResult::Mapped(51413))));
        m.apply(&LtEvent::Checked(LtId(1)));
        assert!(m.requested, "other events change nothing");
    }

    #[test]
    fn complete_only_after_the_flush_the_sync_and_the_resume_data_that_follow_it() {
        // Finished: a flush is asked for, nothing is complete yet.
        let (s, ask, done) = completion_step(Completion::NotFinished, true, false, true, 5);
        assert_eq!((s, ask, done), (Completion::Flushing, Some(Ask::Flush), false));
        // Still flushing: nothing more is asked, still not complete — however
        // many readings come (an earlier round's sync counts for nothing).
        for _ in 0..3 {
            assert_eq!(completion_step(s, true, false, true, 5), (Completion::Flushing, None, false));
        }
        // Flushed: the files are forced to the disk; not complete yet.
        let (s, ask, done) = completion_step(s, true, true, false, 5);
        assert_eq!((s, ask, done), (Completion::Syncing, Some(Ask::Sync), false));
        for _ in 0..3 {
            assert_eq!(completion_step(s, true, true, false, 5), (Completion::Syncing, None, false));
        }
        // Synced: fresh resume data is asked for; not complete yet.
        let (s, ask, done) = completion_step(s, true, true, true, 5);
        assert_eq!((s, ask, done), (Completion::Saving(5), Some(Ask::SaveResume), false));
        // Resume data from before the request does not count.
        assert_eq!(completion_step(s, true, true, true, 5), (Completion::Saving(5), None, false));
        // Newer resume data: complete.
        assert_eq!(completion_step(s, true, true, true, 6), (Completion::Saving(5), None, true));
        // Unfinished again (a file damaged, a priority raised): back to the start.
        assert_eq!(completion_step(Completion::Saving(5), false, true, true, 9), (Completion::NotFinished, None, false));
        assert_eq!(completion_step(Completion::Syncing, false, true, true, 9), (Completion::NotFinished, None, false));
    }

    #[test]
    fn a_step_that_never_answers_is_asked_for_again_and_then_given_up() {
        let long = STEP_PATIENCE + Duration::from_secs(1);
        assert_eq!(overdue(Completion::NotFinished, long * 1000, 99), Overdue::Wait);
        for (state, ask) in [(Completion::Flushing, Ask::Flush), (Completion::Saving(3), Ask::SaveResume)] {
            assert_eq!(overdue(state, STEP_PATIENCE / 2, 1), Overdue::Wait);
            for asked in 1..STEP_ASKS {
                assert_eq!(overdue(state, long, asked), Overdue::Again(ask));
            }
            assert_eq!(overdue(state, STEP_PATIENCE / 2, STEP_ASKS), Overdue::Wait, "the last one has its time too");
            assert_eq!(overdue(state, long, STEP_ASKS), Overdue::GiveUp);
        }
        // The sync is one piece of work on its own thread: never doubled.
        assert_eq!(overdue(Completion::Syncing, long, 1), Overdue::Wait);
        assert_eq!(overdue(Completion::Syncing, SYNC_PATIENCE, 1), Overdue::GiveUp);
    }

    #[test]
    fn a_finished_torrents_files_are_forced_to_the_disk_and_the_round_recorded() {
        let dir = std::env::temp_dir().join(format!("voltget-sync-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.bin");
        std::fs::write(&file, b"verified").unwrap();
        let done = SyncDone::default();
        let round = |n: u64| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while done.lock().unwrap().round < n {
                assert!(Instant::now() < deadline, "the sync never finished");
                std::thread::sleep(Duration::from_millis(10));
            }
            let d = done.lock().unwrap();
            (d.failed.clone(), d.unconfirmed.clone())
        };
        // A file never created (an unchosen one) does not hold the round up.
        sync_files(vec![(file.clone(), true), (dir.join("never-created.bin"), false)], 3, done.clone());
        assert_eq!(round(3), (None, None));
        // A late, earlier round can never lower it.
        sync_files(vec![(file.clone(), true)], 1, done.clone());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(done.lock().unwrap().round, 3);
        // A chosen one that is not there is said: it is not passed over (F06).
        sync_files(vec![(file.clone(), true), (dir.join("gone.bin"), true)], 4, done.clone());
        let (failed, unconfirmed) = round(4);
        assert!(failed.is_some_and(|f| f.contains("not there")) && unconfirmed.is_none());
        // One that cannot be opened to be forced (here: a folder) ends the
        // round too, and is said, without calling the data lost.
        sync_files(vec![(file, true), (dir.clone(), true)], 5, done.clone());
        let (failed, unconfirmed) = round(5);
        assert!(failed.is_none() && unconfirmed.is_some_and(|u| u.starts_with("1 of")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_finished_torrent_still_being_made_safe_reads_as_checking_never_as_complete_or_downloading() {
        assert_eq!(phase_of(false, false, false, true, false), TorrentPhase::Checking);
        assert_eq!(phase_of(false, false, false, true, true), TorrentPhase::Complete);
        assert_eq!(phase_of(false, false, false, false, false), TorrentPhase::Downloading);
        assert_eq!(phase_of(true, false, false, true, true), TorrentPhase::Error);
        assert_eq!(phase_of(false, true, false, true, true), TorrentPhase::Paused);
    }

    #[test]
    fn two_sessions_never_get_more_than_the_cap_together() {
        for (cap, a, b) in [(400_000u64, 1u64, 1u64), (400_000, 3, 1), (10_000, 2, 9), (100_000, 7, 9)] {
            let (x, y) = split_cap(cap, a, b);
            assert!(x.unwrap() + y.unwrap() <= cap, "{cap} {a} {b}: {x:?}+{y:?}");
        }
        assert_eq!(split_cap(400_000, 3, 1), (Some(300_000), Some(100_000)), "in proportion to what runs");
        assert_eq!(split_cap(10_000, 1, 0).0, Some(10_000), "an idle session gives the other everything");
        assert_eq!(split_cap(10_000, 0, 2).1, Some(10_000));
    }

    #[test]
    fn a_proxy_address_is_read_with_its_account() {
        let p = socks5_of("socks5://us%40er:p%3Ass@127.0.0.1:1080").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("127.0.0.1", 1080));
        assert_eq!(p.username.as_deref(), Some("us@er"));
        assert_eq!(p.password.as_deref(), Some("p:ss"));
        assert!(!format!("{p:?}").contains("p:ss"), "never the password in a log");
        assert!(!format!("{p:?}").contains("us@er"), "nor the account name");
        assert!(socks5_of("http://127.0.0.1:1080").is_err());
    }

    // Audit run 3, F27 (voltget-torrent:engine:multi-file-path-divergence-unchecked).
    // Written to fail on b5c3e438 and pass once fixed.
    fn named(files: &[(&[&str], bool)], single_file: bool) -> TorrentInfo {
        TorrentInfo {
            info_hash: InfoHash::V1([1; 20]),
            info_hash_v2: None,
            name: "pack".into(),
            files: files.iter().map(|(p, pad)| crate::input::TorrentFile { path: p.iter().map(|c| c.to_string()).collect(), length: 10, pad: *pad }).collect(),
            total_bytes: 10,
            piece_length: 16384,
            trackers: Vec::new(),
            single_file,
            private: false,
            web_seeds: Vec::new(),
        }
    }

    fn engine_files(paths: &[(&str, bool)]) -> Vec<voltget_torrent_lt::LtFile> {
        paths.iter().map(|(p, pad)| voltget_torrent_lt::LtFile { path: p.to_string(), size: 10, pad: *pad }).collect()
    }

    #[test]
    fn a_file_of_several_the_engine_reads_under_another_name_is_found() {
        let cut = format!("{}.exe", "A".repeat(236));
        let shown = format!("{cut}{}", "B".repeat(15));
        // The audit's example: libtorrent cut the second file's name short.
        let info = named(&[(&["a.bin"], false), (&[shown.as_str()], false)], false);
        let written = format!("pack/{cut}");
        assert_eq!(engine_name_mismatch(&info, &engine_files(&[("pack/a.bin", false), (written.as_str(), false)]), &[]), Some(1));
        // A folder read differently, a file renamed out of another's way, a
        // file libtorrent put somewhere else altogether.
        let info = named(&[(&["sub", "a.bin"], false), (&["b.exe"], false)], false);
        assert_eq!(engine_name_mismatch(&info, &engine_files(&[("pack/su_b/a.bin", false), ("pack/b.exe", false)]), &[]), Some(0));
        assert_eq!(engine_name_mismatch(&info, &engine_files(&[("pack/sub/a.bin", false), ("pack/b.1.exe", false)]), &[]), Some(1));
        assert_eq!(engine_name_mismatch(&info, &engine_files(&[("pack/sub/a.bin", false), ("pack/deeper/b.exe", false)]), &[]), Some(1));
        assert_eq!(engine_name_mismatch(&info, &engine_files(&[("pack/sub/a.bin", false), ("B.exe", false)]), &[]), Some(1), "case counts");
    }

    #[test]
    fn files_the_engine_reads_as_voltget_does_are_not_a_mismatch() {
        // Under the torrent's folder, whatever libtorrent made of its name
        // (the folder is flattened away), padding wherever it put it.
        let info = named(&[(&["sub", "a.bin"], false), (&[".pad", "10"], true), (&["الموسم 1", "حلقة.mkv"], false)], false);
        let theirs = engine_files(&[("p_ack/sub/a.bin", false), (".pad/10", true), ("p_ack/الموسم 1/حلقة.mkv", false)]);
        assert_eq!(engine_name_mismatch(&info, &theirs, &[]), None);
        // A file the user renamed has the user's name on disk, not the torrent's.
        let other = engine_files(&[("p_ack/sub/a.bin", false), (".pad/10", true), ("p_ack/x/y.mkv", false)]);
        assert_eq!(engine_name_mismatch(&info, &other, &[]), Some(2));
        assert_eq!(engine_name_mismatch(&info, &other, &[(2, vec!["mine.mkv".to_string()])]), None);
        // A single file: its own name, with no folder (as before, SEC-08).
        let one = named(&[(&["a.bin"], false)], true);
        assert_eq!(engine_name_mismatch(&one, &engine_files(&[("a.bin", false)]), &[]), None);
        assert_eq!(engine_name_mismatch(&one, &engine_files(&[("a_.bin", false)]), &[]), Some(0));
        assert_eq!(engine_name_mismatch(&one, &engine_files(&[("pack/a.bin", false)]), &[]), Some(0), "a single file has no folder");
        assert_eq!(engine_name_mismatch(&one, &engine_files(&[("a_.bin", false)]), &[(0, vec!["mine.bin".to_string()])]), None);
    }

    #[test]
    fn chosen_files_are_normal_and_the_rest_and_padding_skipped() {
        let f = |pad: bool| crate::TorrentFile { path: vec!["x".into()], length: 1, pad };
        let info = TorrentInfo {
            info_hash: InfoHash::V1([1; 20]),
            info_hash_v2: None,
            name: "n".into(),
            files: vec![f(false), f(true), f(false), f(false)],
            total_bytes: 3,
            piece_length: 16384,
            trackers: vec![],
            single_file: false,
            private: false,
            web_seeds: vec![],
        };
        assert_eq!(priorities(&info, None), vec![4, 0, 4, 4]);
        assert_eq!(priorities(&info, Some(&[2])), vec![0, 0, 4, 0]);
        assert_eq!(disk_paths(Path::new("out"), &info).len(), 3, "padding is never on disk");
    }

    #[test]
    fn a_piece_map_counts_every_piece_once_in_order() {
        use PieceState::*;
        let states: Vec<(PieceState, i32)> =
            [(Verified, 2), (Verified, 2), (Downloading, 1), (Missing, 3), (Unavailable, 0), (Skipped, 0), (Skipped, 5)].to_vec();
        let m = PieceMap::of(&states, 3);
        assert_eq!(m.pieces, 7);
        assert_eq!(m.cells.len(), 3);
        // Pieces 0-2, 3-4, 5-6 (p * 3 / 7).
        assert_eq!(m.cells[0], PieceCell { verified: 2, downloading: 1, ..Default::default() });
        assert_eq!(m.cells[1], PieceCell { missing: 1, unavailable: 1, ..Default::default() });
        assert_eq!(m.cells[2], PieceCell { skipped: 2, ..Default::default() });
        assert_eq!(m.totals, PieceCell { verified: 2, downloading: 1, missing: 1, unavailable: 1, skipped: 2 });
        assert_eq!((m.availability_min, m.availability_mean_x100), (Some(0), Some(133)), "over the three still missing");
        // More cells than pieces: one each; never more than 1024.
        assert_eq!(PieceMap::of(&states, 100).cells.len(), 7);
        assert_eq!(PieceMap::of(&vec![(Verified, 1); 5000], 5000).cells.len(), 1024);
        let full = PieceMap::of(&vec![(Verified, 1); 5000], 5000);
        assert_eq!(full.cells.iter().map(|c| c.verified).sum::<u32>(), 5000);
        assert_eq!((full.availability_min, full.availability_mean_x100), (None, None), "nothing missing");
        assert_eq!(PieceMap::of(&[], 10).cells.len(), 0);
    }

    #[test]
    fn the_sessions_together_hold_exactly_the_count() {
        assert_eq!(split_count(40, 1, 0, 2), (38, 2));
        assert_eq!(split_count(40, 0, 3, 2), (2, 38));
        assert_eq!(split_count(40, 1, 1, 2), (20, 20));
        assert_eq!(split_count(40, 3, 1, 2), (30, 10));
        assert_eq!(split_count(40, 1, 99, 2), (2, 38), "never below the floor");
        assert_eq!(split_count(3, 1, 1, 2), (2, 2), "raised to twice the floor");
        assert_eq!(split_count(6, 1, 2, 1), (2, 4));
    }

    #[test]
    fn the_engine_config_never_prints_the_proxy_password() {
        let c = TorrentEngineConfig { socks5_proxy: Some("socks5://u:secret@127.0.0.1:1080".into()), ..Default::default() };
        let s = standard_config(&c).unwrap();
        assert!(!format!("{s:?}").contains("secret"));
        assert!(!format!("{c:?}").contains("secret"), "TD-13: the config's own Debug neither");
        assert!(!format!("{:?}", s.settings()).contains("secret"), "nor the settings handed to libtorrent");
    }
}
