// SPDX-License-Identifier: AGPL-3.0-only
//! IPv6, proven in software over `::1` (Torrent program S12 row 8; prep
//! 13-ipv6-dual-stack V6-02..06). Incoming over `::1` is V6-01
//! (`local_swarm.rs`). A real IPv6 path (a public swarm, a Multi-WAN adapter
//! with IPv6) is not on this machine: EXTERNAL, never claimed from loopback.
//! V6-04 (the DHT over IPv6) is EXTERNAL too: libtorrent starts no DHT node
//! on a loopback or link-local listen socket, so `::1` cannot carry it.

use std::net::{Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voltget_testserver::{TcpRelay, TestProxy, TestProxyKind};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentPhase};
use voltget_torrent::ipfilter::IpFilter;
use voltget_torrent::testing::make_single_file_torrent;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("voltget-ipv6-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(43).wrapping_add(seed)).collect()
}

const V6: Ipv6Addr = Ipv6Addr::LOCALHOST;

fn config(state: &Path) -> TorrentEngineConfig {
    TorrentEngineConfig { state_dir: state.to_path_buf(), dht: false, local_discovery: false, disable_trackers: true, local_test_swarm: true, ..Default::default() }
}

async fn until_complete(e: &TorrentEngine, id: TorrentHandleId, within: Duration) {
    let deadline = Instant::now() + within;
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "never complete: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A VoltGet engine seeding a fresh torrent, capped; (torrent, content, the
/// seed, its port).
async fn seed(dir: &Path, len: usize, cap: Option<u64>) -> (Bytes, Vec<u8>, TorrentEngine, u16) {
    let content = body(3, len);
    let made = make_single_file_torrent(&dir.join("seed"), "v6.bin", &content).await.unwrap();
    let s = TorrentEngine::start(config(&dir.join("seed-state"))).await.unwrap();
    let id = s.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: made.data_dir.clone(), upload_limit_bps: cap, ..Default::default() }).await.unwrap();
    until_complete(&s, id, Duration::from_secs(30)).await;
    let port = s.listen_addr().unwrap().port();
    (made.bytes, content, s, port)
}

/// V6-02: outgoing to a peer on `::1`: exact, and the peer was seen there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_on_ipv6_is_dialled_and_the_torrent_arrives() {
    let dir = scratch("out");
    let (torrent, content, seeder, port) = seed(&dir.0, 1024 * 1024 + 3, Some(256 * 1024)).await;
    let e = TorrentEngine::start(TorrentEngineConfig { initial_peers: vec![SocketAddr::from((V6, port))], ..config(&dir.0.join("leech")) }).await.unwrap();
    let id = e.add(AddSpec { torrent_bytes: torrent, output_dir: dir.0.join("out"), ..Default::default() }).await.unwrap();
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "never complete: {:?}", e.snapshot(id));
        for p in e.peers(id).await {
            if !seen.contains(&p.address) {
                seen.push(p.address);
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(seen.iter().any(|a| a.parse::<SocketAddr>().is_ok_and(|a| a.ip() == V6)), "reached over ::1: {seen:?}");
    assert!(std::fs::read(dir.0.join("out").join("v6.bin")).unwrap() == content);
    e.shutdown().await;
    seeder.shutdown().await;
}

/// S15, the cause of the test above stalling now and then: libtorrent 2.1.2
/// loads Windows' adapter-list API on first use and says it is loaded before it
/// is, so a session listing its adapters while another session loads it gets an
/// IPv4-only list — no IPv6 listen socket, and the seed above was unreachable
/// on `::1` (its peer waited out the test with 0 connected). The shim loads the
/// API once, before any session exists: no session in this process may start
/// before that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_session_starts_after_the_adapter_list_api_is_loaded() {
    let dir = scratch("apis");
    let (a, b) = tokio::join!(TorrentEngine::start(config(&dir.0.join("a"))), TorrentEngine::start(config(&dir.0.join("b"))));
    let (a, b) = (a.unwrap(), b.unwrap());
    let (started, early) = voltget_torrent_lt::session_starts();
    assert!(started >= 2, "sessions started: {started}");
    assert_eq!(early, 0, "{early} of {started} sessions started before the adapter-list API was loaded");
    a.shutdown().await;
    b.shutdown().await;
}

/// An HTTP tracker on `[::1]` naming `peers6` (compact, 18 bytes each).
async fn http_tracker(peers: Vec<SocketAddr>) -> (String, Arc<AtomicU64>) {
    let listener = tokio::net::TcpListener::bind(SocketAddr::from((V6, 0))).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut compact = Vec::new();
    for p in &peers {
        let SocketAddr::V6(p) = p else { panic!("IPv6") };
        compact.extend_from_slice(&p.ip().octets());
        compact.extend_from_slice(&p.port().to_be_bytes());
    }
    let mut answer = format!("d8:intervali30e6:peers6{}:", compact.len()).into_bytes();
    answer.extend_from_slice(&compact);
    answer.push(b'e');
    let announces = Arc::new(AtomicU64::new(0));
    let count = announces.clone();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let (answer, count) = (answer.clone(), count.clone());
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = conn.read(&mut buf).await.unwrap_or(0);
                if String::from_utf8_lossy(&buf[..n]).starts_with("GET /announce") {
                    count.fetch_add(1, Ordering::Relaxed);
                }
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
                let _ = conn.write_all(head.as_bytes()).await;
                let _ = conn.write_all(&answer).await;
            });
        }
    });
    (format!("http://[::1]:{port}/announce"), announces)
}

/// A UDP tracker (BEP 15) on `[::1]`: over IPv6 its peers are 18 bytes each.
async fn udp_tracker(peers: Vec<SocketAddr>) -> (String, Arc<AtomicU64>) {
    let socket = tokio::net::UdpSocket::bind(SocketAddr::from((V6, 0))).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let announces = Arc::new(AtomicU64::new(0));
    let count = announces.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            if n < 16 {
                continue;
            }
            let action = u32::from_be_bytes(buf[8..12].try_into().unwrap());
            let txn = &buf[12..16];
            let mut out = Vec::new();
            match action {
                0 => {
                    out.extend_from_slice(&0u32.to_be_bytes());
                    out.extend_from_slice(txn);
                    out.extend_from_slice(&0x0123_4567_89ab_cdefu64.to_be_bytes());
                }
                1 if n >= 98 => {
                    count.fetch_add(1, Ordering::Relaxed);
                    out.extend_from_slice(&1u32.to_be_bytes());
                    out.extend_from_slice(txn);
                    out.extend_from_slice(&30u32.to_be_bytes());
                    out.extend_from_slice(&0u32.to_be_bytes());
                    out.extend_from_slice(&(peers.len() as u32).to_be_bytes());
                    for p in &peers {
                        let SocketAddr::V6(p) = p else { continue };
                        out.extend_from_slice(&p.ip().octets());
                        out.extend_from_slice(&p.port().to_be_bytes());
                    }
                }
                _ => continue,
            }
            let _ = socket.send_to(&out, from).await;
        }
    });
    (format!("udp://[::1]:{port}"), announces)
}

/// V6-03: a tracker on `[::1]` (HTTP, then UDP) is announced to and its IPv6
/// peers are dialled: the only way to the seed here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trackers_on_ipv6_are_announced_to_and_their_ipv6_peers_used() {
    let dir = scratch("trackers");
    let (torrent, content, seeder, port) = seed(&dir.0, 300_007, None).await;
    let peer = SocketAddr::from((V6, port));
    for (kind, (url, announces)) in [("http", http_tracker(vec![peer]).await), ("udp", udp_tracker(vec![peer]).await)] {
        let e = TorrentEngine::start(TorrentEngineConfig { disable_trackers: false, ..config(&dir.0.join(format!("leech-{kind}"))) }).await.unwrap();
        let out = dir.0.join(format!("out-{kind}"));
        let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: out.clone(), trackers: vec![url.clone()], replace_trackers: true, ..Default::default() }).await.unwrap();
        until_complete(&e, id, Duration::from_secs(60)).await;
        assert!(announces.load(Ordering::Relaxed) > 0, "{kind}: announced to {url}");
        assert!(std::fs::read(out.join("v6.bin")).unwrap() == content, "{kind}");
        e.shutdown().await;
    }
    seeder.shutdown().await;
}

/// V6-05: an IPv6 range in the IP filter: a peer on `::1` is never connected
/// to (out) nor accepted (in); the same seed on IPv4 is used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ipv6_range_in_the_ip_filter_blocks_ipv6_peers_both_ways() {
    let dir = scratch("filter");
    let (torrent, content, seeder, port) = seed(&dir.0, 400_009, None).await;
    let over_v6 = TcpRelay::start_on(SocketAddr::from((V6, 0)), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let over_v4 = TcpRelay::start_on("127.0.0.2:0".parse().unwrap(), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let e = TorrentEngine::start(TorrentEngineConfig {
        initial_peers: vec![over_v6.addr, over_v4.addr],
        ip_filter: Arc::new(IpFilter::parse("::1/128\n").ranges),
        ..config(&dir.0.join("leech"))
    })
    .await
    .unwrap();
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), ..Default::default() }).await.unwrap();
    until_complete(&e, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(dir.0.join("out").join("v6.bin")).unwrap() == content);
    assert!(over_v6.connections().is_empty(), "the blocked IPv6 peer was dialled");
    assert!(!over_v4.connections().is_empty(), "the IPv4 one was used");
    // In: a handshake from ::1 is never answered; from 127.0.0.1 it is.
    let lport = e.listen_addr().unwrap().port();
    let info = voltget_torrent::TorrentInfo::from_bytes(&torrent).unwrap();
    let voltget_torrent::InfoHash::V1(hash) = info.info_hash else { panic!("v1") };
    let answered = |from: SocketAddr| async move {
        let mut s = tokio::net::TcpStream::connect(from).await.ok()?;
        let mut hs = vec![19u8];
        hs.extend_from_slice(b"BitTorrent protocol");
        hs.extend_from_slice(&[0u8; 8]);
        hs.extend_from_slice(&hash);
        hs.extend_from_slice(b"-VG0000-ipv6filter00");
        s.write_all(&hs).await.ok()?;
        let mut got = [0u8; 68];
        match tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut got)).await {
            Ok(Ok(_)) => Some(got[28..48] == hash),
            _ => Some(false),
        }
    };
    assert_eq!(answered(SocketAddr::from((V6, lport))).await, Some(false), "a blocked IPv6 peer was accepted");
    assert_eq!(answered(SocketAddr::from(([127, 0, 0, 1], lport))).await, Some(true), "the control: IPv4 is answered");
    e.shutdown().await;
    seeder.shutdown().await;
}

/// A-01: all of IPv6 blocked over the user's own filter (a VPN that carries
/// IPv4 alone), while a torrent runs from a peer on `::1`: the connection is
/// closed and none is made again, whatever becomes of the user's filter
/// meanwhile. Lifted, the peer serves again, and the user's filter has been in
/// force all along.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ipv6_blocked_while_a_torrent_runs_leaves_the_users_own_filter_alone() {
    let dir = scratch("block-live");
    let (torrent, content, seeder, port) = seed(&dir.0, 3 * 1024 * 1024 + 5, Some(256 * 1024)).await;
    let over_v6 = TcpRelay::start_on(SocketAddr::from((V6, 0)), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let over_v4 = TcpRelay::start_on("127.0.0.2:0".parse().unwrap(), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    // The user blocks every IPv4 address there is here: `::1` alone is left.
    let users = |list: &str| Arc::new(IpFilter::parse(list).ranges);
    let e = TorrentEngine::start(TorrentEngineConfig {
        initial_peers: vec![over_v6.addr, over_v4.addr],
        ip_filter: users("127.0.0.0/8\n"),
        ..config(&dir.0.join("leech"))
    })
    .await
    .unwrap();
    let spec = || AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), ..Default::default() };
    let id = e.add(spec()).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).unwrap().downloaded_bytes < 300_000 {
        assert!(Instant::now() < deadline, "never got going over ::1: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    e.set_ipv6_blocked(true).unwrap();
    assert!(e.ipv6_blocked());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !e.peers(id).await.is_empty() {
        assert!(Instant::now() < deadline, "the IPv6 connection stayed open");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // Another list from the user does not lift it, and is what is counted.
    e.set_ip_filter(users("127.0.0.0/8\n203.0.113.7\n")).unwrap();
    assert_eq!(e.ip_filter_ranges(), 2, "the user's own ranges");
    // Anything already in flight lands; then nothing more.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let held = e.snapshot(id).unwrap().downloaded_bytes;
    let dialled = over_v6.connections().len();
    // Its peers are offered to it again: still none over IPv6.
    e.add(spec()).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(e.snapshot(id).unwrap().downloaded_bytes, held, "bytes kept coming over IPv6");
    assert_eq!(over_v6.connections().len(), dialled, "an IPv6 peer was dialled again");

    e.set_ipv6_blocked(false).unwrap();
    assert!(!e.ipv6_blocked());
    // The filter is changed on the session's own thread, before what is
    // asked of it next.
    e.add(spec()).await.unwrap();
    until_complete(&e, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(dir.0.join("out").join("v6.bin")).unwrap() == content);
    assert!(over_v4.connections().is_empty(), "an address the user blocked was reached");
    e.shutdown().await;
    seeder.shutdown().await;
}

/// A-01: the same from an engine's first moment, and lifted while it runs. A
/// torrent that has IPv4 peers finishes over them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_engine_started_with_ipv6_blocked_dials_no_ipv6_peer() {
    let dir = scratch("block-start");
    let (torrent, content, seeder, port) = seed(&dir.0, 400_009, None).await;
    let over_v6 = TcpRelay::start_on(SocketAddr::from((V6, 0)), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let over_v4 = TcpRelay::start_on("127.0.0.2:0".parse().unwrap(), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let start = |tag: &str, block_ipv6: bool, peers: Vec<SocketAddr>| TorrentEngine::start(TorrentEngineConfig { initial_peers: peers, block_ipv6, ..config(&dir.0.join(tag)) });
    let e = start("leech", true, vec![over_v6.addr, over_v4.addr]).await.unwrap();
    assert!(e.ipv6_blocked());
    assert_eq!(e.ip_filter_ranges(), 0, "the user set no filter");
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), ..Default::default() }).await.unwrap();
    until_complete(&e, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(dir.0.join("out").join("v6.bin")).unwrap() == content);
    assert!(over_v6.connections().is_empty(), "an IPv6 peer was dialled");
    assert!(!over_v4.connections().is_empty());
    e.shutdown().await;
    // The control: not blocked, the same IPv6 peer is reached.
    let c = start("control", false, vec![over_v6.addr]).await.unwrap();
    let id = c.add(AddSpec { torrent_bytes: torrent, output_dir: dir.0.join("out-control"), ..Default::default() }).await.unwrap();
    until_complete(&c, id, Duration::from_secs(60)).await;
    assert!(!over_v6.connections().is_empty());
    c.shutdown().await;
    seeder.shutdown().await;
}

/// A-01: through a SOCKS5 proxy every peer is reached by the proxy, over
/// whichever family: nothing is blocked for a VPN's sake.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_a_proxy_ipv6_is_never_blocked() {
    let dir = scratch("block-proxy");
    let e = TorrentEngine::start(TorrentEngineConfig { socks5_proxy: Some("socks5://127.0.0.1:9".into()), block_ipv6: true, ..config(&dir.0.join("leech")) }).await.unwrap();
    assert!(!e.ipv6_blocked());
    e.set_ipv6_blocked(true).unwrap();
    assert!(!e.ipv6_blocked());
    e.shutdown().await;
}

/// V6-06: through the SOCKS5 proxy, an IPv6 peer is reached through it (an
/// IPv6 address in the CONNECT), never directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_the_proxy_an_ipv6_peer_is_reached_only_through_it() {
    let dir = scratch("proxy");
    let (torrent, content, seeder, port) = seed(&dir.0, 300_011, None).await;
    let relay = TcpRelay::start_on(SocketAddr::from((V6, 0)), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let e = TorrentEngine::start(TorrentEngineConfig {
        initial_peers: vec![relay.addr],
        socks5_proxy: Some(format!("socks5://127.0.0.1:{}", proxy.port())),
        ..config(&dir.0.join("leech"))
    })
    .await
    .unwrap();
    let id = e.add(AddSpec { torrent_bytes: torrent, output_dir: dir.0.join("out"), ..Default::default() }).await.unwrap();
    until_complete(&e, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(dir.0.join("out").join("v6.bin")).unwrap() == content);
    let targets = proxy.stats.targets.lock().unwrap().clone();
    let named = targets.iter().filter(|t| t.as_str() == format!("[::1]:{}", relay.addr.port())).count();
    assert!(named > 0, "the IPv6 peer was asked of the proxy: {targets:?}");
    assert_eq!(relay.connections().len(), named, "every connection to it came through the proxy: {targets:?}");
    e.shutdown().await;
    seeder.shutdown().await;
}
