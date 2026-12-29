// SPDX-License-Identifier: AGPL-3.0-only
//! The torrent IP filter (Torrent program S11 row 7): a blocked address is
//! never connected, whichever way it was found — given, from a tracker, in a
//! magnet link, from resume data after a restart, coming in — nor is a
//! tracker or web seed on it ever asked; through a proxy and with Multi-WAN
//! alike.
//!
//! "Another host" is a loopback address other than 127.0.0.1 with a relay on
//! it in front of a seed (libtorrent listens only on addresses an adapter
//! has, so a seed itself is reached on 127.0.0.1 only). Every relay counts the
//! connections made to it, and each blocked case has a control without the
//! filter in which the same address is reached: "never connected" is never
//! true merely because nothing could connect.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voltget_testserver::{Behaviour, TcpRelay, TestOrigin, TestProxy, TestProxyKind};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentPhase};
use voltget_torrent::ipfilter::IpFilter;
use voltget_torrent::testing::make_single_file_torrent;
use voltget_torrent::MagnetLink;

const MIB: usize = 1024 * 1024;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-ipf-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(67).wrapping_add(seed)).collect()
}

fn filter(list: &str) -> Arc<Vec<voltget_torrent_lt::IpRange>> {
    Arc::new(IpFilter::parse(list).ranges)
}

fn sa(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

#[derive(Default)]
struct Config {
    peers: Vec<SocketAddr>,
    filter: Option<Arc<Vec<voltget_torrent_lt::IpRange>>>,
    trackers: bool,
    socks5: Option<String>,
}

async fn engine(state: &Path, c: Config) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: !c.trackers,
        initial_peers: c.peers,
        local_test_swarm: true,
        ip_filter: c.filter.unwrap_or_default(),
        socks5_proxy: c.socks5,
        metadata_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn until_phase(engine: &TorrentEngine, id: TorrentHandleId, phase: TorrentPhase) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.snapshot(id).map(|s| s.phase) != Some(phase) {
        assert!(Instant::now() < deadline, "never {phase:?}: {:?}", engine.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A seed (VoltGet's engine) of one torrent, on 127.0.0.1.
struct Seed {
    engine: TorrentEngine,
    port: u16,
}

async fn seed(dir: &Path, tag: &str, torrent: &Bytes, data: &Path, upload_bps: Option<u64>) -> Seed {
    let engine = engine(&dir.join(format!("{tag}-state")), Config::default()).await;
    let id = engine
        .add(AddSpec { torrent_bytes: torrent.clone(), output_dir: data.to_path_buf(), upload_limit_bps: upload_bps, ..Default::default() })
        .await
        .unwrap();
    until_phase(&engine, id, TorrentPhase::Complete).await;
    let port = engine.listen_addr().unwrap().port();
    Seed { engine, port }
}

/// "Another host": a relay on `ip` in front of the seed.
async fn host(ip: &str, s: &Seed) -> TcpRelay {
    TcpRelay::start_on(sa(&format!("{ip}:0")), sa(&format!("127.0.0.1:{}", s.port))).await.unwrap()
}

/// A one-file torrent and its data folder.
async fn made(dir: &Path, seed_byte: u8, len: usize) -> (Bytes, PathBuf, Vec<u8>) {
    let content = body(seed_byte, len);
    let m = make_single_file_torrent(&dir.join("data"), "f.bin", &content).await.unwrap();
    (m.bytes, m.data_dir, content)
}

async fn download(e: &TorrentEngine, torrent: &Bytes, out: &Path, content: &[u8]) {
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: out.to_path_buf(), ..Default::default() }).await.unwrap();
    until_phase(e, id, TorrentPhase::Complete).await;
    assert!(std::fs::read(out.join("f.bin")).unwrap() == content, "exact");
}

/// IF-01: of two hosts given, the blocked one is never connected and the
/// allowed one brings the torrent; without the filter, the same blocked host
/// is reached (the control).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_host_is_never_connected_and_an_allowed_one_brings_the_torrent() {
    let dir = scratch("given");
    let (torrent, data, content) = made(&dir.0, 1, 2 * MIB + 3).await;
    let s = seed(&dir.0, "s", &torrent, &data, Some(MIB as u64)).await;
    let blocked = host("127.0.0.2", &s).await;
    let allowed = host("127.0.0.3", &s).await;
    let peers = vec![blocked.addr, allowed.addr];
    let e = engine(&dir.0.join("leech"), Config { peers: peers.clone(), filter: Some(filter("127.0.0.2\n")), ..Default::default() }).await;
    download(&e, &torrent, &dir.0.join("out"), &content).await;
    e.shutdown().await;
    assert_eq!(blocked.connections().len(), 0, "a blocked host was connected");
    assert!(!allowed.connections().is_empty());
    // Control: no filter, a fresh engine: the same host is reached.
    let c = engine(&dir.0.join("control"), Config { peers, ..Default::default() }).await;
    download(&c, &torrent, &dir.0.join("out-control"), &content).await;
    c.shutdown().await;
    assert!(!blocked.connections().is_empty(), "control: the host is reachable");
    s.engine.shutdown().await;
}

/// IF-02: a filter changed while a torrent runs: the connection to the host
/// it now blocks is closed and nothing more comes from it; lifted, it
/// finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_filter_changed_live_closes_the_blocked_connection() {
    let dir = scratch("live");
    let (torrent, data, content) = made(&dir.0, 2, 3 * MIB + 5).await;
    let s = seed(&dir.0, "s", &torrent, &data, Some(256 * 1024)).await;
    let h = host("127.0.0.3", &s).await;
    let e = engine(&dir.0.join("leech"), Config { peers: vec![h.addr], ..Default::default() }).await;
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).unwrap().downloaded_bytes < 300_000 {
        assert!(Instant::now() < deadline, "never got going: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    e.set_ip_filter(filter("127.0.0.0/29")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !e.peers(id).await.is_empty() {
        assert!(Instant::now() < deadline, "the blocked connection stayed open");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // Anything already in flight lands; then nothing more.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let held = e.snapshot(id).unwrap().downloaded_bytes;
    let dialled = h.connections().len();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(e.snapshot(id).unwrap().downloaded_bytes, held, "bytes kept coming from a blocked host");
    assert_eq!(h.connections().len(), dialled, "a blocked host was dialled again");
    e.set_ip_filter(Arc::new(Vec::new())).unwrap();
    until_phase(&e, id, TorrentPhase::Complete).await;
    assert!(std::fs::read(dir.0.join("out").join("f.bin")).unwrap() == content);
    e.shutdown().await;
    s.engine.shutdown().await;
}

/// IF-03: coming in: a seed never serves a peer whose address it blocks, and
/// serves one it does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_address_coming_in_is_never_served() {
    use voltget_torrent_lt::{LtAdd, LtConfig, LtSession};
    let dir = scratch("incoming");
    let (torrent, data, content) = made(&dir.0, 3, MIB + 7).await;
    let s = engine(&dir.0.join("seed-state"), Config { filter: Some(filter("127.0.0.4")), ..Default::default() }).await;
    let sid = s.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: data.clone(), ..Default::default() }).await.unwrap();
    until_phase(&s, sid, TorrentPhase::Complete).await;
    let at = sa(&format!("127.0.0.1:{}", s.listen_addr().unwrap().port()));
    let leech_from = |ip: [u8; 4], out: PathBuf| {
        let lt = LtSession::start(&LtConfig {
            listen: vec![SocketAddr::from((ip, 0))],
            outgoing: vec![IpAddr::from(ip)],
            multiple_connections_per_ip: true,
            ..Default::default()
        })
        .unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let id = lt.add(LtAdd { torrent: Some(&torrent), save_path: Some(&out), peers: vec![at], ..Default::default() }).unwrap();
        (lt, id)
    };
    let (blocked, bid) = leech_from([127, 0, 0, 4], dir.0.join("blocked-out"));
    let (allowed, aid) = leech_from([127, 0, 0, 5], dir.0.join("allowed-out"));
    let deadline = Instant::now() + Duration::from_secs(30);
    while !allowed.status(aid).is_some_and(|st| st.seeding) {
        assert!(Instant::now() < deadline, "the allowed peer was never served");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(std::fs::read(dir.0.join("allowed-out").join("f.bin")).unwrap() == content);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let st = blocked.status(bid).unwrap();
    assert_eq!(st.total_wanted_done, 0, "a blocked address was served: {st:?}");
    assert!(s.peers(sid).await.iter().all(|p| !p.address.starts_with("127.0.0.4:")));
    blocked.close();
    allowed.close();
    s.shutdown().await;
}

/// A tracker on `bind` that answers every announce with `peers` (compact).
async fn tracker(bind: &str, peers: Vec<SocketAddr>) -> (String, Arc<AtomicU64>) {
    let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(AtomicU64::new(0));
    let seen = count.clone();
    let mut answer = format!("d8:intervali30e5:peers{}:", peers.len() * 6).into_bytes();
    for p in &peers {
        let SocketAddr::V4(p) = p else { panic!("IPv4 peers") };
        answer.extend_from_slice(&p.ip().octets());
        answer.extend_from_slice(&p.port().to_be_bytes());
    }
    answer.push(b'e');
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            seen.fetch_add(1, Ordering::Relaxed);
            let answer = answer.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = conn.read(&mut buf).await;
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
                let _ = conn.write_all(head.as_bytes()).await;
                let _ = conn.write_all(&answer).await;
            });
        }
    });
    (format!("http://{addr}/announce"), count)
}

/// IF-04: a tracker on a blocked address is never asked; an allowed tracker
/// that names a blocked host and an allowed one: only the allowed one is
/// connected. Control: without the filter both trackers are asked and the
/// blocked host is reached.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_tracker_is_never_asked_and_a_blocked_host_it_names_never_connected() {
    let dir = scratch("trackers");
    let (torrent, data, content) = made(&dir.0, 4, 2 * MIB + 9).await;
    let s = seed(&dir.0, "s", &torrent, &data, Some(MIB as u64)).await;
    let blocked = host("127.0.0.2", &s).await;
    let allowed = host("127.0.0.3", &s).await;
    let (blocked_url, blocked_asked) = tracker("127.0.0.6:0", vec![allowed.addr]).await;
    let (url, asked) = tracker("127.0.0.7:0", vec![blocked.addr, allowed.addr]).await;
    let run = |state: PathBuf, f: Option<Arc<Vec<voltget_torrent_lt::IpRange>>>, out: PathBuf| {
        let (torrent, content, trackers) = (torrent.clone(), content.clone(), vec![blocked_url.clone(), url.clone()]);
        async move {
            let e = engine(&state, Config { filter: f, trackers: true, ..Default::default() }).await;
            let id = e.add(AddSpec { torrent_bytes: torrent, output_dir: out.clone(), trackers, ..Default::default() }).await.unwrap();
            until_phase(&e, id, TorrentPhase::Complete).await;
            assert!(std::fs::read(out.join("f.bin")).unwrap() == content);
            e.shutdown().await;
        }
    };
    run(dir.0.join("leech"), Some(filter("127.0.0.2\n127.0.0.6\n")), dir.0.join("out")).await;
    assert!(asked.load(Ordering::Relaxed) > 0, "the allowed tracker was asked");
    assert_eq!(blocked_asked.load(Ordering::Relaxed), 0, "a tracker on a blocked address was asked");
    assert_eq!(blocked.connections().len(), 0, "a blocked host named by a tracker was connected");
    run(dir.0.join("control"), None, dir.0.join("out-control")).await;
    assert!(blocked_asked.load(Ordering::Relaxed) > 0, "control: that tracker is reachable");
    s.engine.shutdown().await;
}

/// IF-05: after a restart, a host kept in resume data (and given again) that
/// the filter now blocks is never connected — not even before a filter could
/// be set afterwards: it is in force from the session's first moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_restart_a_blocked_host_from_resume_data_is_never_connected() {
    let dir = scratch("restart");
    let (torrent, data, content) = made(&dir.0, 5, 3 * MIB + 11).await;
    let s = seed(&dir.0, "s", &torrent, &data, Some(512 * 1024)).await;
    let relay = host("127.0.0.8", &s).await;
    let state = dir.0.join("leech");
    let out = dir.0.join("out");
    {
        let e = engine(&state, Config { peers: vec![relay.addr], ..Default::default() }).await;
        let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: out.clone(), ..Default::default() }).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while e.snapshot(id).unwrap().downloaded_bytes < 500_000 {
            if Instant::now() >= deadline {
                panic!("never got going: {:?}; peers {:?}; relay {:?}", e.snapshot(id), e.peers(id).await, relay.connections());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        e.hold(id).await.unwrap();
        e.shutdown().await;
    }
    let before = relay.connections().len();
    assert!(before > 0);
    {
        let e = engine(&state, Config { peers: vec![relay.addr], filter: Some(filter("127.0.0.8")), ..Default::default() }).await;
        let _id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: out.clone(), ..Default::default() }).await.unwrap();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(relay.connections().len(), before, "a blocked host from the resume data was connected after the restart");
        e.shutdown().await;
    }
    // Control: without the filter, the same restart reaches it and finishes.
    let e = engine(&state, Config { peers: vec![relay.addr], ..Default::default() }).await;
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: out.clone(), ..Default::default() }).await.unwrap();
    until_phase(&e, id, TorrentPhase::Complete).await;
    assert!(relay.connections().len() > before);
    assert!(std::fs::read(out.join("f.bin")).unwrap() == content);
    e.shutdown().await;
    s.engine.shutdown().await;
}

/// IF-06: a magnet link naming only a blocked host (`x.pe`) finds nothing and
/// never connects to it; naming an allowed one, it gets the metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_host_in_a_magnet_link_is_never_asked_for_metadata() {
    let dir = scratch("magnet");
    let (torrent, data, _) = made(&dir.0, 6, MIB + 13).await;
    let s = seed(&dir.0, "s", &torrent, &data, None).await;
    let blocked = host("127.0.0.2", &s).await;
    let allowed = host("127.0.0.3", &s).await;
    let hash = voltget_torrent::TorrentInfo::from_bytes(&torrent).unwrap().info_hash;
    let e = engine(&dir.0.join("leech"), Config { filter: Some(filter("127.0.0.2")), ..Default::default() }).await;
    let link = |a: SocketAddr| MagnetLink::parse(&format!("magnet:?xt=urn:btih:{hash}&x.pe={a}")).unwrap();
    let r = e.resolve(&link(blocked.addr), || false).await;
    assert!(matches!(r, Err(voltget_torrent::TorrentError::MetadataTimeout)), "{:?}", r.map(|x| x.info.name));
    assert_eq!(blocked.connections().len(), 0, "a blocked host in a magnet link was connected");
    assert!(e.resolve(&link(allowed.addr), || false).await.is_ok(), "the allowed host gave the metadata");
    e.shutdown().await;
    s.engine.shutdown().await;
}

/// IF-07: a web seed on a blocked address is never asked; control: without
/// the filter it brings the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_seed_on_a_blocked_address_is_never_asked() {
    let dir = scratch("webseed");
    let (torrent, _, content) = made(&dir.0, 7, MIB + 17).await;
    let origin = TestOrigin::start_on(sa("127.0.0.9:0"), Behaviour::serving(content.clone())).await.unwrap();
    let url = origin.file_url();
    let mut t = torrent[..torrent.len() - 1].to_vec();
    t.extend_from_slice(format!("8:url-listl{}:{url}ee", url.len()).as_bytes());
    let t = Bytes::from(t);
    let e = engine(&dir.0.join("leech"), Config { filter: Some(filter("127.0.0.9")), ..Default::default() }).await;
    let id = e.add(AddSpec { torrent_bytes: t.clone(), output_dir: dir.0.join("out"), ..Default::default() }).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), 0, "a web seed on a blocked address was asked");
    assert_eq!(e.snapshot(id).unwrap().downloaded_bytes, 0);
    e.shutdown().await;
    let c = engine(&dir.0.join("control"), Config::default()).await;
    download(&c, &t, &dir.0.join("out-control"), &content).await;
    c.shutdown().await;
}

/// IF-08: through the SOCKS5 proxy, a blocked host (known by its address) is
/// never asked of the proxy; the allowed one is, and brings the torrent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_the_proxy_a_blocked_host_is_never_asked_for() {
    let dir = scratch("proxy");
    let (torrent, data, content) = made(&dir.0, 8, 2 * MIB + 19).await;
    let s = seed(&dir.0, "s", &torrent, &data, Some(MIB as u64)).await;
    let blocked = host("127.0.0.2", &s).await;
    let allowed = host("127.0.0.3", &s).await;
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let e = engine(
        &dir.0.join("leech"),
        Config { peers: vec![blocked.addr, allowed.addr], filter: Some(filter("127.0.0.2")), socks5: Some(format!("socks5://127.0.0.1:{}", proxy.port())), ..Default::default() },
    )
    .await;
    // As IF-05's: on a stall, the state that explains it (S14 chain 5 saw one:
    // 1 connected, nothing in 60 s).
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        if Instant::now() >= deadline {
            panic!(
                "never Complete: {:?}; peers {:?}; proxy tunnels {} targets {:?}; allowed relay {:?}",
                e.snapshot(id),
                e.peers(id).await,
                proxy.stats.tunnels.load(std::sync::atomic::Ordering::Relaxed),
                proxy.stats.targets.lock().unwrap(),
                allowed.connections()
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(std::fs::read(dir.0.join("out").join("f.bin")).unwrap() == content, "exact");
    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(!targets.contains(&blocked.addr.to_string()), "a blocked host was asked of the proxy: {targets:?}");
    assert!(targets.contains(&allowed.addr.to_string()), "{targets:?}");
    assert_eq!(blocked.connections().len(), 0);
    e.shutdown().await;
    s.engine.shutdown().await;
}

/// IF-09: a Multi-WAN torrent's session has the filter too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_multi_wan_session_has_the_filter_too() {
    let dir = scratch("mw");
    let (torrent, data, content) = made(&dir.0, 9, 2 * MIB + 23).await;
    let s = seed(&dir.0, "s", &torrent, &data, Some(MIB as u64)).await;
    let blocked = host("127.0.0.2", &s).await;
    let allowed = host("127.0.0.3", &s).await;
    let e = engine(&dir.0.join("leech"), Config { peers: vec![blocked.addr, allowed.addr], filter: Some(filter("127.0.0.2")), ..Default::default() }).await;
    let adapters: Vec<IpAddr> = vec!["127.0.0.4".parse().unwrap(), "127.0.0.5".parse().unwrap()];
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), multi_wan: Some(adapters), ..Default::default() }).await.unwrap();
    assert!(e.is_multi_wan(id));
    until_phase(&e, id, TorrentPhase::Complete).await;
    assert!(std::fs::read(dir.0.join("out").join("f.bin")).unwrap() == content);
    assert_eq!(blocked.connections().len(), 0, "a blocked host was connected by a Multi-WAN torrent");
    assert!(!allowed.connections().is_empty());
    e.shutdown().await;
    s.engine.shutdown().await;
}
