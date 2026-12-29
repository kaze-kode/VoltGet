// SPDX-License-Identifier: AGPL-3.0-only
//! Moving a torrent's data (Torrent program S11 row 9), through the Core:
//! complete, part-way, running and seeding torrents; a destination already
//! taken; a file another program holds; a move stopped dead part-way (as a
//! crash leaves it) and finished after a restart, or moved back; a second
//! volume when one is named (`VOLTGET_SECOND_VOLUME_DIR`).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::torrent_move::{Mode, Point};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentPhase, TorrentRequest, VoltGetCore};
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

/// Starts it again whatever it was stopped in.
async fn go(core: &VoltGetCore, id: DownloadId) {
    match core.get_download(id).await.unwrap().summary.state {
        DownloadState::Queued => core.start_download(id).await.unwrap(),
        DownloadState::Completed | DownloadState::Downloading => {}
        _ => core.resume(id).await.unwrap(),
    }
}

/// MV-01: a complete torrent's folder moves whole; the job's destination
/// follows, and is kept over a restart; seeding from the new place, a peer
/// gets every byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_complete_torrent_moves_whole_and_seeds_from_its_new_place() {
    let dir = scratch("complete");
    let (s, addr, torrent) = seed(&dir.0, None).await;
    let core = start(&dir.0, vec![addr]).await;
    let id = add(&core, &torrent).await;
    until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    let old = destination(&core, id).await;
    let target = dir.0.join("elsewhere");
    core.move_torrent_data(id, target.to_string_lossy().into_owned()).await.unwrap();
    let new = destination(&core, id).await;
    assert_eq!(new, target.join("Pack"));
    exact_at(&new);
    nothing_at(&old);
    assert!(!old.exists(), "the emptied folder is gone");
    core.shutdown().await.unwrap();
    s.shutdown().await;

    let core = start(&dir.0, Vec::new()).await;
    assert_eq!(destination(&core, id).await, new, "kept over a restart");
    core.seed_torrent(id).await.unwrap();
    until(&core, id, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    let port = core.torrent_listen_port().await.unwrap();
    let peer = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("peer-state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        local_test_swarm: true,
        initial_peers: vec![SocketAddr::from(([127, 0, 0, 1], port))],
        ..Default::default()
    })
    .await
    .unwrap();
    let pid = peer.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("peer-out"), ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while peer.snapshot(pid).map(|s| s.phase) != Some(EnginePhase::Complete) {
        assert!(Instant::now() < deadline, "the peer never got it from the new place: {:?}", peer.snapshot(pid));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    exact_at(&dir.0.join("peer-out"));
    peer.shutdown().await;
    core.shutdown().await.unwrap();
}

/// MV-02 and MV-03: part-way — paused, or still running — it moves and
/// carries on from what it had verified (nothing fetched again), finishing
/// exact at the new place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_part_way_moves_and_carries_on_paused_or_running() {
    for running in [false, true] {
        let dir = scratch(if running { "running" } else { "paused" });
        let (s, addr, torrent) = seed(&dir.0, Some(256 * 1024)).await;
        let core = start(&dir.0, vec![addr]).await;
        let id = add(&core, &torrent).await;
        until(&core, id, "part-way", |s| s.downloaded_bytes >= 400_000).await;
        if !running {
            core.pause(id).await.unwrap();
            until(&core, id, "paused", |s| s.state == DownloadState::Paused).await;
        }
        let old = destination(&core, id).await;
        let had = core.get_download(id).await.unwrap().summary.downloaded_bytes;
        let target = dir.0.join("elsewhere");
        core.move_torrent_data(id, target.to_string_lossy().into_owned()).await.unwrap();
        let new = destination(&core, id).await;
        if !running {
            assert_eq!(core.get_download(id).await.unwrap().summary.state, DownloadState::Paused, "paused stays paused");
            core.resume(id).await.unwrap();
        }
        let done = until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
        exact_at(&new);
        assert!(!old.exists(), "running={running}: nothing left at the old place");
        let total: u64 = files().iter().map(|(_, d)| d.len() as u64).sum();
        assert_eq!(done.downloaded_bytes, total);
        let sent = s.snapshot(s.held()[0].0).unwrap().uploaded_bytes;
        assert!(sent < total + total / 3 && sent + had >= total, "running={running}: the seed sent {sent} bytes; {had} were verified before the move");
        core.shutdown().await.unwrap();
        s.shutdown().await;
    }
}

/// MV-04: seeding, it moves and seeds again from the new place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seeding_torrent_moves_and_seeds_again() {
    let dir = scratch("seeding");
    let (s, addr, torrent) = seed(&dir.0, None).await;
    let core = start(&dir.0, vec![addr]).await;
    let id = add(&core, &torrent).await;
    until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    s.shutdown().await;
    core.seed_torrent(id).await.unwrap();
    until(&core, id, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    core.move_torrent_data(id, dir.0.join("elsewhere").to_string_lossy().into_owned()).await.unwrap();
    until(&core, id, "seeding again", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    exact_at(&destination(&core, id).await);
    core.shutdown().await.unwrap();
}

/// MV-05 and MV-06: something already where the data would go, or a folder
/// moved into itself: refused, nothing moved, nothing replaced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_onto_something_or_into_itself_is_refused_and_nothing_moves() {
    let dir = scratch("refused");
    let (s, addr, torrent) = seed(&dir.0, None).await;
    let core = start(&dir.0, vec![addr]).await;
    let id = add(&core, &torrent).await;
    until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    let old = destination(&core, id).await;
    let target = dir.0.join("taken");
    std::fs::create_dir_all(target.join("Pack").join("sub")).unwrap();
    std::fs::write(target.join("Pack").join("sub").join("b.bin"), b"somebody else's").unwrap();
    assert!(core.move_torrent_data(id, target.to_string_lossy().into_owned()).await.is_err());
    assert_eq!(std::fs::read(target.join("Pack").join("sub").join("b.bin")).unwrap(), b"somebody else's", "never replaced");
    assert!(core.move_torrent_data(id, old.join("sub").to_string_lossy().into_owned()).await.is_err(), "into itself");
    assert!(core.move_torrent_data(id, "relative\\folder".into()).await.is_err());
    assert_eq!(destination(&core, id).await, old);
    exact_at(&old);
    assert_eq!(core.get_download(id).await.unwrap().summary.state, DownloadState::Completed);
    core.shutdown().await.unwrap();
    s.shutdown().await;
}

/// MV-07: a file another program holds open stops the move part-way: each
/// file is whole in one place, the torrent will not run until the move is
/// finished, and it finishes once the file is let go.
// Windows only: Linux has no share modes, so another program holding a
// file open never stops a rename or a move there (Linux port plan, L1).
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_in_use_stops_the_move_and_the_torrent_waits_for_it_to_finish() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = scratch("inuse");
    let (s, addr, torrent) = seed(&dir.0, None).await;
    let core = start(&dir.0, vec![addr]).await;
    let id = add(&core, &torrent).await;
    until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    let old = destination(&core, id).await;
    let target = dir.0.join("elsewhere");
    let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(old.join("sub").join("b.bin")).unwrap();
    let err = core.move_torrent_data(id, target.to_string_lossy().into_owned()).await.unwrap_err();
    assert!(err.to_string().contains("in use"), "{err}");
    assert!(target.join("Pack").join("a.bin").exists() && old.join("sub").join("b.bin").exists(), "part-way: each file whole in one place");
    assert!(core.seed_torrent(id).await.is_err(), "it does not run until the move is finished");
    assert!(core.move_torrent_data(id, dir.0.join("third").to_string_lossy().into_owned()).await.is_err(), "nor is it moved anywhere else meanwhile");
    drop(held);
    core.seed_torrent(id).await.unwrap();
    until(&core, id, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    assert_eq!(destination(&core, id).await, target.join("Pack"));
    exact_at(&target.join("Pack"));
    assert!(!old.exists());
    core.shutdown().await.unwrap();
    s.shutdown().await;
}

/// MV-08 and MV-09: stopped dead part-way (as a crash leaves it: a copy
/// placed, its original not yet removed), then VoltGet restarts. Starting the
/// torrent finishes the move first — never a torrent reading from two places
/// — and it completes exact. Or the move is undone: everything back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_stopped_dead_is_finished_after_a_restart_or_moved_back() {
    // The last as a crash leaves it: nothing says that what is at the new
    // place is the torrent's own.
    for (undo, crash) in [(false, false), (true, false), (false, true)] {
        let dir = scratch(if undo { "undo" } else if crash { "crash" } else { "finish" });
        let (s, addr, torrent) = seed(&dir.0, Some(256 * 1024)).await;
        let core = start(&dir.0, vec![addr]).await;
        let id = add(&core, &torrent).await;
        until(&core, id, "part-way", |s| s.downloaded_bytes >= 300_000).await;
        core.pause(id).await.unwrap();
        until(&core, id, "paused", |s| s.state == DownloadState::Paused).await;
        let old = destination(&core, id).await;
        let target = dir.0.join("elsewhere");
        let store = dir.0.join("state").join("voltget-jobs.json");
        let list = || serde_json::from_slice::<serde_json::Value>(&std::fs::read(&store).unwrap()).unwrap();
        let owned = list()["jobs"][0]["owned"].clone();
        let finished = core.move_torrent_data_for_test(id, target.to_string_lossy().into_owned(), Mode::Copy, Some(Point::Placed(1))).await.unwrap();
        assert!(!finished, "stopped where asked");
        core.shutdown().await.unwrap();
        if crash {
            let mut now = list();
            assert!(now["jobs"][0]["owned"] != owned && owned.is_array(), "what it had moved was written down");
            now["jobs"][0]["owned"] = owned;
            std::fs::write(&store, serde_json::to_vec(&now).unwrap()).unwrap();
        }

        let core = start(&dir.0, vec![addr]).await;
        assert_eq!(destination(&core, id).await, old, "not the job's until it has finished");
        if undo {
            core.cancel_torrent_move(id).await.unwrap();
            assert_eq!(destination(&core, id).await, old);
            assert!(!target.join("Pack").exists() || std::fs::read_dir(target.join("Pack")).map(|mut d| d.next().is_none()).unwrap_or(true), "everything back");
        }
        go(&core, id).await;
        let done = until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
        let at = destination(&core, id).await;
        assert_eq!(at, if undo { old.clone() } else { target.join("Pack") });
        exact_at(&at);
        if !undo {
            assert!(!old.exists(), "nothing left at the old place");
        }
        let total: u64 = files().iter().map(|(_, d)| d.len() as u64).sum();
        assert_eq!(done.downloaded_bytes, total);
        core.shutdown().await.unwrap();
        s.shutdown().await;
    }
}

/// MV-10: a one-file torrent's file moves on its own (its folder, the user's
/// Downloads, stays).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_one_file_torrent_moves_its_file_and_leaves_the_folder() {
    let dir = scratch("single");
    let content = body(9, 900_011);
    let made = voltget_torrent::testing::make_single_file_torrent(&dir.0.join("seed"), "film.bin", &content).await.unwrap();
    let e = TorrentEngine::start(TorrentEngineConfig { state_dir: dir.0.join("seed-state"), dht: false, local_discovery: false, disable_trackers: true, local_test_swarm: true, ..Default::default() })
        .await
        .unwrap();
    let sid = e.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: made.data_dir.clone(), ..Default::default() }).await.unwrap();
    while e.snapshot(sid).map(|s| s.phase) != Some(EnginePhase::Complete) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let core = start(&dir.0, vec![SocketAddr::from(([127, 0, 0, 1], e.listen_addr().unwrap().port()))]).await;
    let id = add(&core, &made.bytes).await;
    until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    let old = destination(&core, id).await;
    core.move_torrent_data(id, dir.0.join("films").to_string_lossy().into_owned()).await.unwrap();
    let new = destination(&core, id).await;
    assert_eq!(new, dir.0.join("films").join("film.bin"));
    assert!(std::fs::read(&new).unwrap() == content);
    assert!(!old.exists() && old.parent().unwrap().exists(), "the file went; its folder stayed");
    core.shutdown().await.unwrap();
    e.shutdown().await;
}

/// MV-11: to another volume (copy, forced to the disk, original removed only
/// after), when the run names a folder on one (`VOLTGET_SECOND_VOLUME_DIR`).
/// Without it, skipped (and reported as not run).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_to_another_volume_copies_then_removes() {
    let Ok(second) = std::env::var("VOLTGET_SECOND_VOLUME_DIR") else {
        eprintln!("MV-11 NOT RUN: VOLTGET_SECOND_VOLUME_DIR is not set");
        return;
    };
    let second = PathBuf::from(second).join(format!("voltget-move-{}", std::process::id()));
    let dir = scratch("volume");
    assert_ne!(dir.0.components().next(), second.components().next(), "the folder named must be on another volume");
    let (s, addr, torrent) = seed(&dir.0, None).await;
    let core = start(&dir.0, vec![addr]).await;
    let id = add(&core, &torrent).await;
    until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    let old = destination(&core, id).await;
    let before = std::fs::metadata(old.join("a.bin")).unwrap().modified().unwrap();
    core.move_torrent_data(id, second.to_string_lossy().into_owned()).await.unwrap();
    let new = destination(&core, id).await;
    exact_at(&new);
    assert!(!old.exists());
    assert_eq!(std::fs::metadata(new.join("a.bin")).unwrap().modified().unwrap(), before, "its time kept across volumes");
    // Seeds from there after a restart without checking everything again.
    core.shutdown().await.unwrap();
    s.shutdown().await;
    let core = start(&dir.0, Vec::new()).await;
    core.seed_torrent(id).await.unwrap();
    until(&core, id, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    eprintln!("MV-11 RUN: {} -> {}", old.display(), new.display());
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&second);
}
