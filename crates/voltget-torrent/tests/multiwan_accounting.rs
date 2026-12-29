// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent Multi-WAN, deep (Torrent program S14; prep 04 §3 and §4), on
//! loopback (evidence class LOOPBACK: 127.0.0.2 and 127.0.0.3 stand in for
//! two adapters; a real two-path run is PHYSICAL-MW, owner-run).
//!
//! * MA-01: per adapter, exactly the verified bytes it carried: the sum over
//!   adapters is the network-verified total is the file's size; every adapter
//!   named is one of the torrent's (by its local address, never a peer's).
//! * MA-02: a source that lies: its damaged blocks are charged as failed to
//!   the adapter they came over, never as downloaded; the file is exact.
//! * DC-01: the discovery contract: the Multi-WAN session runs no DHT, local
//!   discovery, port mapping or uTP, and this process has no socket on the
//!   torrent's adapters but its TCP listeners and their connections.
//! * MS-01: Multi-WAN seeding: a finished Multi-WAN torrent seeds to a peer
//!   that reaches one of its adapters, from that adapter.
//! * TOR-D4: a Multi-WAN torrent added beside another narrows the adapters
//!   their shared session uses, at once, and never widens them.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_testserver::TcpRelay;
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentPhase, TorrentSnapshot};
use voltget_torrent::testing::make_single_file_torrent;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-mwacct-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

fn ip(last: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(127, 0, 0, last))
}

const WANS: [u8; 2] = [2, 3];

async fn engine(state: &Path, peers: Vec<SocketAddr>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: peers,
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn until_phase(e: &TorrentEngine, id: TorrentHandleId, phase: TorrentPhase, within: Duration) -> TorrentSnapshot {
    let deadline = Instant::now() + within;
    loop {
        if let Some(s) = e.snapshot(id) {
            if s.phase == phase {
                return s;
            }
        }
        assert!(Instant::now() < deadline, "never {phase:?}: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A seeding engine on 127.0.0.1, capped; (torrent, content, seed, port).
async fn seed(dir: &Path, len: usize, upload_bps: u64) -> (Bytes, Vec<u8>, TorrentEngine, u16) {
    let content = body(len);
    let made = make_single_file_torrent(&dir.join("seed"), "mw.bin", &content).await.unwrap();
    let s = engine(&dir.join("seed-state"), Vec::new()).await;
    let id = s.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: made.data_dir.clone(), upload_limit_bps: Some(upload_bps), ..Default::default() }).await.unwrap();
    until_phase(&s, id, TorrentPhase::Complete, Duration::from_secs(30)).await;
    let port = s.listen_addr().unwrap().port();
    (made.bytes, content, s, port)
}

/// A seeder that speaks only the plain protocol (no encryption), behind a
/// relay on `at` that damages every block it carries back: the corrupting
/// relay can only damage a plain stream.
async fn plain_liar(torrent: &Bytes, data: &Path, at: IpAddr, upload_bps: u64) -> (voltget_torrent_lt::LtSession, TcpRelay) {
    use voltget_torrent_lt::{LtAdd, LtConfig, LtSession, Setting};
    let lt = LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from(([127, 0, 0, 1], 0))],
        outgoing: vec![IpAddr::from([127, 0, 0, 1])],
        multiple_connections_per_ip: true,
        upload_bps: Some(upload_bps),
        extra: vec![Setting::Int("out_enc_policy", 2), Setting::Int("in_enc_policy", 2)],
        ..Default::default()
    })
    .unwrap();
    let id = lt.add(LtAdd { torrent: Some(torrent), save_path: Some(data), ..Default::default() }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !lt.status(id).is_some_and(|st| st.seeding) {
        assert!(Instant::now() < deadline, "the liar's seed never checked its file");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // libtorrent opens its listen socket on its own thread after the session starts.
    let port = loop {
        if let Some(port) = lt.listen_port() {
            break port;
        }
        assert!(Instant::now() < deadline, "the liar's session never listened");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let relay = TcpRelay::start_corrupting_on(SocketAddr::new(at, 0), SocketAddr::from(([127, 0, 0, 1], port)), None).await.unwrap();
    (lt, relay)
}

/// Its snapshot once complete and the per-adapter numbers settled (the last
/// pieces' verdicts reach the adapters with the next peer list).
async fn settled(e: &TorrentEngine, id: TorrentHandleId, size: u64) -> TorrentSnapshot {
    until_phase(e, id, TorrentPhase::Complete, Duration::from_secs(120)).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let s = e.snapshot(id).unwrap();
        let sum: u64 = s.adapters.iter().map(|a| a.verified).sum();
        if sum >= size || Instant::now() > deadline {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn eligible(s: &TorrentSnapshot) -> BTreeSet<IpAddr> {
    s.adapters.iter().map(|a| a.local).collect()
}

/// One test at a time: some read every port this process listens on, and on
/// Linux another test's session may be given the same port number on its own
/// address by chance.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// MA-01.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_adapter_is_credited_exactly_the_verified_bytes_it_carried() {
    let _one = ONE.lock().await;
    let dir = scratch("exact");
    let len = 6 * 1024 * 1024 + 12_345;
    let (torrent, content, seeder, port) = seed(&dir.0, len, 768 * 1024).await;
    // Three more seeders of the same files: four peer ids (libtorrent keeps one
    // connection per peer id), one relay each, so the leecher's connections
    // alternate over both adapters.
    let mut more = Vec::new();
    let mut ports = vec![port];
    for k in 2..=4 {
        let other = engine(&dir.0.join(format!("seed{k}-state")), Vec::new()).await;
        let oid = other
            .add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("seed"), upload_limit_bps: Some(768 * 1024), ..Default::default() })
            .await
            .unwrap();
        until_phase(&other, oid, TorrentPhase::Complete, Duration::from_secs(30)).await;
        ports.push(other.listen_addr().unwrap().port());
        more.push(other);
    }
    let mut relays = Vec::new();
    for (h, p) in [10u8, 11, 12, 13].into_iter().zip(ports) {
        relays.push(TcpRelay::start_on(SocketAddr::new(ip(h), 0), SocketAddr::from(([127, 0, 0, 1], p))).await.unwrap());
    }
    let e = engine(&dir.0.join("leech-state"), relays.iter().map(|r| r.addr).collect()).await;
    let id = e
        .add(AddSpec { torrent_bytes: torrent, output_dir: dir.0.join("out"), multi_wan: Some(WANS.iter().map(|w| ip(*w)).collect()), ..Default::default() })
        .await
        .unwrap();
    let s = settled(&e, id, len as u64).await;
    assert!(std::fs::read(dir.0.join("out").join("mw.bin")).unwrap() == content, "byte-exact");
    let per: u64 = s.adapters.iter().map(|a| a.verified).sum();
    assert_eq!(per, len as u64, "the adapters' verified bytes add up to the file: {:?}", s.adapters);
    assert_eq!(s.network_verified_bytes, len as u64, "verified from the network: the file, once");
    assert_eq!(s.failed_bytes, 0);
    let named = eligible(&s);
    assert!(named.iter().all(|a| WANS.iter().any(|w| ip(*w) == *a)), "only the torrent's adapters, by local address: {named:?}");
    // Which adapters carry is the Core's Multi-WAN driver's plan (not run
    // here); that both carry and are credited exactly is proven at the Core
    // (torrent_multiwan: MR-01, MR-02). Here: exact, and only by local adapter.
    // What each adapter was credited never exceeds what came back over it.
    for a in &s.adapters {
        let back: u64 = relays.iter().flat_map(|r| r.connections()).filter(|c| c.source == a.local).map(|c| c.bytes_back).sum();
        let direct = back == 0;
        assert!(direct || a.verified <= back, "{:?} credited {} but only {} came back over it", a.local, a.verified, back);
    }
    e.shutdown().await;
    for other in &more {
        other.shutdown().await;
    }
    seeder.shutdown().await;
}

/// MA-03: connections libtorrent opens and drops (two relays to each of two
/// seeders: duplicate connections to one peer id) are listed while still being
/// made and close with blocks still awaiting their piece's verdict. Every
/// verified byte is credited once, to one of the torrent's adapters: never to a
/// connection's unknown address, never lost with the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connections_dropped_mid_piece_are_credited_to_their_adapter_once() {
    let _one = ONE.lock().await;
    let dir = scratch("dropped");
    let len = 6 * 1024 * 1024 + 12_345;
    let (torrent, content, seeder, port) = seed(&dir.0, len, 768 * 1024).await;
    let other = engine(&dir.0.join("seed2-state"), Vec::new()).await;
    let oid = other
        .add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("seed"), upload_limit_bps: Some(768 * 1024), ..Default::default() })
        .await
        .unwrap();
    until_phase(&other, oid, TorrentPhase::Complete, Duration::from_secs(30)).await;
    let port2 = other.listen_addr().unwrap().port();
    let mut relays = Vec::new();
    for (h, p) in [(10u8, port), (11, port), (12, port2), (13, port2)] {
        relays.push(TcpRelay::start_on(SocketAddr::new(ip(h), 0), SocketAddr::from(([127, 0, 0, 1], p))).await.unwrap());
    }
    let e = engine(&dir.0.join("leech-state"), relays.iter().map(|r| r.addr).collect()).await;
    let id = e
        .add(AddSpec { torrent_bytes: torrent, output_dir: dir.0.join("out"), multi_wan: Some(WANS.iter().map(|w| ip(*w)).collect()), ..Default::default() })
        .await
        .unwrap();
    let s = settled(&e, id, len as u64).await;
    assert!(std::fs::read(dir.0.join("out").join("mw.bin")).unwrap() == content, "byte-exact");
    let per: u64 = s.adapters.iter().map(|a| a.verified).sum();
    assert_eq!(per, len as u64, "every verified byte credited to an adapter, once: {:?}", s.adapters);
    assert!(s.adapters.iter().filter(|a| a.verified > 0 || a.failed > 0).all(|a| WANS.iter().any(|w| ip(*w) == a.local)), "only the torrent's adapters: {:?}", s.adapters);
    e.shutdown().await;
    other.shutdown().await;
    seeder.shutdown().await;
}

/// MA-04: a connection that brought part of a piece closes; the piece is
/// finished by another peer seconds later (after several one-second peer
/// lists). The closed connection's blocks are credited to its adapter at the
/// verdict, never dropped with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_connections_blocks_are_credited_at_their_pieces_verdict() {
    let _one = ONE.lock().await;
    use voltget_torrent::create::{create_torrent, CreateOptions, CreateProgress, TorrentFormat};
    let dir = scratch("closed");
    let len = 6 * 1024 * 1024 + 4_321;
    let content = body(len);
    let data = dir.0.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("f.bin"), &content).unwrap();
    let torrent = create_torrent(
        CreateOptions { source: data.join("f.bin"), format: TorrentFormat::V1, piece_size: Some(4 * 1024 * 1024), ..Default::default() },
        std::sync::Arc::new(CreateProgress::default()),
    )
    .await
    .unwrap()
    .bytes;
    let seeder_of = |name: &'static str| {
        let (dir, torrent, data) = (dir.0.clone(), torrent.clone(), data.clone());
        async move {
            let s = engine(&dir.join(name), Vec::new()).await;
            let sid = s.add(AddSpec { torrent_bytes: torrent, output_dir: data, ..Default::default() }).await.unwrap();
            until_phase(&s, sid, TorrentPhase::Complete, Duration::from_secs(30)).await;
            let port = s.listen_addr().unwrap().port();
            (s, port)
        }
    };
    let (slow, slow_port) = seeder_of("slow-state").await;
    let (fast, fast_port) = seeder_of("fast-state").await;
    let to_slow = TcpRelay::start_on(SocketAddr::new(ip(10), 0), SocketAddr::from(([127, 0, 0, 1], slow_port))).await.unwrap();
    let to_fast = TcpRelay::start_on(SocketAddr::new(ip(11), 0), SocketAddr::from(([127, 0, 0, 1], fast_port))).await.unwrap();
    // The slow path carries nothing until the fast connection is gone.
    to_slow.silence(Duration::from_secs(3600));
    let e = engine(&dir.0.join("leech-state"), vec![to_slow.addr, to_fast.addr]).await;
    let id = e
        .add(AddSpec { torrent_bytes: torrent, output_dir: dir.0.join("out"), multi_wan: Some(WANS.iter().map(|w| ip(*w)).collect()), ..Default::default() })
        .await
        .unwrap();
    // The fast connection brings part of the first 4 MiB piece (counted at
    // the relay, as it happens), then is held and closed.
    let carried = |r: &TcpRelay| r.connections().iter().map(|c| c.bytes_back).sum::<u64>();
    let deadline = Instant::now() + Duration::from_secs(30);
    while carried(&to_fast) < 512 * 1024 {
        assert!(Instant::now() < deadline, "the fast peer never sent: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    to_fast.silence(Duration::from_secs(3600));
    assert!(carried(&to_fast) < 4 * 1024 * 1024, "the fast peer brought a whole piece before it was held");
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(to_fast);
    fast.shutdown().await;
    // Several one-second peer lists later, the slow path finishes the pieces.
    tokio::time::sleep(Duration::from_secs(3)).await;
    to_slow.silence(Duration::ZERO);
    let s = settled(&e, id, len as u64).await;
    assert!(std::fs::read(dir.0.join("out").join("f.bin")).unwrap() == content, "byte-exact");
    let per: u64 = s.adapters.iter().map(|a| a.verified).sum();
    assert_eq!(per, len as u64, "the closed connection's blocks credited too: {:?}", s.adapters);
    assert!(s.adapters.iter().filter(|a| a.verified > 0).all(|a| WANS.iter().any(|w| ip(*w) == a.local)), "{:?}", s.adapters);
    e.shutdown().await;
    slow.shutdown().await;
}

/// MA-02.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lying_sources_blocks_are_charged_as_failed_never_as_downloaded() {
    let _one = ONE.lock().await;
    let dir = scratch("liar");
    let len = 2 * 1024 * 1024 + 7_777;
    let (torrent, content, seeder, port) = seed(&dir.0, len, 512 * 1024).await;
    let target = SocketAddr::from(([127, 0, 0, 1], port));
    // The liar on an address of its own: libtorrent bans a source by its
    // address, and must not ban the honest ones with it.
    let (_liar_seed, liar) = plain_liar(&torrent, &dir.0.join("seed"), ip(20), 512 * 1024).await;
    let honest = [TcpRelay::start_on(SocketAddr::new(ip(10), 0), target).await.unwrap(), TcpRelay::start_on(SocketAddr::new(ip(11), 0), target).await.unwrap()];
    let mut peers = vec![liar.addr];
    peers.extend(honest.iter().map(|r| r.addr));
    let e = engine(&dir.0.join("leech-state"), peers).await;
    let id = e
        .add(AddSpec { torrent_bytes: torrent, output_dir: dir.0.join("out"), multi_wan: Some(WANS.iter().map(|w| ip(*w)).collect()), ..Default::default() })
        .await
        .unwrap();
    let s = settled(&e, id, len as u64).await;
    assert!(std::fs::read(dir.0.join("out").join("mw.bin")).unwrap() == content, "byte-exact despite the liar");
    assert!(liar.corrupted() > 0, "the liar sent damaged blocks");
    assert!(s.failed_bytes > 0, "damaged pieces failed their check: {s:?}");
    let failed: u64 = s.adapters.iter().map(|a| a.failed).sum();
    let verified: u64 = s.adapters.iter().map(|a| a.verified).sum();
    assert_eq!(failed, s.failed_bytes, "every failed byte charged to an adapter, as failed: {:?}", s.adapters);
    assert_eq!(verified, len as u64, "verified: the file, once; nothing failed counted: {:?}", s.adapters);
    assert_eq!(s.network_verified_bytes, len as u64);
    assert!(eligible(&s).iter().all(|a| WANS.iter().any(|w| ip(*w) == *a)), "{:?}", s.adapters);
    e.shutdown().await;
    seeder.shutdown().await;
}

/// This process's sockets as the kernel lists them: (protocol, local, state),
/// in `netstat`'s words ("LISTENING", "ESTABLISHED").
///
/// `/proc/net/*` names no owner, only the socket's inode; this process's own
/// are the `socket:[inode]` links under `/proc/self/fd`.
#[cfg(target_os = "linux")]
fn sockets() -> Vec<(String, SocketAddr, String)> {
    let mine: BTreeSet<String> = std::fs::read_dir("/proc/self/fd")
        .expect("/proc/self/fd")
        .flatten()
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .filter_map(|l| l.to_str()?.strip_prefix("socket:[")?.strip_suffix(']').map(str::to_owned))
        .collect();
    // An address as the tables print it: 32-bit words in host order, then the port.
    let addr = |s: &str| -> Option<SocketAddr> {
        let (a, port) = s.split_once(':')?;
        let port = u16::from_str_radix(port, 16).ok()?;
        let mut bytes = Vec::new();
        for k in (0..a.len()).step_by(8) {
            bytes.extend(u32::from_str_radix(a.get(k..k + 8)?, 16).ok()?.to_ne_bytes());
        }
        let at: IpAddr = match bytes.len() {
            4 => <[u8; 4]>::try_from(bytes).ok()?.into(),
            16 => <[u8; 16]>::try_from(bytes).ok()?.into(),
            _ => return None,
        };
        Some(SocketAddr::new(at, port))
    };
    let mut out = Vec::new();
    for (table, protocol) in [("tcp", "TCP"), ("tcp6", "TCP"), ("udp", "UDP"), ("udp6", "UDP")] {
        let Ok(text) = std::fs::read_to_string(format!("/proc/net/{table}")) else { continue };
        for l in text.lines().skip(1) {
            // sl, local, remote, state, queues, timer, retransmits, uid, timeout, inode, ...
            let f: Vec<&str> = l.split_whitespace().collect();
            let (Some(local), Some(st), Some(inode)) = (f.get(1).and_then(|s| addr(s)), f.get(3), f.get(9)) else { continue };
            if !mine.contains(*inode) {
                continue;
            }
            let state = match (protocol, *st) {
                ("TCP", "0A") => "LISTENING",
                ("TCP", "01") => "ESTABLISHED",
                ("TCP", _) => "OTHER",
                _ => "",
            };
            out.push((protocol.to_string(), local, state.to_string()));
        }
    }
    out
}

/// This process's sockets as `netstat` lists them: (protocol, local, state).
#[cfg(not(target_os = "linux"))]
fn sockets() -> Vec<(String, SocketAddr, String)> {
    let out = std::process::Command::new("netstat").args(["-ano"]).output().expect("netstat");
    let pid = std::process::id().to_string();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            match f.as_slice() {
                [p, local, _, state, owner] if *p == "TCP" && *owner == pid => Some((p.to_string(), local.parse().ok()?, state.to_string())),
                [p, local, _, owner] if *p == "UDP" && *owner == pid => Some((p.to_string(), local.parse().ok()?, String::new())),
                _ => None,
            }
        })
        .collect()
}

/// DC-01.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_multi_wan_session_finds_peers_only_as_its_contract_says() {
    let _one = ONE.lock().await;
    let dir = scratch("contract");
    let len = 4 * 1024 * 1024 + 1_234;
    let (torrent, _content, seeder, port) = seed(&dir.0, len, 512 * 1024).await;
    let relay = TcpRelay::start_on(SocketAddr::new(ip(10), 0), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let e = engine(&dir.0.join("leech-state"), vec![relay.addr]).await;
    let id = e
        .add(AddSpec { torrent_bytes: torrent, output_dir: dir.0.join("out"), multi_wan: Some(WANS.iter().map(|w| ip(*w)).collect()), ..Default::default() })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).map_or(0, |s| s.downloaded_bytes) == 0 {
        assert!(Instant::now() < deadline, "never started: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // What libtorrent holds for the Multi-WAN session (not what was asked).
    for off in ["enable_dht", "enable_lsd", "enable_upnp", "enable_natpmp", "enable_outgoing_utp", "enable_incoming_utp"] {
        assert_eq!(e.session_setting(true, off), Some(0), "{off} is off in the Multi-WAN session");
    }
    let mw_port = e.multi_wan_listen_port().expect("the Multi-WAN session listens");
    // This process's sockets while it downloads: on the torrent's adapters,
    // only TCP (its listeners and its connections); the Multi-WAN port is
    // listened on those adapters' addresses and nowhere else.
    let mine = sockets();
    let on_wans: Vec<_> = mine.iter().filter(|(_, a, _)| WANS.iter().any(|w| ip(*w) == a.ip())).collect();
    // UDP only as a listener's pair (libtorrent's, for UDP tracker announces
    // from each listen socket); uTP, DHT and discovery are off (read back above).
    let tcp_listeners: BTreeSet<SocketAddr> = mine.iter().filter(|(p, _, st)| p == "TCP" && st == "LISTENING").map(|(_, a, _)| *a).collect();
    assert!(on_wans.iter().all(|(p, a, _)| p == "TCP" || tcp_listeners.contains(a)), "UDP on the Multi-WAN adapters other than a listener's pair: {on_wans:?}");
    // Its listeners: one on each of its adapters (libtorrent gives each listen
    // socket its own port when none is fixed), the reported port among them,
    // and none of their ports listened on anywhere else.
    let mw: Vec<SocketAddr> = mine.iter().filter(|(p, a, st)| p == "TCP" && st == "LISTENING" && WANS.iter().any(|w| ip(*w) == a.ip())).map(|(_, a, _)| *a).collect();
    let on: BTreeSet<IpAddr> = mw.iter().map(|a| a.ip()).collect();
    assert_eq!(on, WANS.iter().map(|w| ip(*w)).collect(), "the Multi-WAN session listens on each of its adapters: {mine:?}");
    assert!(mw.iter().any(|a| a.port() == mw_port), "the reported port is one of them: {mw:?} {mw_port}");
    let ports: BTreeSet<u16> = mw.iter().map(|a| a.port()).collect();
    let off: Vec<_> = mine.iter().filter(|(_, a, st)| st == "LISTENING" && ports.contains(&a.port()) && !WANS.iter().any(|w| ip(*w) == a.ip())).collect();
    assert!(off.is_empty(), "a Multi-WAN port listened on off its adapters: {off:?} in {mine:?}");
    assert!(mine.iter().filter(|(p, a, _)| p == "UDP" && a.port() == mw_port).all(|(_, a, _)| WANS.iter().any(|w| ip(*w) == a.ip())), "UDP at the Multi-WAN port off its adapters: {mine:?}");
    // Its connections leave from its adapters only (relay side).
    assert!(relay.connections().iter().all(|c| WANS.iter().any(|w| ip(*w) == c.source)), "{:?}", relay.connections());
    e.shutdown().await;
    seeder.shutdown().await;
}

/// MS-01.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_multi_wan_torrent_seeds_from_its_adapters() {
    let _one = ONE.lock().await;
    let dir = scratch("seed");
    let len = 1024 * 1024 + 99;
    let (torrent, content, seeder, port) = seed(&dir.0, len, 4 * 1024 * 1024).await;
    let relay = TcpRelay::start_on(SocketAddr::new(ip(10), 0), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let e = engine(&dir.0.join("mw-state"), vec![relay.addr]).await;
    let id = e
        .add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), multi_wan: Some(WANS.iter().map(|w| ip(*w)).collect()), ..Default::default() })
        .await
        .unwrap();
    until_phase(&e, id, TorrentPhase::Complete, Duration::from_secs(60)).await;
    seeder.shutdown().await;
    drop(relay);
    // A finished torrent stays live and seeds on the same handle; a peer that
    // reaches its first adapter gets the whole torrent from it.
    assert_eq!(e.snapshot(id).map(|s| s.phase), Some(TorrentPhase::Complete));
    let mw_port = e.multi_wan_listen_port().expect("listening");
    let to_mw = TcpRelay::start_on(SocketAddr::new(ip(30), 0), SocketAddr::new(ip(WANS[0]), mw_port)).await.unwrap();
    let leech = engine(&dir.0.join("leech-state"), vec![to_mw.addr]).await;
    let lid = leech.add(AddSpec { torrent_bytes: torrent, output_dir: dir.0.join("got"), ..Default::default() }).await.unwrap();
    until_phase(&leech, lid, TorrentPhase::Complete, Duration::from_secs(60)).await;
    assert!(std::fs::read(dir.0.join("got").join("mw.bin")).unwrap() == content, "seeded byte-exact");
    // The count arrives with libtorrent's next status update.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut up = e.snapshot(id).unwrap().uploaded_bytes;
    while up < len as u64 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
        up = e.snapshot(id).unwrap().uploaded_bytes;
    }
    assert!(up >= len as u64, "its upload count follows: {up}");
    // Nothing of it listens or connects off its adapters.
    let off: Vec<_> = sockets().into_iter().filter(|(_, a, _)| a.port() == mw_port && !WANS.iter().any(|w| ip(*w) == a.ip())).collect();
    assert!(off.is_empty(), "the Multi-WAN port off its adapters: {off:?}");
    leech.shutdown().await;
    e.shutdown().await;
}

/// The port this process listens on at `at`: only the Multi-WAN session binds
/// the adapters' own addresses (each listen socket may have its own port).
fn port_on(at: IpAddr) -> u16 {
    sockets().into_iter().find(|(p, a, s)| p == "TCP" && s == "LISTENING" && a.ip() == at).map(|(_, a, _)| a.port()).expect("listening")
}

/// Wait until this process listens on `at` (any port), or no longer does.
async fn listening_on(at: IpAddr, want: bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let has = sockets().iter().any(|(p, a, s)| p == "TCP" && s == "LISTENING" && a.ip() == at);
        if has == want {
            return;
        }
        assert!(Instant::now() < deadline, "listening on {at} never became {want}: {:?}", sockets());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// MS-02 (Program 06, PM-10 with a controlled peer): a seeding Multi-WAN
/// torrent follows its adapters as they go and come back. With one taken
/// away nothing of it stays on that adapter, and a peer reaching the other
/// is served byte-exact; back, it listens and seeds there again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seeding_multi_wan_torrent_follows_its_adapters_as_they_go_and_return() {
    let _one = ONE.lock().await;
    let dir = scratch("seed-loss");
    let len = 1024 * 1024 + 77;
    let (torrent, content, seeder, port) = seed(&dir.0, len, 4 * 1024 * 1024).await;
    let relay = TcpRelay::start_on(SocketAddr::new(ip(10), 0), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    // Adapters of its own: its checks read every socket of this process, and
    // the other tests here run beside it on WANS. On theirs, a sibling's own
    // session listening on 127.0.0.2 read as "the adapter taken away still in
    // use" (Program 07 RC gate: 3 of 3 failures two at a time, 3 of 3 passes
    // alone and with these addresses).
    const OWN: [u8; 2] = [40, 41];
    let e = engine(&dir.0.join("mw-state"), vec![relay.addr]).await;
    let id = e
        .add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), multi_wan: Some(OWN.iter().map(|w| ip(*w)).collect()), ..Default::default() })
        .await
        .unwrap();
    until_phase(&e, id, TorrentPhase::Complete, Duration::from_secs(60)).await;
    seeder.shutdown().await;
    drop(relay);
    let (a, b) = (ip(OWN[0]), ip(OWN[1]));
    listening_on(a, true).await;

    // A goes away while it seeds: nothing of it stays on A.
    e.set_multi_wan_adapters(vec![b]);
    listening_on(a, false).await;
    assert!(sockets().iter().all(|(_, at, _)| at.ip() != a), "a socket left on the adapter taken away: {:?}", sockets());
    // A peer reaching B is served, byte-exact.
    let port_b = port_on(b);
    let to_b = TcpRelay::start_on(SocketAddr::new(ip(31), 0), SocketAddr::new(b, port_b)).await.unwrap();
    let leech = engine(&dir.0.join("leech-b"), vec![to_b.addr]).await;
    let lid = leech.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("got-b"), ..Default::default() }).await.unwrap();
    until_phase(&leech, lid, TorrentPhase::Complete, Duration::from_secs(60)).await;
    assert!(std::fs::read(dir.0.join("got-b").join("mw.bin")).unwrap() == content, "seeded over B byte-exact");
    assert!(sockets().iter().all(|(_, at, _)| at.ip() != a), "it used the adapter taken away: {:?}", sockets());
    leech.shutdown().await;
    drop(to_b);

    // A comes back: it listens there again, and a peer reaching A is served.
    e.set_multi_wan_adapters(vec![a, b]);
    listening_on(a, true).await;
    let port_a = port_on(a);
    let to_a = TcpRelay::start_on(SocketAddr::new(ip(32), 0), SocketAddr::new(a, port_a)).await.unwrap();
    let leech = engine(&dir.0.join("leech-a"), vec![to_a.addr]).await;
    let lid = leech.add(AddSpec { torrent_bytes: torrent, output_dir: dir.0.join("got-a"), ..Default::default() }).await.unwrap();
    until_phase(&leech, lid, TorrentPhase::Complete, Duration::from_secs(60)).await;
    assert!(std::fs::read(dir.0.join("got-a").join("mw.bin")).unwrap() == content, "seeded over A again byte-exact");
    assert_eq!(e.snapshot(id).map(|s| s.phase), Some(TorrentPhase::Complete));
    leech.shutdown().await;
    e.shutdown().await;
}

/// TOR-D4. Multi-WAN torrents share one session, which may use only the
/// adapters every one of them allows. A torrent added beside one already
/// running narrows that set at once, and never widens it: before, the
/// session took the newcomer's adapters as they were until the Core's next
/// adapter check, so the first torrent could run over one its own policy
/// excluded. With nothing in common, the session leaves every adapter and
/// everything on it pauses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_added_beside_another_narrows_the_shared_adapters_and_never_widens_them() {
    let _one = ONE.lock().await;
    let dir = scratch("narrow");
    let content = body(256 * 1024 + 7);
    let made = |name: &'static str| {
        let (root, content) = (dir.0.join(name), content.clone());
        async move { make_single_file_torrent(&root, name, &content).await.unwrap() }
    };
    let (a, b, c) = (made("a.bin").await, made("b.bin").await, made("c.bin").await);
    // A peer to name, so Multi-WAN accepts the torrents (it has no DHT);
    // nothing listens there and nothing needs to.
    let e = engine(&dir.0.join("state"), vec![SocketAddr::from(([127, 0, 0, 1], 9))]).await;
    let add = |t: &voltget_torrent::testing::MadeTorrent, out: &str, wans: &[u8]| AddSpec {
        torrent_bytes: t.bytes.clone(),
        output_dir: dir.0.join(out),
        multi_wan: Some(wans.iter().map(|w| ip(*w)).collect()),
        ..Default::default()
    };
    e.add(add(&a, "out-a", &[2, 3])).await.unwrap();
    assert_eq!(e.multi_wan_adapters(), Some(vec![ip(2), ip(3)]));

    e.add(add(&b, "out-b", &[3, 4])).await.unwrap();
    assert_eq!(e.multi_wan_adapters(), Some(vec![ip(3)]), "only what both allow, not the newcomer's list");
    let plan = e.multi_wan_plan().expect("applied at once, not at the next tick");
    assert!(!plan.is_empty() && plan.iter().all(|(a, _)| *a == ip(3)), "connections only over .3: {plan:?}");
    assert_eq!(e.multi_wan_parked(), Some(false));

    // Nothing in common with what the others allow: no adapter at all.
    e.add(add(&c, "out-c", &[4])).await.unwrap();
    assert_eq!(e.multi_wan_adapters(), Some(Vec::new()));
    assert_eq!(e.multi_wan_plan(), Some(Vec::new()));
    assert_eq!(e.multi_wan_parked(), Some(true), "moved off every adapter");
}
