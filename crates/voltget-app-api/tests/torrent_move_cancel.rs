// SPDX-License-Identifier: AGPL-3.0-only
//! GUI-059: a torrent data move can be cancelled while it runs. It stops
//! between files and everything goes back where it was (never half here,
//! half there), and the torrent finishes exact at its old place.
//!
//! Its own test binary: it slows every move step (a process-wide test hook).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentRequest, VoltGetCore};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase as EnginePhase};
use voltget_torrent::testing::make_torrent;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-tmove-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(29).wrapping_add(seed) ^ (i >> 11) as u8).collect()
}

fn files() -> Vec<(&'static str, Vec<u8>)> {
    vec![("a.bin", body(1, 600_001)), ("sub/b.bin", body(2, 700_003)), ("sub/deeper/c.bin", body(3, 50_007))]
}

async fn start(dir: &Path, peers: Vec<SocketAddr>) -> VoltGetCore {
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
    VoltGetCore::start(cfg).await.unwrap()
}

/// A seed (VoltGet's engine) on 127.0.0.1 of the folder torrent "Pack".
async fn seed(dir: &Path, upload_bps: Option<u64>) -> (TorrentEngine, SocketAddr, bytes::Bytes) {
    let made = make_torrent(&dir.join("seed"), "Pack", &files()).await.unwrap();
    let e = TorrentEngine::start(TorrentEngineConfig { state_dir: dir.join("seed-state"), dht: false, local_discovery: false, disable_trackers: true, local_test_swarm: true, ..Default::default() })
        .await
        .unwrap();
    let id = e.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: made.data_dir.clone(), upload_limit_bps: upload_bps, ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).map(|s| s.phase) != Some(EnginePhase::Complete) {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], e.listen_addr().unwrap().port()));
    (e, addr, made.bytes)
}

async fn add(core: &VoltGetCore, torrent: &[u8]) -> DownloadId {
    let info = voltget_torrent::TorrentInfo::from_bytes(torrent).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(torrent.to_vec()), files: None });
    core.create_download(req).await.unwrap()
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, want: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if want(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {:?} {:?}", s.state, s.torrent.as_ref().map(|t| t.phase), s.error.as_ref().map(|e| (&e.code, &e.message)));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn exact_at(root: &Path) {
    for (rel, data) in files() {
        assert!(std::fs::read(root.join(rel)).unwrap() == data, "{rel} at {}", root.display());
    }
}

fn nothing_at(root: &Path) {
    for (rel, _) in files() {
        assert!(!root.join(rel).exists(), "{rel} left at {}", root.display());
    }
}

async fn destination(core: &VoltGetCore, id: DownloadId) -> PathBuf {
    PathBuf::from(core.get_download(id).await.unwrap().summary.destination)
}


#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_cancelled_while_it_runs_goes_back_whole() {
    let dir = scratch("cancel-live");
    let (s, addr, torrent) = seed(&dir.0, None).await;
    let core = Arc::new(start(&dir.0, vec![addr]).await);
    let id = add(&core, &torrent).await;
    until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    let old = destination(&core, id).await;
    let target = dir.0.join("elsewhere");
    // Each step of the move takes a while: it is still running when cancelled.
    voltget_app_api::torrent_move::slow_moves_for_test(300);
    let moving = {
        let core = core.clone();
        let to = target.to_string_lossy().into_owned();
        tokio::spawn(async move { core.move_torrent_data(id, to).await })
    };
    tokio::time::sleep(Duration::from_millis(450)).await;
    core.cancel_torrent_move(id).await.unwrap();
    voltget_app_api::torrent_move::slow_moves_for_test(0);
    let said = moving.await.unwrap();
    assert!(said.is_err(), "the move says it was cancelled");
    assert_eq!(destination(&core, id).await, old, "the job's place is the old one");
    exact_at(&old);
    nothing_at(&target.join("Pack"));
    // Nothing is left half-way: a second cancel has nothing to move back.
    assert!(core.cancel_torrent_move(id).await.is_err());
    s.shutdown().await;
}
