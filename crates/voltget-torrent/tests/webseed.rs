// SPDX-License-Identifier: AGPL-3.0-only
//! Web seeds (BEP 19): HTTP into the same verified file (Torrent program S11, WS-*).
//!
//! A web seed's bytes go through the same piece picker and the same hash
//! check as a peer's: an HTTP server that lies, stalls or sends the wrong file
//! can cost time, never integrity. Nothing a web seed sends counts twice.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_testserver::{Behaviour, TestOrigin, TestProxy, TestProxyKind};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::testing::{make_single_file_torrent, make_torrent, seed};
use voltget_torrent::TorrentInfo;

const MIB: usize = 1024 * 1024;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-webseed-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(43).wrapping_add(seed)).collect()
}

/// The torrent with `urls` as its web seeds (`url-list`, after `info` in key order).
fn with_web_seeds(torrent: &[u8], urls: &[String]) -> Bytes {
    let mut t = torrent[..torrent.len() - 1].to_vec();
    t.extend_from_slice(b"8:url-listl");
    for u in urls {
        t.extend_from_slice(format!("{}:{u}", u.len()).as_bytes());
    }
    t.extend_from_slice(b"ee");
    Bytes::from(t)
}

async fn engine(state: &Path, peers: Vec<SocketAddr>, socks5: Option<String>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: peers,
        local_test_swarm: true,
        socks5_proxy: socks5,
        ..Default::default()
    })
    .await
    .unwrap()
}

fn spec(torrent: Bytes, out: PathBuf) -> AddSpec {
    AddSpec {
        torrent_bytes: torrent,
        output_dir: out,
        only_files: None,
        paused: false,
        download_limit_bps: None,
        upload_limit_bps: None,
        trackers: Vec::new(),
        multi_wan: None,
        uploaded_before: 0,
        replace_trackers: false,
        options: Default::default(),
        renamed: Vec::new(),
        writes: Default::default(),
    }
}

async fn until_complete(engine: &TorrentEngine, id: usize, within: Duration) -> voltget_torrent::engine::TorrentSnapshot {
    let deadline = Instant::now() + within;
    loop {
        let s = engine.snapshot(id).unwrap();
        if s.phase == TorrentPhase::Complete {
            return s;
        }
        assert!(Instant::now() < deadline, "never completed: {s:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// WS-01: no peer at all; the web seed alone brings the file, verified.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_seed_alone_brings_a_verified_file() {
    let dir = scratch("alone");
    let content = body(1, 3 * MIB + 5);
    let made = make_single_file_torrent(&dir.0.join("seed"), "alone.bin", &content).await.unwrap();
    let origin = TestOrigin::start(Behaviour::serving(content.clone())).await.unwrap();
    let torrent = with_web_seeds(&made.bytes, &[origin.file_url()]);
    assert_eq!(TorrentInfo::from_bytes(&torrent).unwrap().web_seeds, vec![origin.file_url()]);
    let engine = engine(&dir.0.join("state"), Vec::new(), None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(torrent, out.clone())).await.unwrap();
    let s = until_complete(&engine, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("alone.bin")).unwrap() == content);
    assert_eq!(s.network_verified_bytes, content.len() as u64, "every byte counted once, as verified");
    assert!(origin.stats().ranged_requests.load(Ordering::Relaxed) > 0, "fetched by range");
    engine.shutdown().await;
}

/// WS-02: a web seed serving a different file of the same size. Nothing it
/// sends is kept; the peer brings the real file; it ends exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_seed_sending_the_wrong_bytes_is_never_trusted() {
    let dir = scratch("wrong");
    let content = body(2, 2 * MIB + 7);
    let made = make_single_file_torrent(&dir.0.join("seed"), "real.bin", &content).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    // On an address of its own: libtorrent bans a source that sent bad data
    // by its IP, and the peer must not share it (127.0.0.1 would).
    let liar = TestOrigin::start_on("127.0.0.2:0".parse().unwrap(), Behaviour::serving(body(99, content.len()))).await.unwrap();
    let engine = engine(&dir.0.join("state"), vec![seeder.addr], None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[liar.file_url()]), out.clone())).await.unwrap();
    let s = until_complete(&engine, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("real.bin")).unwrap() == content, "only verified bytes are in the file");
    assert_eq!(s.downloaded_bytes, content.len() as u64);
    engine.shutdown().await;
}

/// WS-03: a web seed that says it serves ranges and does not (it sends the
/// whole file from the start), beside a good peer: exact, in time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_seed_that_lies_about_ranges_does_no_harm() {
    let dir = scratch("ranges");
    let content = body(3, 2 * MIB + 11);
    let made = make_single_file_torrent(&dir.0.join("seed"), "r.bin", &content).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let mut b = Behaviour::serving(content.clone());
    b.support_ranges = false;
    b.claim_ranges_anyway = true;
    let liar = TestOrigin::start(b).await.unwrap();
    let engine = engine(&dir.0.join("state"), vec![seeder.addr], None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[liar.file_url()]), out.clone())).await.unwrap();
    until_complete(&engine, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("r.bin")).unwrap() == content);
    engine.shutdown().await;
}

/// WS-04: a web seed that stalls after a little: the peer carries on; exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalling_web_seed_does_not_hold_the_torrent() {
    let dir = scratch("stall");
    let content = body(4, 3 * MIB + 13);
    let made = make_single_file_torrent(&dir.0.join("seed"), "s.bin", &content).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let mut b = Behaviour::serving(content.clone());
    b.stall_limit = Some(100_000);
    let staller = TestOrigin::start(b).await.unwrap();
    let engine = engine(&dir.0.join("state"), vec![seeder.addr], None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[staller.file_url()]), out.clone())).await.unwrap();
    until_complete(&engine, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("s.bin")).unwrap() == content);
    engine.shutdown().await;
}

/// WS-05: a web seed and a peer together: both deliver, the file is exact,
/// and what is counted is the file once — never the two sources added up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_seed_and_a_peer_together_count_each_byte_once() {
    let dir = scratch("both");
    let content = body(5, 6 * MIB + 17);
    let made = make_single_file_torrent(&dir.0.join("seed"), "b.bin", &content).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let mut b = Behaviour::serving(content.clone());
    b.origin_capacity_bps = Some(3 * MIB as u64);
    let origin = TestOrigin::start(b).await.unwrap();
    let engine = engine(&dir.0.join("state"), vec![seeder.addr], None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[origin.file_url()]), out.clone())).await.unwrap();
    let s = until_complete(&engine, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("b.bin")).unwrap() == content);
    assert_eq!(s.downloaded_bytes, content.len() as u64);
    assert_eq!(s.network_verified_bytes, content.len() as u64, "counted once, whichever source each piece came from");
    engine.shutdown().await;
}

/// WS-06: through the SOCKS5 proxy, the web seed is reached through it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_seed_is_reached_through_the_proxy() {
    let dir = scratch("proxied");
    let content = body(6, 2 * MIB + 19);
    let made = make_single_file_torrent(&dir.0.join("seed"), "p.bin", &content).await.unwrap();
    let origin = TestOrigin::start(Behaviour::serving(content.clone())).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    // No peer, no tracker: under a proxy the web seed is the only source.
    let engine = engine(&dir.0.join("state"), Vec::new(), Some(format!("socks5://127.0.0.1:{}", proxy.port()))).await;
    let out = dir.0.join("out");
    // A web seed is a source of its own: a torrent with one is not refused for lacking trackers.
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[origin.file_url()]), out.clone())).await.unwrap();
    until_complete(&engine, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("p.bin")).unwrap() == content);
    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(targets.contains(&origin.authority()), "the web seed went through the proxy: {targets:?}");
    engine.shutdown().await;
}

/// WS-07: a folder torrent: the web seed's URL is its base, files under the
/// torrent's name (BEP 19).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_torrent_is_fetched_file_by_file_from_its_web_seed() {
    use voltget_testserver::Route;
    let dir = scratch("folder");
    let files = [("a.bin", body(7, MIB + 3)), ("sub/b.bin", body(8, 2 * MIB + 5))];
    let made = make_torrent(&dir.0.join("seed"), "Pack", &files).await.unwrap();
    let mut b = Behaviour::serving(Vec::new());
    for (path, content) in &files {
        b.routes.push(Route::new(format!("/ws/Pack/{path}"), "application/octet-stream", content.clone()));
    }
    let origin = TestOrigin::start(b).await.unwrap();
    let engine = engine(&dir.0.join("state"), Vec::new(), None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[origin.url("/ws/")]), out.clone())).await.unwrap();
    until_complete(&engine, id, Duration::from_secs(60)).await;
    for (path, content) in &files {
        assert!(std::fs::read(out.join(path)).unwrap() == *content, "{path}");
    }
    let _ = Ipv4Addr::LOCALHOST;
    engine.shutdown().await;
}

// ---- S11 row 4: the rest of the matrix (WS-08 onwards) ----

/// Body bytes the origin has sent so far.
fn sent(o: &TestOrigin) -> u64 {
    o.stats().body_bytes_sent.load(Ordering::Relaxed)
}

fn spec_mw(torrent: Bytes, out: PathBuf, adapters: Vec<std::net::IpAddr>) -> AddSpec {
    AddSpec { multi_wan: Some(adapters), ..spec(torrent, out) }
}

/// WS-08: an origin that does not do ranges and says so (200, the whole file,
/// no `Accept-Ranges`), beside a peer: nothing it sends is trusted beyond its
/// hash, the file is exact and counted once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_seed_without_ranges_does_no_harm() {
    let dir = scratch("norange");
    let content = body(10, 2 * MIB + 23);
    let made = make_single_file_torrent(&dir.0.join("seed"), "n.bin", &content).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let mut b = Behaviour::serving(content.clone());
    b.support_ranges = false;
    b.advertise_accept_ranges = false;
    let origin = TestOrigin::start(b).await.unwrap();
    let engine = engine(&dir.0.join("state"), vec![seeder.addr], None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[origin.file_url()]), out.clone())).await.unwrap();
    let s = until_complete(&engine, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("n.bin")).unwrap() == content);
    assert_eq!((s.downloaded_bytes, s.network_verified_bytes), (content.len() as u64, content.len() as u64), "counted once");
    engine.shutdown().await;
}

/// WS-09: the file behind the web seed changes while the torrent downloads
/// (a mirror updated in place). What it sends after the change fails its hash
/// and is never kept or counted; the peer brings the rest; the file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_seed_whose_file_changes_midway_is_never_trusted_for_it() {
    let dir = scratch("changed");
    let content = body(11, 4 * MIB + 29);
    let made = make_single_file_torrent(&dir.0.join("seed"), "c.bin", &content).await.unwrap();
    // A slow peer: the web seed would bring most of it if it could.
    let seeder = voltget_torrent::testing::seed_with(made.bytes.clone(), &made.data_dir, voltget_torrent::testing::SeedOptions { port: 0, upload_bps: Some(768 * 1024) })
        .await
        .unwrap();
    let mut b = Behaviour::serving(content.clone());
    b.throttle_bps = Some(2 * MIB as u64);
    let origin = TestOrigin::start_on("127.0.0.2:0".parse().unwrap(), b).await.unwrap();
    let engine = engine(&dir.0.join("state"), vec![seeder.addr], None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[origin.file_url()]), out.clone())).await.unwrap();
    // Once it has sent a quarter, the mirror's file becomes another of the same size.
    let deadline = Instant::now() + Duration::from_secs(30);
    while sent(&origin) < content.len() as u64 / 4 {
        assert!(Instant::now() < deadline, "the web seed was never used: {:?}", engine.snapshot(id));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    origin.set(|b| {
        b.body = Bytes::from(body(77, content.len()));
        b.etag = Some("\"v2\"".into());
    });
    let s = until_complete(&engine, id, Duration::from_secs(90)).await;
    assert!(std::fs::read(out.join("c.bin")).unwrap() == content, "only verified bytes are in the file");
    assert_eq!((s.downloaded_bytes, s.network_verified_bytes), (content.len() as u64, content.len() as u64), "what failed its hash is never counted");
    engine.shutdown().await;
}

/// WS-10: the web seed's connection is cut part-way through a response. It
/// is asked again, the torrent finishes from it alone, exact, and the piece
/// that was cut is counted once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_seed_cut_off_midway_is_asked_again_and_counted_once() {
    let dir = scratch("cut");
    let content = body(12, 3 * MIB + 31);
    let made = make_single_file_torrent(&dir.0.join("seed"), "d.bin", &content).await.unwrap();
    let mut b = Behaviour::serving(content.clone());
    // Cut mid-piece (pieces are 32 KiB).
    b.fail_after_bytes = Some(700_000 + 5_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let engine = engine(&dir.0.join("state"), Vec::new(), None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[origin.file_url()]), out.clone())).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while sent(&origin) < 700_000 {
        assert!(Instant::now() < deadline, "the web seed was never used");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // One cut; the mirror is healthy again after it.
    origin.set(|b| b.fail_after_bytes = None);
    let s = until_complete(&engine, id, Duration::from_secs(120)).await;
    assert!(std::fs::read(out.join("d.bin")).unwrap() == content);
    assert_eq!((s.downloaded_bytes, s.network_verified_bytes), (content.len() as u64, content.len() as u64), "the cut piece counted once");
    assert!(origin.stats().total_requests.load(Ordering::Relaxed) >= 2, "it was asked again after the cut");
    engine.shutdown().await;
}

/// WS-11: stopped part-way and started again (a restart: a new engine on the
/// same state): it carries on from what it verified — the web seed comes from
/// the torrent in memory, resume data holds no address — fetches only what
/// is missing, and across both runs every byte is counted exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_web_seed_download_carries_on_after_a_restart_counting_each_byte_once() {
    let dir = scratch("restart");
    let content = body(13, 6 * MIB + 37);
    let len = content.len() as u64;
    let made = make_single_file_torrent(&dir.0.join("seed"), "r.bin", &content).await.unwrap();
    let mut b = Behaviour::serving(content.clone());
    b.throttle_bps = Some(MIB as u64);
    let origin = TestOrigin::start(b).await.unwrap();
    let torrent = with_web_seeds(&made.bytes, &[origin.file_url()]);
    let state = dir.0.join("state");
    let out = dir.0.join("out");
    let (first_done, first_net) = {
        let engine = engine(&state, Vec::new(), None).await;
        let id = engine.add(spec(torrent.clone(), out.clone())).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while engine.snapshot(id).unwrap().downloaded_bytes < 2 * MIB as u64 {
            assert!(Instant::now() < deadline, "never got going: {:?}", engine.snapshot(id));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        engine.hold(id).await.unwrap();
        // A piece whose hash check was under way when it paused is verified
        // just after: the reading settles within moments, then holds.
        let settle = Instant::now() + Duration::from_secs(5);
        let mut s = engine.snapshot(id).unwrap();
        while s.downloaded_bytes != s.network_verified_bytes && Instant::now() < settle {
            tokio::time::sleep(Duration::from_millis(100)).await;
            s = engine.snapshot(id).unwrap();
        }
        engine.shutdown().await;
        (s.downloaded_bytes, s.network_verified_bytes)
    };
    assert!(first_done < len, "it must stop part-way");
    assert_eq!(first_net, first_done, "the first run counted what it verified");
    let resume = std::fs::read(state.join("lt").join(format!("{}.resume", TorrentInfo::from_bytes(&torrent).unwrap().info_hash.to_hex())));
    if let Ok(r) = resume {
        assert!(!r.windows(origin.authority().len()).any(|w| w == origin.authority().as_bytes()), "the resume data holds no web seed address");
    }
    origin.set(|b| b.throttle_bps = None);
    let before = sent(&origin);
    let engine = engine(&state, Vec::new(), None).await;
    let id = engine.add(spec(torrent, out.clone())).await.unwrap();
    let s = until_complete(&engine, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("r.bin")).unwrap() == content);
    assert_eq!(first_net + s.network_verified_bytes, len, "every byte counted once over both runs");
    let second = sent(&origin) - before;
    assert!(second < len - first_done + MIB as u64, "it fetched {second} bytes again; {} were missing", len - first_done);
    engine.shutdown().await;
}

/// WS-12: with Multi-WAN, the web seed is reached over the torrent's adapters
/// (two loopback addresses stand in for them) and no other; each verified
/// byte is charged to one adapter once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_multi_wan_a_web_seed_is_reached_over_the_torrents_adapters_only() {
    let dir = scratch("mw");
    let content = body(14, 4 * MIB + 41);
    let made = make_single_file_torrent(&dir.0.join("seed"), "m.bin", &content).await.unwrap();
    let origin = TestOrigin::start(Behaviour::serving(content.clone())).await.unwrap();
    let engine = engine(&dir.0.join("state"), Vec::new(), None).await;
    let out = dir.0.join("out");
    let adapters: Vec<std::net::IpAddr> = vec!["127.0.0.2".parse().unwrap(), "127.0.0.3".parse().unwrap()];
    let id = engine.add(spec_mw(with_web_seeds(&made.bytes, &[origin.file_url()]), out.clone(), adapters.clone())).await.unwrap();
    assert!(engine.is_multi_wan(id));
    let s = until_complete(&engine, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("m.bin")).unwrap() == content);
    let sources = origin.stats().sources();
    assert!(!sources.is_empty() && sources.keys().all(|ip| adapters.contains(ip)), "the web seed was reached from {sources:?}");
    let charged: u64 = s.adapters.iter().map(|a| a.verified).sum();
    assert_eq!(charged, content.len() as u64, "each byte charged to one adapter once: {:?}", s.adapters);
    assert_eq!(s.network_verified_bytes, content.len() as u64);
    engine.shutdown().await;
}

/// WS-13: v2 and hybrid torrents of a folder, made by VoltGet's own creator
/// with the web seed written in, come from the web seed alone, exact. Their
/// padding (every file of a v2 torrent ends on a piece boundary) is never
/// fetched and never counted as downloaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_and_hybrid_torrents_come_from_a_web_seed_alone() {
    use std::sync::Arc;
    use voltget_testserver::Route;
    use voltget_torrent::create::{create_torrent, CreateOptions, CreateProgress, TorrentFormat};
    for format in [TorrentFormat::V2, TorrentFormat::Hybrid] {
        let dir = scratch("v2");
        let files = [("a.bin", body(15, MIB + 7)), ("sub/b.bin", body(16, 2 * MIB + 11)), ("z.bin", body(17, 100_003))];
        let src = dir.0.join("src").join("Pack");
        for (p, c) in &files {
            std::fs::create_dir_all(src.join(p).parent().unwrap()).unwrap();
            std::fs::write(src.join(p), c).unwrap();
        }
        let mut b = Behaviour::serving(Vec::new());
        for (p, c) in &files {
            b.routes.push(Route::new(format!("/ws/Pack/{p}"), "application/octet-stream", c.clone()));
        }
        let origin = TestOrigin::start(b).await.unwrap();
        let made = create_torrent(
            CreateOptions { source: src.clone(), format, piece_size: Some(32 * 1024), web_seeds: vec![origin.url("/ws/")], ..Default::default() },
            Arc::new(CreateProgress::default()),
        )
        .await
        .unwrap();
        assert_eq!(made.info.web_seeds, vec![origin.url("/ws/")]);
        let real: u64 = files.iter().map(|(_, c)| c.len() as u64).sum();
        let engine = engine(&dir.0.join("state"), Vec::new(), None).await;
        let out = dir.0.join("out");
        let id = engine.add(spec(made.bytes.clone(), out.clone())).await.unwrap();
        let s = until_complete(&engine, id, Duration::from_secs(60)).await;
        for (p, c) in &files {
            assert!(std::fs::read(out.join(p)).unwrap() == *c, "{format:?} {p}");
        }
        assert_eq!(s.downloaded_bytes, real, "{format:?}: the user's bytes, no padding");
        assert_eq!(s.network_verified_bytes, real, "{format:?}: padding never counted as fetched");
        let real_paths: Vec<String> = files.iter().map(|(p, _)| format!("/ws/Pack/{p}")).collect();
        let asked: Vec<String> = origin.stats().requests().into_iter().map(|r| r.path_and_query).filter(|p| !real_paths.contains(p)).collect();
        assert!(asked.is_empty(), "{format:?}: asked for what is not a file (padding?): {asked:?}");
        engine.shutdown().await;
    }
}

/// WS-14: through the SOCKS5 proxy, a web seed named by a host name only the
/// proxy can resolve: the name goes to the proxy (no lookup on this computer)
/// and the file arrives through it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_the_proxy_a_web_seeds_name_is_resolved_by_the_proxy_only() {
    let dir = scratch("proxyname");
    let content = body(18, 2 * MIB + 43);
    let made = make_single_file_torrent(&dir.0.join("seed"), "q.bin", &content).await.unwrap();
    let origin = TestOrigin::start(Behaviour::serving(content.clone())).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let name = "webseed.voltget-test.invalid";
    proxy.stats.names.lock().unwrap().insert(name.to_string(), origin.addr());
    let url = format!("http://{name}:{}/file", origin.addr().port());
    let engine = engine(&dir.0.join("state"), Vec::new(), Some(format!("socks5://127.0.0.1:{}", proxy.port()))).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(with_web_seeds(&made.bytes, std::slice::from_ref(&url)), out.clone())).await.unwrap();
    let s = until_complete(&engine, id, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("q.bin")).unwrap() == content);
    assert_eq!(s.network_verified_bytes, content.len() as u64);
    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(targets.iter().all(|t| t.starts_with(name)), "only the name went to the proxy: {targets:?}");
    engine.shutdown().await;
}

/// WS-15: libtorrent's SSRF guard stays on: a web seed on this computer's own
/// network whose address carries a query is never asked (a hostile torrent
/// cannot make VoltGet call a local service with chosen parameters). The same
/// file without the query is fetched (WS-01).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_web_seed_with_a_query_is_never_asked() {
    let dir = scratch("ssrf");
    let content = body(19, MIB + 47);
    let made = make_single_file_torrent(&dir.0.join("seed"), "s.bin", &content).await.unwrap();
    let origin = TestOrigin::start(Behaviour::serving(content.clone())).await.unwrap();
    let engine = engine(&dir.0.join("state"), Vec::new(), None).await;
    let out = dir.0.join("out");
    let url = format!("{}?action=delete&id=1", origin.file_url());
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[url]), out.clone())).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), 0, "a local address with a query was called");
    let s = engine.snapshot(id).unwrap();
    assert_eq!((s.downloaded_bytes, s.network_verified_bytes), (0, 0));
    engine.shutdown().await;
}

/// WS-16: BEP 17 HTTP seeds (`httpseeds`) are not in this libtorrent build
/// (ABI 100): such an address is neither read as a web seed nor ever asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bep17_http_seed_is_never_used() {
    let dir = scratch("bep17");
    let content = body(20, MIB + 53);
    let made = make_single_file_torrent(&dir.0.join("seed"), "h.bin", &content).await.unwrap();
    let origin = TestOrigin::start(Behaviour::serving(content.clone())).await.unwrap();
    let mut t = made.bytes[..made.bytes.len() - 1].to_vec();
    let u = origin.file_url();
    t.extend_from_slice(format!("9:httpseedsl{}:{u}ee", u.len()).as_bytes());
    let t = Bytes::from(t);
    assert!(TorrentInfo::from_bytes(&t).unwrap().web_seeds.is_empty(), "not read as a web seed");
    let engine = engine(&dir.0.join("state"), Vec::new(), None).await;
    let id = engine.add(spec(t, dir.0.join("out"))).await.unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), 0);
    assert_eq!(engine.snapshot(id).unwrap().downloaded_bytes, 0);
    engine.shutdown().await;
}

/// WS-17: a web seed that sends the wrong bytes, fast, beside an honest but
/// slow peer: it is dropped once its data fails, so what it can waste is
/// bounded — far below the file — and nothing it sent is kept or counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lying_web_seed_is_dropped_and_what_it_wastes_is_bounded() {
    let dir = scratch("waste");
    let content = body(21, 6 * MIB + 59);
    let len = content.len() as u64;
    let made = make_single_file_torrent(&dir.0.join("seed"), "w.bin", &content).await.unwrap();
    let seeder = voltget_torrent::testing::seed_with(made.bytes.clone(), &made.data_dir, voltget_torrent::testing::SeedOptions { port: 0, upload_bps: Some(MIB as u32) })
        .await
        .unwrap();
    let mut b = Behaviour::serving(body(98, content.len()));
    b.throttle_bps = Some(4 * MIB as u64);
    let liar = TestOrigin::start_on("127.0.0.2:0".parse().unwrap(), b).await.unwrap();
    let engine = engine(&dir.0.join("state"), vec![seeder.addr], None).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(with_web_seeds(&made.bytes, &[liar.file_url()]), out.clone())).await.unwrap();
    let s = until_complete(&engine, id, Duration::from_secs(90)).await;
    assert!(std::fs::read(out.join("w.bin")).unwrap() == content);
    assert_eq!((s.downloaded_bytes, s.network_verified_bytes), (len, len), "nothing it sent is counted");
    let wasted = sent(&liar);
    eprintln!("WS-17: the lying web seed sent {wasted} bytes ({} requests) for a {len}-byte file", liar.stats().total_requests.load(Ordering::Relaxed));
    assert!(wasted <= len / 3, "a lying web seed kept being asked: it sent {wasted} bytes for a {len}-byte file");
    // Banned, not only dropped for a while (libtorrent retries those).
    let kept = engine.web_seeds(id);
    assert!(!kept.iter().any(|u| u.contains(&liar.authority())), "the lying web seed is still used: {kept:?}");
    engine.shutdown().await;
}

/// WS-18: a web seed that redirects (a mirror network's front door) is
/// followed to where it points, and the file is exact; through the proxy, the
/// place it points to is reached through the proxy too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redirecting_web_seed_is_followed_and_through_a_proxy_stays_inside_it() {
    for proxied in [false, true] {
        let dir = scratch("redirect");
        let content = body(22, 2 * MIB + 61);
        let made = make_single_file_torrent(&dir.0.join("seed"), "x.bin", &content).await.unwrap();
        let target = TestOrigin::start_on("127.0.0.3:0".parse().unwrap(), Behaviour::serving(content.clone())).await.unwrap();
        let mut b = Behaviour::serving(Vec::new());
        b.redirect_to = Some((302, target.file_url()));
        let front = TestOrigin::start(b).await.unwrap();
        let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
        let socks = proxied.then(|| format!("socks5://127.0.0.1:{}", proxy.port()));
        let engine = engine(&dir.0.join("state"), Vec::new(), socks).await;
        let out = dir.0.join("out");
        let id = engine.add(spec(with_web_seeds(&made.bytes, &[front.url("/redirect-to")]), out.clone())).await.unwrap();
        let s = until_complete(&engine, id, Duration::from_secs(60)).await;
        assert!(std::fs::read(out.join("x.bin")).unwrap() == content, "proxied={proxied}");
        assert_eq!(s.network_verified_bytes, content.len() as u64);
        assert!(sent(&target) > 0, "the place it points to served it");
        if proxied {
            let targets = proxy.stats.targets.lock().unwrap().clone();
            assert!(targets.contains(&target.authority()) && targets.contains(&front.authority()), "both through the proxy: {targets:?}");
        }
        engine.shutdown().await;
    }
}
