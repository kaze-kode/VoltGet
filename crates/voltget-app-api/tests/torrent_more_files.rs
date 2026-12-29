// SPDX-License-Identifier: AGPL-3.0-only
//! A finished torrent given more of its files (S12 chain-1 finding): it
//! downloads them and finishes again, counting each byte once; while it seeds
//! the change is refused and nothing changes; a smaller choice changes nothing
//! about it being finished.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, FilePriority, InterfaceSource, TorrentPhase, TorrentRequest, VoltGetCore};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-tmore-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(29).wrapping_add(seed)).collect()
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

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, want: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if want(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {:?} {:?}", s.state, s.torrent.as_ref().map(|t| t.phase), s.error);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_torrent_given_more_files_downloads_them_and_finishes_again() {
    let dir = scratch("more");
    let (a, b, c) = (body(1, 300_001), body(2, 200_003), body(3, 100_007));
    let files: Vec<(Vec<String>, &[u8])> = vec![(vec!["a.bin".into()], &a), (vec!["sub".into(), "b.bin".into()], &b), (vec!["c.bin".into()], &c)];
    let torrent = voltget_torrent::testing::write_v1_with("Pack", &files, false, &[], false);
    let data = dir.0.join("seed");
    for (path, content) in &files {
        let p = path.iter().fold(data.join("Pack"), |acc, s| acc.join(s));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
    let seed = voltget_torrent::testing::plain_seed(&torrent, &data, None).await.unwrap();
    let core = start(&dir.0.join("leech"), vec![SocketAddr::from(([127, 0, 0, 1], seed.port))]).await;
    let info = voltget_torrent::TorrentInfo::from_bytes(&torrent).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(torrent.to_vec()), files: Some(vec![0]) });
    let id = core.create_download(req).await.unwrap();

    // Only a.bin, finished.
    let done = until(&core, id, "complete with a.bin", |s| s.state == DownloadState::Completed).await;
    assert_eq!(done.downloaded_bytes, a.len() as u64);
    let root = PathBuf::from(&done.destination);
    assert_eq!(std::fs::read(root.join("a.bin")).unwrap(), a);

    // Seeding: more files are refused and nothing changes.
    core.seed_torrent(id).await.unwrap();
    until(&core, id, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    let all = vec![FilePriority::Normal; 3];
    assert!(core.set_torrent_file_priorities(id, all.clone()).await.is_err(), "refused while it seeds");
    assert!(core.set_torrent_files(id, vec![0, 1, 2]).await.is_err(), "refused while it seeds");
    let shown = core.get_download(id).await.unwrap().torrent.unwrap().files;
    assert_eq!(shown.iter().filter(|f| f.selected).count(), 1, "nothing changed: {shown:?}");
    assert_eq!(core.get_download(id).await.unwrap().summary.state, DownloadState::Completed);

    // Stopped: now more is accepted, and it downloads again at once.
    core.stop_seeding(id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while core.set_torrent_file_priorities(id, all.clone()).await.is_err() {
        assert!(Instant::now() < deadline, "seeding never stopped");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let s = core.get_download(id).await.unwrap().summary;
    assert_ne!(s.state, DownloadState::Completed, "not finished while files it wants are missing");
    let done = until(&core, id, "complete again", |s| s.state == DownloadState::Completed).await;
    assert_eq!(std::fs::read(root.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(root.join("sub").join("b.bin")).unwrap(), b);
    assert_eq!(std::fs::read(root.join("c.bin")).unwrap(), c);
    assert_eq!(done.downloaded_bytes, (a.len() + b.len() + c.len()) as u64, "every byte counted once");

    // A smaller choice: still finished, nothing deleted.
    core.set_torrent_files(id, vec![0]).await.unwrap();
    assert_eq!(core.get_download(id).await.unwrap().summary.state, DownloadState::Completed);
    assert!(root.join("c.bin").exists());
    core.shutdown().await.unwrap();
    seed.session.close();
}

/// A file that was not chosen, chosen after VoltGet was closed and opened
/// again: what the engine kept of the earlier choice does not hold it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_chosen_after_a_restart_is_downloaded() {
    let dir = scratch("more-restart");
    let (a, b, c) = (body(1, 300_001), body(2, 200_003), body(3, 100_007));
    let files: Vec<(Vec<String>, &[u8])> = vec![(vec!["a.bin".into()], &a), (vec!["b.bin".into()], &b), (vec!["c.bin".into()], &c)];
    let torrent = voltget_torrent::testing::write_v1_with("Pack", &files, false, &[], false);
    let data = dir.0.join("seed");
    std::fs::create_dir_all(data.join("Pack")).unwrap();
    for (path, content) in &files {
        std::fs::write(data.join("Pack").join(&path[0]), content).unwrap();
    }
    let seed = voltget_torrent::testing::plain_seed(&torrent, &data, None).await.unwrap();
    let peers = vec![SocketAddr::from(([127, 0, 0, 1], seed.port))];
    let core = start(&dir.0.join("leech"), peers.clone()).await;
    let info = voltget_torrent::TorrentInfo::from_bytes(&torrent).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(torrent.to_vec()), files: Some(vec![0]) });
    let id = core.create_download(req).await.unwrap();
    let done = until(&core, id, "complete with a.bin", |s| s.state == DownloadState::Completed).await;
    let root = PathBuf::from(&done.destination);
    core.shutdown().await.unwrap();

    let core = start(&dir.0.join("leech"), peers).await;
    core.set_torrent_files(id, vec![0, 1, 2]).await.unwrap();
    until(&core, id, "complete again", |s| s.state == DownloadState::Completed).await;
    for (path, content) in &files {
        assert!(std::fs::read(root.join(&path[0])).unwrap() == *content, "{} is not whole", path[0]);
    }
    core.shutdown().await.unwrap();
    seed.session.close();
}
