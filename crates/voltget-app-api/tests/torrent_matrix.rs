// SPDX-License-Identifier: AGPL-3.0-only
//! The S11 interaction matrix (Torrent program S11 row 12): the add-ons of
//! rows 1–11 together, through the Core, in three scenarios that cross them
//! rather than each alone.
//!
//! * IM-A — hybrid identity × encryption "Require" × IP filter × category and
//!   tags × move part-way × restart × useful-byte accounting × super seeding
//!   × the same torrent added again by its other identity.
//! * IM-B — v2 × SOCKS5 proxy (with an account) × a web seed whose address
//!   carries a login (DPAPI-sealed, restored after a restart) × IP filter.
//! * IM-C — private torrent × tracker × IP filter × a lying peer × super
//!   seeding (private rules kept throughout).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, ProxyInput, ProxyKind, TorrentEncryption, TorrentPhase, TorrentRequest, VoltGetCore,
};
use voltget_app_api::organize::SearchQuery;
use voltget_testserver::{Behaviour, LoginScheme, TcpRelay, TestLogin, TestOrigin, TestProxy, TestProxyKind};
use voltget_torrent::create::{create_torrent, CreateOptions, CreateProgress, TorrentFormat};
use voltget_torrent::engine::{AddSpec, Encryption, TorrentEngine, TorrentEngineConfig, TorrentPhase as EnginePhase};

const MIB: usize = 1024 * 1024;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-tmatrix-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(53).wrapping_add(seed) ^ (i >> 12) as u8).collect()
}

fn sa(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

fn config(dir: &Path, peers: Vec<SocketAddr>, trackers: bool) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = !trackers;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = peers;
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    cfg
}

async fn engine(state: &Path, peers: Vec<SocketAddr>, encryption: Encryption) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig { state_dir: state.to_path_buf(), dht: false, local_discovery: false, disable_trackers: true, local_test_swarm: true, initial_peers: peers, encryption, ..Default::default() })
        .await
        .unwrap()
}

/// A VoltGet engine seeding `torrent` from `data` on 127.0.0.1, capped; its port.
async fn seed(dir: &Path, tag: &str, torrent: &bytes::Bytes, data: &Path, upload_bps: u64) -> (TorrentEngine, u16) {
    let e = engine(&dir.join(format!("{tag}-state")), Vec::new(), Encryption::Allow).await;
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: data.to_path_buf(), upload_limit_bps: Some(upload_bps), ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).map(|s| s.phase) != Some(EnginePhase::Complete) {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let port = e.listen_addr().unwrap().port();
    (e, port)
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, want: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if want(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {:?} {:?}", s.state, s.downloaded_bytes, s.error.as_ref().map(|e| &e.message));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn go(core: &VoltGetCore, id: DownloadId) {
    match core.get_download(id).await.unwrap().summary.state {
        DownloadState::Queued => core.start_download(id).await.unwrap(),
        DownloadState::Completed | DownloadState::Downloading => {}
        _ => core.resume(id).await.unwrap(),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// IM-A.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn im_a_hybrid_require_filter_labels_move_restart_super_seed_and_identity() {
    let dir = scratch("a");
    let src = dir.0.join("src").join("Pack");
    let files = [("a.bin", body(1, 1_500_001)), ("sub/b.bin", body(2, 700_003))];
    for (p, c) in &files {
        std::fs::create_dir_all(src.join(p).parent().unwrap()).unwrap();
        std::fs::write(src.join(p), c).unwrap();
    }
    let total: u64 = files.iter().map(|(_, c)| c.len() as u64).sum();
    let made = create_torrent(CreateOptions { source: src.clone(), format: TorrentFormat::Hybrid, piece_size: Some(32 * 1024), ..Default::default() }, Arc::new(CreateProgress::default())).await.unwrap();
    let (s, port) = seed(&dir.0, "seed", &made.bytes, &src, 256 * 1024).await;
    let blocked = TcpRelay::start_on(sa("127.0.0.2:0"), sa(&format!("127.0.0.1:{port}"))).await.unwrap();
    let allowed = TcpRelay::start_on(sa("127.0.0.3:0"), sa(&format!("127.0.0.1:{port}"))).await.unwrap();
    let peers = vec![blocked.addr, allowed.addr];

    let core = VoltGetCore::start(config(&dir.0, peers.clone(), false)).await.unwrap();
    core.set_torrent_encryption(TorrentEncryption::Require).await.unwrap();
    core.set_torrent_ip_filter(Some("127.0.0.2\n".into())).await.unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", made.info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.category = Some("video".into());
    req.tags = vec!["matrix".into()];
    let id = core.create_download(req).await.unwrap();
    until(&core, id, "part-way", |s| s.downloaded_bytes >= total * 2 / 5).await;
    let peers_now = core.torrent_peers(id).await.unwrap();
    assert!(!peers_now.is_empty() && peers_now.iter().all(|p| p.encrypted), "Require: every connection encrypted: {peers_now:?}");
    core.pause(id).await.unwrap();
    until(&core, id, "paused", |s| s.state == DownloadState::Paused).await;
    core.move_torrent_data(id, dir.0.join("library").to_string_lossy().into_owned()).await.unwrap();
    core.shutdown().await.unwrap();

    let core = VoltGetCore::start(config(&dir.0, peers.clone(), false)).await.unwrap();
    go(&core, id).await;
    let done = until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    let at = PathBuf::from(&done.destination);
    assert_eq!(at, dir.0.join("library").join("Pack"), "moved, and kept over the restart");
    for (p, c) in &files {
        assert!(std::fs::read(at.join(p)).unwrap() == *c, "{p}");
    }
    assert_eq!(done.downloaded_bytes, total, "every byte, counted once");
    let sent = s.snapshot(s.held()[0].0).unwrap().uploaded_bytes;
    assert!(sent < total + total / 4, "nothing fetched twice: the seed sent {sent} for {total}");
    assert_eq!(blocked.connections().len(), 0, "the filtered host was never connected");
    assert_eq!((done.category.as_str(), done.tags.clone()), ("video", vec!["matrix".to_string()]));
    assert_eq!(core.search(SearchQuery { tags: vec!["matrix".into()], ..Default::default() }, None).await.unwrap().ids, vec![id]);
    assert_eq!(core.torrent_encryption_applied().await, Some(TorrentEncryption::Require), "kept over the restart");

    // Seeding with super seeding: a peer (that encrypts) never sees a seed.
    core.set_torrent_super_seeding(id, true).await.unwrap();
    core.seed_torrent(id).await.unwrap();
    until(&core, id, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    let vg = sa(&format!("127.0.0.1:{}", core.torrent_listen_port().await.unwrap()));
    let peer = engine(&dir.0.join("peer"), vec![vg], Encryption::Require).await;
    let pid = peer.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: dir.0.join("peer-out"), ..Default::default() }).await.unwrap();
    let (mut looks, mut ever_seed) = (0, false);
    let deadline = Instant::now() + Duration::from_secs(60);
    while looks < 10 {
        assert!(Instant::now() < deadline, "the peer never reached VoltGet");
        for p in peer.peers(pid).await {
            if p.address.ends_with(&format!(":{}", vg.port())) {
                ever_seed |= p.seed;
                assert!(p.encrypted, "Require: VoltGet's seeding connection is encrypted");
                looks += 1;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!ever_seed, "a super seed is never seen as a seed");
    peer.shutdown().await;

    // The same torrent by its other identity: the same one job, labels intact.
    let link = format!("magnet:?xt=urn:btmh:1220{}", hex(&made.info.hashes().v2.expect("hybrid")));
    let mut req = CreateDownloadRequest::new(link, "");
    req.torrent = Some(TorrentRequest { torrent_file: None, files: None });
    req.category = Some("audio".into());
    assert_eq!(core.create_download(req).await.unwrap(), id);
    let again = core.get_download(id).await.unwrap().summary;
    assert_eq!((again.category.as_str(), again.tags.clone()), ("video", vec!["matrix".to_string()]));
    core.shutdown().await.unwrap();
    s.shutdown().await;
}

/// IM-B.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn im_b_v2_through_the_proxy_from_a_sealed_web_seed_across_a_restart_with_a_filter() {
    const LOGIN: &str = "IMBsecretL0gin77";
    let dir = scratch("b");
    let content = body(3, 3 * MIB + 7);
    let file = dir.0.join("src").join("film.bin");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, &content).unwrap();
    let made = create_torrent(CreateOptions { source: file, format: TorrentFormat::V2, piece_size: Some(32 * 1024), ..Default::default() }, Arc::new(CreateProgress::default())).await.unwrap();
    let mut b = Behaviour::serving(content.clone());
    b.require_login = Some(TestLogin::new("seeduser", LOGIN, LoginScheme::Basic));
    b.throttle_bps = Some(512 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let seed_url = origin.file_url().replacen("://", &format!("://seeduser:{LOGIN}@"), 1);
    let enc = |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
    let v2 = hex(&made.info.hashes().v2.expect("a v2 identity"));
    let link = format!("magnet:?xt=urn:btmh:1220{v2}&ws={}", enc(&seed_url));
    let proxy = TestProxy::start(TestProxyKind::Socks5, Some(("bob", "Pr0xy-pass"))).await.unwrap();
    let core = VoltGetCore::start(config(&dir.0, Vec::new(), false)).await.unwrap();
    core.set_proxy(Some(ProxyInput { kind: ProxyKind::Socks5, host: "127.0.0.1".into(), port: proxy.port(), username: Some("bob".into()), password: Some("Pr0xy-pass".into()), windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    core.set_torrent_ip_filter(Some("127.0.0.250\n".into())).await.unwrap();
    let mut req = CreateDownloadRequest::new(link, "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    let id = core.create_download(req).await.unwrap();
    until(&core, id, "part-way", |s| s.downloaded_bytes >= MIB as u64).await;
    core.shutdown().await.unwrap();
    // Nothing of the login in plain text anywhere VoltGet writes.
    let sweep = |root: &Path| -> Vec<PathBuf> {
        let mut hits = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if std::fs::read(&p).is_ok_and(|b| b.windows(LOGIN.len()).any(|w| w == LOGIN.as_bytes())) {
                    hits.push(p);
                }
            }
        }
        hits
    };
    assert!(sweep(&dir.0.join("state")).is_empty(), "the web seed's login in plain text");

    let core = VoltGetCore::start(config(&dir.0, Vec::new(), false)).await.unwrap();
    go(&core, id).await;
    let done = until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    assert!(std::fs::read(&done.destination).unwrap() == content, "exact");
    assert_eq!(done.downloaded_bytes, content.len() as u64, "counted once over both runs");
    assert!(origin.stats().login.admitted.load(Relaxed) > 0, "the web seed was used with its login, restored from DPAPI");
    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(targets.contains(&origin.authority()), "the web seed was reached through the proxy: {targets:?}");
    assert!(core.get_download(id).await.unwrap().torrent.unwrap().proxied);
    core.shutdown().await.unwrap();
    assert!(sweep(&dir.0.join("state")).is_empty() && sweep(&dir.0.join("downloads")).is_empty(), "plain-text login on disk");
}

/// A tracker on 127.0.0.1 that names `peers` (compact) to every announce.
async fn tracker(peers: Vec<SocketAddr>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut answer = format!("d8:intervali30e5:peers{}:", peers.len() * 6).into_bytes();
    for p in &peers {
        let SocketAddr::V4(p) = p else { panic!("IPv4") };
        answer.extend_from_slice(&p.ip().octets());
        answer.extend_from_slice(&p.port().to_be_bytes());
    }
    answer.push(b'e');
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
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
    format!("http://{addr}/announce")
}

/// IM-C.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn im_c_private_tracker_filter_liar_and_super_seeding() {
    let dir = scratch("c");
    let content = body(4, 3 * MIB + 11);
    let data = dir.0.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("p.bin"), &content).unwrap();
    // A private torrent (BEP 27: its tracker is its only way to peers). An
    // honest seed and a liar (a plain-only seed behind a corrupting relay).
    let pre = create_torrent(CreateOptions { source: data.join("p.bin"), format: TorrentFormat::V1, piece_size: Some(64 * 1024), private: true, ..Default::default() }, Arc::new(CreateProgress::default())).await.unwrap();
    let (good, gport) = seed(&dir.0, "good", &pre.bytes, &data, 512 * 1024).await;
    let good_host = TcpRelay::start_on(sa("127.0.0.3:0"), sa(&format!("127.0.0.1:{gport}"))).await.unwrap();
    let blocked_host = TcpRelay::start_on(sa("127.0.0.2:0"), sa(&format!("127.0.0.1:{gport}"))).await.unwrap();
    let lt = voltget_torrent::testing::plain_seed(&pre.bytes, &data, Some(4 * MIB as u64)).await.unwrap();
    let liar = TcpRelay::start_corrupting_on(sa("127.0.0.5:0"), sa(&format!("127.0.0.1:{}", lt.port)), None).await.unwrap();
    let url = tracker(vec![blocked_host.addr, liar.addr, good_host.addr]).await;

    let core = VoltGetCore::start(config(&dir.0, Vec::new(), true)).await.unwrap();
    core.set_torrent_ip_filter(Some("127.0.0.2\n".into())).await.unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", pre.info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(pre.bytes.to_vec()), files: None });
    let id = core.create_download(req).await.unwrap();
    core.set_torrent_trackers(id, Some(vec![url])).await.unwrap();
    let done = until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    assert!(std::fs::read(&done.destination).unwrap() == content, "exact, whatever the liar sent");
    assert_eq!(done.downloaded_bytes, content.len() as u64);
    assert_eq!(blocked_host.connections().len(), 0, "the host the tracker named but the filter blocks was never connected");
    assert!(liar.corrupted() > 0, "the liar took part");
    // Seeding, super seeding, still private.
    core.set_torrent_super_seeding(id, true).await.unwrap();
    core.seed_torrent(id).await.unwrap();
    until(&core, id, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    // libtorrent's status is a cache refreshed four times a second.
    let deadline = Instant::now() + Duration::from_secs(5);
    while core.torrent_applied_options(id).await.map(|o| o.super_seeding) != Some(true) {
        assert!(Instant::now() < deadline, "super seeding never applied: {:?}", core.torrent_applied_options(id).await);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    core.shutdown().await.unwrap();
    lt.session.close();
    good.shutdown().await;
}
