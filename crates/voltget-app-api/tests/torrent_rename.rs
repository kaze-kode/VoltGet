// SPDX-License-Identifier: AGPL-3.0-only
//! Renaming a torrent's files at the Core (Torrent program S12 row 4): live
//! while it seeds (libtorrent renames the file it holds open), on disk by the
//! Core while it is stopped, kept over a restart, never over anything, and a
//! rename VoltGet did not see finish settled from the disk before it runs.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::torrent_rename::RenamePoint;
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, CreateTorrentRequest, CreationState, DownloadId, DownloadState, FilePriority, InterfaceSource, TorrentCreation,
    TorrentFormat, TorrentPhase, TorrentRequest, VoltGetCore,
};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-trename-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(67).wrapping_add(seed)).collect()
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Every file under `root`, its exact name (letter case included) and bytes.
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

async fn start(dir: &Path) -> VoltGetCore {
    VoltGetCore::start(config(dir, Vec::new())).await.unwrap()
}

async fn until_made(core: &VoltGetCore, id: u64) -> TorrentCreation {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let c = core.torrent_creation(id).await.unwrap();
        if c.state != CreationState::Hashing {
            return c;
        }
        assert!(Instant::now() < deadline, "never finished: {c:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, want: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(90);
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

/// Each file shown: (index, path now, the torrent's own path when renamed).
async fn files(core: &VoltGetCore, job: DownloadId) -> Vec<(usize, String, Option<String>)> {
    core.get_download(job).await.unwrap().torrent.unwrap().files.into_iter().map(|f| (f.index, f.path, f.original_path)).collect()
}

async fn index_of(core: &VoltGetCore, job: DownloadId, path: &str) -> usize {
    files(core, job).await.into_iter().find(|(_, p, _)| p == path).unwrap_or_else(|| panic!("no file {path}")).0
}

/// A peer that can reach only VoltGet downloads the whole torrent from it, by
/// the torrent's own names: what VoltGet seeds is exact.
async fn leech(core: &VoltGetCore, torrent: &[u8], dir: &Path, tag: &str) -> PathBuf {
    let port = core.torrent_listen_port().await.expect("listening");
    let peer = voltget_torrent::engine::TorrentEngine::start(voltget_torrent::engine::TorrentEngineConfig {
        state_dir: dir.join(format!("{tag}-state")),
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
    let out = dir.join(format!("{tag}-out"));
    std::fs::create_dir_all(&out).unwrap();
    let id = peer
        .add(voltget_torrent::engine::AddSpec { torrent_bytes: torrent.to_vec().into(), output_dir: out.clone(), ..Default::default() })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while peer.snapshot(id).map(|s| s.phase) != Some(voltget_torrent::engine::TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "{tag}: the peer never got the torrent: {:?}", peer.snapshot(id));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    peer.shutdown().await;
    out
}

struct Pack {
    root: PathBuf,
    torrent: Vec<u8>,
    a: Vec<u8>,
    b: Vec<u8>,
    c: Vec<u8>,
}

/// A folder of three files (one in a subfolder), shared at once.
async fn shared(core: &VoltGetCore, dir: &Path) -> (DownloadId, Pack) {
    let root = dir.join("downloads").join("Pack");
    let (a, b, c) = (body(1, 300_001), body(2, 200_003), body(3, 100_007));
    write(&root.join("a.bin"), &a);
    write(&root.join("sub").join("b.bin"), &b);
    write(&root.join("c.bin"), &c);
    let out = dir.join("Pack.torrent");
    let id = core
        .create_torrent(CreateTorrentRequest {
            source: root.to_string_lossy().into_owned(),
            output: out.to_string_lossy().into_owned(),
            piece_size: Some(32 * 1024),
            start_seeding: true,
            format: TorrentFormat::Hybrid,
            ..Default::default()
        })
        .await
        .unwrap();
    let job = until_made(core, id).await.download.expect("shared");
    until(core, job, "seeding", seeding).await;
    (job, Pack { torrent: std::fs::read(&out).unwrap(), root, a, b, c })
}

/// RN-01..03: renamed while it seeds — into a folder of its own, and by
/// letter case only — the files move on disk, the list shows both names, a
/// peer still gets the whole torrent exact; after a restart it seeds them from
/// their new places.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seeding_torrents_files_are_renamed_live_and_kept_over_a_restart() {
    let dir = scratch("live");
    let core = start(&dir.0).await;
    let (job, p) = shared(&core, &dir.0).await;
    let a = index_of(&core, job, "a.bin").await;
    let c = index_of(&core, job, "c.bin").await;
    core.rename_torrent_file(job, a, "Renamed/z.bin".into()).await.unwrap();
    core.rename_torrent_file(job, c, "C.bin".into()).await.unwrap();
    let want = vec![("C.bin".to_string(), p.c.clone()), ("Renamed/z.bin".to_string(), p.a.clone()), ("sub/b.bin".to_string(), p.b.clone())];
    assert_eq!(listing(&p.root), want, "moved on disk, letter case included, nothing else");
    let shown = files(&core, job).await;
    assert!(shown.contains(&(a, "Renamed/z.bin".into(), Some("a.bin".into()))), "{shown:?}");
    assert!(shown.contains(&(c, "C.bin".into(), Some("c.bin".into()))), "{shown:?}");
    let got = leech(&core, &p.torrent, &dir.0, "live").await;
    assert_eq!(std::fs::read(got.join("a.bin")).unwrap(), p.a, "seeded from its new place");
    assert_eq!(std::fs::read(got.join("c.bin")).unwrap(), p.c);
    core.shutdown().await.unwrap();

    let core = start(&dir.0).await;
    until(&core, job, "seeding again", seeding).await;
    assert_eq!(listing(&p.root), want, "nothing moved back, nothing fetched again");
    let got = leech(&core, &p.torrent, &dir.0, "restarted").await;
    assert_eq!(std::fs::read(got.join("a.bin")).unwrap(), p.a);
    // Back to its own name: shown as never renamed.
    core.rename_torrent_file(job, a, "a.bin".into()).await.unwrap();
    assert!(files(&core, job).await.contains(&(a, "a.bin".into(), None)));
    assert!(p.root.join("a.bin").exists() && !p.root.join("Renamed").join("z.bin").exists());
    core.shutdown().await.unwrap();
}

/// RN-04/05: a rename that would take the place of anything, or is not a
/// name a file may have, is refused, and nothing changes on disk or in the
/// list.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_onto_anything_or_to_no_proper_name_is_refused_and_nothing_changes() {
    let dir = scratch("refuse");
    let core = start(&dir.0).await;
    let (job, p) = shared(&core, &dir.0).await;
    write(&p.root.join("someone.txt"), b"not the torrent's");
    let before = (listing(&p.root), files(&core, job).await);
    let a = index_of(&core, job, "a.bin").await;
    for bad in [
        "sub/b.bin", "SUB/B.BIN", "sub", "c.bin/x.bin", "someone.txt", "../a.bin", "x/../../a.bin", "C:\\a.bin", "\\\\server\\share\\a.bin", "/a.bin", "CON",
        "nul.txt", "a?.bin", "a<b", "trailing.", "trailing ", "", "a//b.bin",
    ] {
        let r = core.rename_torrent_file(job, a, bad.into()).await;
        assert!(r.is_err(), "{bad:?} was accepted");
    }
    assert!(core.rename_torrent_file(job, 99, "x.bin".into()).await.is_err(), "no such file");
    // Something not the torrent's on disk: refused by VoltGet up front, saying
    // why (never left to the move under it to fail after a journal entry).
    match core.rename_torrent_file(job, a, "someone.txt".into()).await {
        Err(voltget_app_api::CoreApiError::InvalidRequest(why)) => assert!(why.contains("never replaced"), "{why}"),
        other => panic!("not refused up front: {other:?}"),
    }
    assert_eq!((listing(&p.root), files(&core, job).await), before, "nothing changed");
    core.shutdown().await.unwrap();
}

/// RN-06/07: a stopped torrent's file is renamed by the Core on disk. One
/// stopped dead after the file moved (as a crash would leave it) is found done
/// when it next seeds; one stopped dead before is found not done. Either way
/// it seeds exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_voltget_did_not_see_finish_is_settled_from_the_disk() {
    let dir = scratch("settle");
    let core = start(&dir.0).await;
    let (job, p) = shared(&core, &dir.0).await;
    core.stop_seeding(job).await.unwrap();
    until(&core, job, "stopped", |s| !seeding(s)).await;
    core.shutdown().await.unwrap();

    let core = start(&dir.0).await;
    assert_eq!(core.get_download(job).await.unwrap().summary.state, DownloadState::Completed);
    assert!(core.torrent_applied_options(job).await.is_none(), "the engine does not hold it");
    let a = index_of(&core, job, "a.bin").await;
    let b = index_of(&core, job, "sub/b.bin").await;
    // Moved, not recorded: VoltGet "stopped" there.
    assert!(!core.rename_torrent_file_for_test(job, a, "x/a2.bin".into(), Some(RenamePoint::Renamed)).await.unwrap());
    assert!(p.root.join("x").join("a2.bin").exists() && !p.root.join("a.bin").exists(), "moved on disk");
    assert!(files(&core, job).await.contains(&(a, "a.bin".into(), None)), "not yet recorded");
    // Journalled, not moved.
    assert!(!core.rename_torrent_file_for_test(job, b, "y.bin".into(), Some(RenamePoint::Journalled)).await.unwrap());
    assert!(p.root.join("sub").join("b.bin").exists() && !p.root.join("y.bin").exists());
    core.shutdown().await.unwrap();

    let core = start(&dir.0).await;
    core.seed_torrent(job).await.unwrap();
    until(&core, job, "seeding", seeding).await;
    let shown = files(&core, job).await;
    assert!(shown.contains(&(a, "x/a2.bin".into(), Some("a.bin".into()))), "found done: {shown:?}");
    assert!(shown.contains(&(b, "sub/b.bin".into(), None)), "found not done: {shown:?}");
    assert_eq!(
        listing(&p.root),
        vec![("c.bin".to_string(), p.c.clone()), ("sub/b.bin".to_string(), p.b.clone()), ("x/a2.bin".to_string(), p.a.clone())],
        "nothing lost, nothing doubled"
    );
    let got = leech(&core, &p.torrent, &dir.0, "settled").await;
    assert_eq!(std::fs::read(got.join("a.bin")).unwrap(), p.a);
    assert_eq!(std::fs::read(got.join("sub").join("b.bin")).unwrap(), p.b);
    // Stopped by hand, the Core renames it itself; seeding again finds it.
    core.stop_seeding(job).await.unwrap();
    until(&core, job, "stopped", |s| !seeding(s)).await;
    core.rename_torrent_file(job, b, "y.bin".into()).await.unwrap();
    assert!(p.root.join("y.bin").exists() && !p.root.join("sub").join("b.bin").exists());
    core.seed_torrent(job).await.unwrap();
    until(&core, job, "seeding", seeding).await;
    let got = leech(&core, &p.torrent, &dir.0, "stopped-rename").await;
    assert_eq!(std::fs::read(got.join("sub").join("b.bin")).unwrap(), p.b);
    core.shutdown().await.unwrap();
}

/// RN-08: renamed while it downloads, before the file was chosen: chosen
/// later, it lands under its new name; the rest under their own. A
/// single-file torrent's file is given another name (its destination follows),
/// never another folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_renamed_before_it_is_chosen_downloads_under_its_new_name() {
    let dir = scratch("download");
    let maker = start(&dir.0.join("maker")).await;
    let (_, p) = shared(&maker, &dir.0.join("maker")).await;
    let port = maker.torrent_listen_port().await.unwrap();
    maker.set_global_upload_limit(Some(512 * 1024)).await.unwrap();
    let core = VoltGetCore::start(config(&dir.0.join("leech"), vec![SocketAddr::from(([127, 0, 0, 1], port))])).await.unwrap();
    let info = voltget_torrent::TorrentInfo::from_bytes(&p.torrent).unwrap();
    let idx = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(p.torrent.clone()), files: Some(vec![idx("a.bin")]) });
    let id = core.create_download(req).await.unwrap();
    until(&core, id, "downloading", |s| s.state == DownloadState::Downloading && s.downloaded_bytes > 0).await;
    core.rename_torrent_file(id, idx("sub/b.bin"), "later/b2.bin".into()).await.unwrap();
    let shown = files(&core, id).await;
    let all: Vec<FilePriority> = shown.iter().map(|_| FilePriority::Normal).collect();
    core.set_torrent_file_priorities(id, all).await.unwrap();
    let done = until(&core, id, "complete", |s| s.state == DownloadState::Completed).await;
    let root = PathBuf::from(&done.destination);
    assert_eq!(
        listing(&root),
        vec![("a.bin".to_string(), p.a.clone()), ("c.bin".to_string(), p.c.clone()), ("later/b2.bin".to_string(), p.b.clone())],
        "under its new name; nothing under the old"
    );
    let total = (p.a.len() + p.b.len() + p.c.len()) as u64;
    assert_eq!(done.downloaded_bytes, total, "counted once");
    core.shutdown().await.unwrap();

    // Single file.
    let solo_dir = dir.0.join("maker").join("downloads").join("Solo");
    write(&solo_dir.join("solo.bin"), &body(9, 70_001));
    let out = dir.0.join("Solo.torrent");
    let c = maker
        .create_torrent(CreateTorrentRequest {
            source: solo_dir.join("solo.bin").to_string_lossy().into_owned(),
            output: out.to_string_lossy().into_owned(),
            start_seeding: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let solo = until_made(&maker, c).await.download.expect("shared");
    until(&maker, solo, "seeding", seeding).await;
    assert!(maker.rename_torrent_file(solo, 0, "d/solo.bin".into()).await.is_err(), "not into a folder");
    maker.rename_torrent_file(solo, 0, "solo2.bin".into()).await.unwrap();
    let s = maker.get_download(solo).await.unwrap().summary;
    assert_eq!(PathBuf::from(&s.destination), solo_dir.join("solo2.bin"), "the destination is the file");
    assert!(solo_dir.join("solo2.bin").exists() && !solo_dir.join("solo.bin").exists());
    maker.shutdown().await.unwrap();
}
