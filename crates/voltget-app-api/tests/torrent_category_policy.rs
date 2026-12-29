// SPDX-License-Identifier: AGPL-3.0-only
//! Per-category torrent policies at the Core (Torrent program S12 row 6):
//! caps and the seeding rule a category gives its torrents, read back from
//! libtorrent; the torrent's own choice first, then its category's, then the
//! global settings; a category's new rules reach its existing torrents only
//! when asked, a running one's caps live; kept over a restart.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::categories::{CategoryInput, TorrentCategoryPolicy};
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, CreateTorrentRequest, CreationState, DownloadId, DownloadState, InterfaceSource, SeedMode, TorrentPhase, TorrentRequest,
    VoltGetCore,
};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-tcatpol-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn config(dir: &Path, peers: Vec<SocketAddr>) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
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

/// What libtorrent holds for a download's torrent, once the engine holds it.
async fn rates(core: &VoltGetCore, id: DownloadId) -> (Option<u64>, Option<u64>) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(r) = core.torrent_applied_rates(id).await {
            return r;
        }
        assert!(Instant::now() < deadline, "the engine never held it");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_rates(core: &VoltGetCore, id: DownloadId, want: (Option<u64>, Option<u64>)) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while rates(core, id).await != want {
        assert!(Instant::now() < deadline, "never {want:?}: {:?}", rates(core, id).await);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A maker sharing `n` single files, slowly; the torrents.
async fn maker(dir: &Path, n: usize) -> (VoltGetCore, Vec<Vec<u8>>) {
    let core = VoltGetCore::start(config(dir, Vec::new())).await.unwrap();
    core.set_global_upload_limit(Some(150 * 1024)).await.unwrap();
    let mut torrents = Vec::new();
    for i in 0..n {
        let src = dir.join("downloads").join(format!("f{i}.iso"));
        std::fs::write(&src, (0..1_500_000usize).map(|x| (x as u8).wrapping_mul(13).wrapping_add(i as u8)).collect::<Vec<u8>>()).unwrap();
        let out = dir.join(format!("f{i}.torrent"));
        let c = core
            .create_torrent(CreateTorrentRequest {
                source: src.to_string_lossy().into_owned(),
                output: out.to_string_lossy().into_owned(),
                start_seeding: true,
                ..Default::default()
            })
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while core.torrent_creation(c).await.unwrap().state == CreationState::Hashing {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        torrents.push(std::fs::read(&out).unwrap());
    }
    (core, torrents)
}

async fn add(core: &VoltGetCore, torrent: &[u8], category: Option<&str>, own_cap: Option<u64>) -> DownloadId {
    let info = voltget_torrent::TorrentInfo::from_bytes(torrent).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(torrent.to_vec()), files: None });
    req.category = category.map(str::to_string);
    req.policy.limit_bps = own_cap;
    core.create_download(req).await.unwrap()
}

/// CP-01..04.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_categorys_rules_come_after_the_torrents_own_and_before_the_global_ones() {
    let dir = scratch("precedence");
    let (seed, torrents) = maker(&dir.0.join("maker"), 4).await;
    let port = seed.torrent_listen_port().await.unwrap();
    let core = VoltGetCore::start(config(&dir.0.join("leech"), vec![SocketAddr::from(([127, 0, 0, 1], port))])).await.unwrap();
    let linux = core.add_category(CategoryInput { name: "Linux".into(), extensions: vec!["iso".into()], folder: None }).await.unwrap();
    let policy = TorrentCategoryPolicy { download_limit_bps: Some(300_000), upload_limit_bps: Some(40_000), seed_mode: Some(SeedMode::Forever), ..Default::default() };
    core.set_category_torrent_policy(&linux, Some(policy), false).await.unwrap();

    // CP-01: the category's caps; the torrent's own cap first; none of either.
    let in_cat = add(&core, &torrents[0], Some(&linux), None).await;
    let own = add(&core, &torrents[1], Some(&linux), Some(500_000)).await;
    let other = add(&core, &torrents[2], Some("documents"), None).await;
    assert_eq!(rates(&core, in_cat).await, (Some(300_000), Some(40_000)), "the category's");
    assert_eq!(rates(&core, own).await, (Some(500_000), Some(40_000)), "its own download cap first, the category's upload cap");
    assert_eq!(rates(&core, other).await, (None, None), "no rules of its own: the global ones (the session's)");

    // CP-02: new rules, not applied to existing torrents: a running one keeps
    // what it took; one added now takes the new ones.
    let slower = TorrentCategoryPolicy { download_limit_bps: Some(100_000), ..policy };
    core.set_category_torrent_policy(&linux, Some(slower), false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rates(&core, in_cat).await, (Some(300_000), Some(40_000)), "kept");
    let later = add(&core, &torrents[3], Some(&linux), None).await;
    assert_eq!(rates(&core, later).await, (Some(100_000), Some(40_000)), "a new one takes the new rules");
    // Applied to existing torrents: live, the torrent's own cap still first.
    core.set_category_torrent_policy(&linux, Some(slower), true).await.unwrap();
    wait_rates(&core, in_cat, (Some(100_000), Some(40_000))).await;
    assert_eq!(rates(&core, own).await, (Some(500_000), Some(40_000)), "its own cap is its own");
    assert_eq!(rates(&core, other).await, (None, None), "another category's torrent is untouched");

    // CP-03: the seeding rule. Global: stop at once (the default); the
    // category's: seed until stopped. Uncapped now, so they finish.
    let fast = TorrentCategoryPolicy { download_limit_bps: None, upload_limit_bps: None, ..slower };
    core.set_category_torrent_policy(&linux, Some(fast), true).await.unwrap();
    until(&core, in_cat, "seeding by its category's rule", |s| s.state == DownloadState::Completed && s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    let done = until(&core, other, "complete", |s| s.state == DownloadState::Completed).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let other_now = core.get_download(other).await.unwrap().summary;
    assert!(other_now.torrent.as_ref().is_some_and(|t| t.phase != TorrentPhase::Seeding), "the global rule: no seeding: {:?}", done.torrent);
    core.shutdown().await.unwrap();

    // CP-04: kept over a restart (the category's rules and what each took).
    let core = VoltGetCore::start(config(&dir.0.join("leech"), vec![SocketAddr::from(([127, 0, 0, 1], port))])).await.unwrap();
    let kept = core.snapshot().await.categories.into_iter().find(|c| c.id == linux).unwrap();
    assert_eq!(kept.torrent, Some(fast));
    until(&core, in_cat, "seeding again", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    assert!(core.set_category_torrent_policy(&linux, Some(TorrentCategoryPolicy { seed_ratio_x100: Some(0), ..fast }), false).await.is_err(), "a ratio of 0");
    assert!(core.set_category_torrent_policy("custom-99", None, false).await.is_err(), "no such category");
    core.shutdown().await.unwrap();
    seed.shutdown().await.unwrap();
}
