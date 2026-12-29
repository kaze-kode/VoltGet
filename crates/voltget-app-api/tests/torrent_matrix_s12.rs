// SPDX-License-Identifier: AGPL-3.0-only
//! The S12 interaction matrix (Torrent program S12): the control add-ons
//! together, through the Core.
//!
//! * IM-D — an RSS feed adds a torrent into a category with its own caps and
//!   seeding rule × the alternative speed on a schedule × the torrent's own
//!   connection limits × a file renamed while it downloads × the piece map ×
//!   a restart: each read back from libtorrent, none undoing another.
//! * IM-E — a file renamed (into a folder of its own), then the torrent's data
//!   moved, then a restart: it seeds from the new place under the new name.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use chrono_tz::Europe::Berlin;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voltget_app_api::categories::{CategoryInput, TorrentCategoryPolicy};
use voltget_app_api::rss::{RssFeedInput, RssRule};
use voltget_app_api::speed_schedule::{AltSpeed, SpeedMode, SpeedWindow};
use voltget_app_api::{CoreConfig, CreateTorrentRequest, CreationState, DownloadId, DownloadState, InterfaceSource, SeedMode, TorrentFormat, TorrentPhase, VoltGetCore};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-tmatrix12-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

/// A synthetic adapter on 127.0.0.1: what the Core's HTTP needs to reach the
/// local servers (the torrent engine needs none).
fn loopback_adapter() -> voltget_core::interfaces::NetInterface {
    use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
    NetInterface {
        id: InterfaceId::new(912),
        ipv6_if_index: 912,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for S12 tests".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

fn config(dir: &Path, peers: Vec<SocketAddr>) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = peers;
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    cfg
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, want: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if want(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {:?} {:?}", s.state, s.torrent.as_ref().map(|t| t.phase), s.error);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn seeding(s: &voltget_app_api::DownloadSummary) -> bool {
    s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)
}

fn listing(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"), std::fs::read(&p).unwrap()));
            }
        }
    }
    out.sort();
    out
}

/// A maker sharing a folder of two files, slowly; (core, torrent, files).
async fn maker(dir: &Path) -> (VoltGetCore, Vec<u8>, Vec<(String, Vec<u8>)>) {
    let core = VoltGetCore::start(config(dir, Vec::new())).await.unwrap();
    core.set_global_upload_limit(Some(300 * 1024)).await.unwrap();
    let root = dir.join("downloads").join("Distro");
    let files = vec![("disc.iso".to_string(), vec![1u8; 2_000_003]), ("notes.txt".to_string(), vec![2u8; 300_007])];
    for (n, b) in &files {
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(n), b).unwrap();
    }
    let out = dir.join("Distro.torrent");
    let c = core
        .create_torrent(CreateTorrentRequest {
            source: root.to_string_lossy().into_owned(),
            output: out.to_string_lossy().into_owned(),
            start_seeding: true,
            format: TorrentFormat::Hybrid,
            piece_size: Some(32 * 1024),
            ..Default::default()
        })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while core.torrent_creation(c).await.unwrap().state == CreationState::Hashing {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (core, std::fs::read(&out).unwrap(), files)
}

/// A feed server answering one document.
async fn feed_server(doc: Vec<u8>) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let doc = Arc::new(Mutex::new(HashMap::from([("/feed".to_string(), doc)])));
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let doc = doc.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = conn.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
                let body = doc.lock().unwrap().get(&path).cloned().unwrap_or_default();
                let status = if body.is_empty() { 404 } else { 200 };
                let out = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = conn.write_all(out.as_bytes()).await;
                let _ = conn.write_all(&body).await;
            });
        }
    });
    addr
}

fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
    let local = NaiveDateTime::new(NaiveDate::from_ymd_opt(y, mo, d).unwrap(), NaiveTime::from_hms_opt(h, mi, 0).unwrap());
    Berlin.from_local_datetime(&local).earliest().unwrap().timestamp()
}

/// The port the torrent engine listens on. libtorrent opens it a moment
/// after the engine starts, and says 0 until then (`listen_addr`: "once it
/// is known"): asked at once, a slow machine had no port yet.
async fn listening(core: &VoltGetCore) -> u16 {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(port) = core.torrent_listen_port().await {
            return port;
        }
        assert!(Instant::now() < deadline, "the torrent engine never listened");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait<T: PartialEq + std::fmt::Debug, F: std::future::Future<Output = T>>(what: &str, want: T, get: impl Fn() -> F) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let got = get().await;
        if got == want {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: {got:?}, wanted {want:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// IM-D.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn im_d_feed_category_alt_speed_limits_rename_map_and_restart() {
    let dir = scratch("d");
    let (seed, torrent, files) = maker(&dir.0.join("maker")).await;
    let port = listening(&seed).await;
    let info = voltget_torrent::TorrentInfo::from_bytes(&torrent).unwrap();
    let item = format!("<item><title>Distro 1.0 DVD</title><guid>d1</guid><link>magnet:?xt=urn:btih:{}</link></item>", info.info_hash);
    let feed_at = feed_server(format!("<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>F</title>{item}</channel></rss>").into_bytes()).await;
    let leech_dir = dir.0.join("leech");
    let core = VoltGetCore::start(config(&leech_dir, vec![SocketAddr::from(([127, 0, 0, 1], port))])).await.unwrap();

    // A category with its own caps and seeding rule; the alternative speed on
    // a schedule (inside its window now).
    let cat = core.add_category(CategoryInput { name: "Distros".into(), extensions: vec!["iso".into()], folder: None }).await.unwrap();
    let policy = TorrentCategoryPolicy { download_limit_bps: Some(600_000), upload_limit_bps: Some(30_000), seed_mode: Some(SeedMode::Forever), ..Default::default() };
    core.set_category_torrent_policy(&cat, Some(policy), false).await.unwrap();
    let now = at(2026, 10, 7, 10, 0);
    let window = SpeedWindow { days: [true; 7], from: 9 * 60, to: 17 * 60 };
    core.set_torrent_alt_speed_at(AltSpeed { mode: SpeedMode::Scheduled, download_bps: Some(900_000), upload_bps: Some(70_000), windows: vec![window], override_until: None }, now, &Berlin)
        .await
        .unwrap();

    // The feed adds it, into the category.
    let fid = core
        .add_rss_feed(RssFeedInput {
            name: "Distros".into(),
            url: format!("http://{feed_at}/feed"),
            every_minutes: 30,
            enabled: true,
            auto_download: true,
            rules: vec![RssRule { name: "dvd".into(), contains: vec!["dvd".into()], excludes: Vec::new(), enabled: true }],
            category: Some(cat.clone()),
            destination_dir: String::new(),
        })
        .await
        .unwrap();
    let added = core.check_rss_feed(fid).await.unwrap().added;
    assert_eq!(added.len(), 1);
    let id = added[0];
    assert_eq!(core.get_download(id).await.unwrap().summary.category, cat);
    // Its own connection limits; read back while it downloads.
    core.set_torrent_peer_limits(id, Some(9), Some(2)).await.unwrap();
    until(&core, id, "downloading", |s| s.state == DownloadState::Downloading && s.downloaded_bytes > 0).await;
    wait("its caps: the category's", Some((Some(600_000), Some(30_000))), || core.torrent_applied_rates(id)).await;
    wait("the sessions' limits: the alternative speed", vec![(Some(900_000), Some(70_000))], || core.torrent_session_rates()).await;
    let opts = core.torrent_applied_options(id).await.unwrap();
    assert_eq!((opts.max_connections, opts.max_uploads), (Some(9), Some(2)), "its own counts");
    // A file renamed while it downloads; none of the above undone.
    let details = core.get_download(id).await.unwrap().torrent.unwrap();
    let notes = details.files.iter().find(|f| f.path == "notes.txt").unwrap().index;
    core.rename_torrent_file(id, notes, "docs/README.txt".into()).await.unwrap();
    assert_eq!(core.torrent_applied_rates(id).await, Some((Some(600_000), Some(30_000))), "a rename keeps the caps");
    let opts = core.torrent_applied_options(id).await.unwrap();
    assert_eq!((opts.max_connections, opts.max_uploads), (Some(9), Some(2)), "and the counts");
    let map = core.torrent_piece_map(id, 32).await.unwrap().expect("a map");
    assert!(map.cells.len() <= 32 && map.totals.verified > 0, "{map:?}");
    // The window ends: the usual (no) limits; the torrent's own unchanged.
    core.apply_schedule_at(at(2026, 10, 7, 17, 0), &Berlin).await;
    wait("the sessions' limits: the usual", vec![(None, None)], || core.torrent_session_rates()).await;
    assert_eq!(core.torrent_applied_rates(id).await, Some((Some(600_000), Some(30_000))));

    // Complete: seeds by its category's rule; the files under their names.
    let done = until(&core, id, "seeding by its category's rule", |s| s.state == DownloadState::Completed && seeding(s)).await;
    let root = PathBuf::from(&done.destination);
    assert_eq!(listing(&root), vec![(files[0].0.clone(), files[0].1.clone()), ("docs/README.txt".to_string(), files[1].1.clone())]);
    assert_eq!(done.downloaded_bytes, (files[0].1.len() + files[1].1.len()) as u64, "counted once");
    core.shutdown().await.unwrap();

    // Restart: seeding again, renamed, its counts and caps given again, the
    // alternative speed decided from the new time, the feed not adding twice.
    let core = VoltGetCore::start(config(&leech_dir, vec![SocketAddr::from(([127, 0, 0, 1], port))])).await.unwrap();
    until(&core, id, "seeding again", seeding).await;
    core.apply_schedule_at(at(2026, 10, 8, 9, 30), &Berlin).await;
    wait("the alternative speed after the restart", vec![(Some(900_000), Some(70_000))], || core.torrent_session_rates()).await;
    wait("its caps after the restart", Some((Some(600_000), Some(30_000))), || core.torrent_applied_rates(id)).await;
    let opts = core.torrent_applied_options(id).await.unwrap();
    assert_eq!((opts.max_connections, opts.max_uploads), (Some(9), Some(2)));
    assert_eq!(listing(&root).len(), 2, "nothing fetched again");
    let c = core.check_rss_feed(fid).await.unwrap();
    assert_eq!((c.added.len(), c.already_seen), (0, 1));
    core.shutdown().await.unwrap();
    seed.shutdown().await.unwrap();
}

/// IM-E.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn im_e_rename_then_move_then_restart_seeds_from_the_new_place_under_the_new_name() {
    let dir = scratch("e");
    let (core, torrent, files) = maker(&dir.0.join("maker")).await;
    let job = core.list_downloads().await.into_iter().find(|d| d.torrent.is_some()).unwrap().id;
    until(&core, job, "seeding", seeding).await;
    let details = core.get_download(job).await.unwrap().torrent.unwrap();
    let notes = details.files.iter().find(|f| f.path == "notes.txt").unwrap().index;
    core.rename_torrent_file(job, notes, "docs/README.txt".into()).await.unwrap();
    let elsewhere = dir.0.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    core.move_torrent_data(job, elsewhere.to_string_lossy().into_owned()).await.unwrap();
    let root = elsewhere.join("Distro");
    let want = vec![(files[0].0.clone(), files[0].1.clone()), ("docs/README.txt".to_string(), files[1].1.clone())];
    assert_eq!(listing(&root), want, "moved, under its new name");
    assert!(!dir.0.join("maker").join("downloads").join("Distro").join("docs").exists(), "nothing left behind");
    until(&core, job, "seeding from the new place", seeding).await;
    core.shutdown().await.unwrap();
    let core = VoltGetCore::start(config(&dir.0.join("maker"), Vec::new())).await.unwrap();
    until(&core, job, "seeding again", seeding).await;
    // A peer gets the whole torrent from it, by the torrent's own names.
    let port = listening(&core).await;
    let peer = voltget_torrent::engine::TorrentEngine::start(voltget_torrent::engine::TorrentEngineConfig {
        state_dir: dir.0.join("peer-state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        fast_resume: false,
        local_test_swarm: true,
        initial_peers: vec![SocketAddr::from(([127, 0, 0, 1], port))],
        ..Default::default()
    })
    .await
    .unwrap();
    let out = dir.0.join("peer-out");
    let pid = peer.add(voltget_torrent::engine::AddSpec { torrent_bytes: torrent.into(), output_dir: out.clone(), ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while peer.snapshot(pid).map(|s| s.phase) != Some(voltget_torrent::engine::TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "the peer never got it: {:?}", peer.snapshot(pid));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(listing(&out), files, "exact, by its own names");
    assert_eq!(listing(&root), want, "nothing fetched again or moved back");
    peer.shutdown().await;
    core.shutdown().await.unwrap();
}
