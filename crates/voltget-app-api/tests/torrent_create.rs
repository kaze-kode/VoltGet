// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent Creator at the Core (Torrent program S11): make a `.torrent`,
//! save it without replacing anything, and share it at once from the files
//! where they are.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CreateTorrentRequest, CreationState, DownloadId, DownloadState, InterfaceSource, TorrentCreation, TorrentFormat, TorrentPhase,
    VoltGetCore,
};
use voltget_torrent::TorrentInfo;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-tcreate-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(59).wrapping_add(seed)).collect()
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Every file under `root` with its SHA-256 and modified time.
fn fingerprint(root: &Path) -> Vec<(String, String, Option<std::time::SystemTime>)> {
    use sha2::Digest;
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let h = hex::encode(sha2::Sha256::digest(std::fs::read(&p).unwrap()));
                out.push((p.strip_prefix(root).unwrap().to_string_lossy().into_owned(), h, std::fs::metadata(&p).unwrap().modified().ok()));
            }
        }
    }
    out.sort();
    out
}

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    VoltGetCore::start(cfg).await.unwrap()
}

fn req(source: &Path, output: &Path) -> CreateTorrentRequest {
    CreateTorrentRequest {
        source: source.to_string_lossy().into_owned(),
        output: output.to_string_lossy().into_owned(),
        piece_size: Some(32 * 1024),
        ..Default::default()
    }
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

/// A peer that can reach only VoltGet downloads the torrent from it.
async fn leech(core: &VoltGetCore, torrent: &[u8], dir: &Path) -> PathBuf {
    let port = core.torrent_listen_port().await.expect("listening");
    let peer = voltget_torrent::engine::TorrentEngine::start(voltget_torrent::engine::TorrentEngineConfig {
        state_dir: dir.join("peer-state"),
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
    let out = dir.join("peer-out");
    std::fs::create_dir_all(&out).unwrap();
    let id = peer
        .add(voltget_torrent::engine::AddSpec {
            torrent_bytes: torrent.to_vec().into(),
            output_dir: out.clone(),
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
        })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while peer.snapshot(id).map(|s| s.phase) != Some(voltget_torrent::engine::TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "the peer never got the torrent: {:?}", peer.snapshot(id));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    peer.shutdown().await;
    out
}

/// Made and saved, not shared: the file is the torrent of those files, and
/// nothing is added to VoltGet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_is_made_and_saved_without_being_shared() {
    let dir = scratch("save");
    let src = dir.0.join("Holiday");
    write(&src.join("a.jpg"), &body(1, 120_000));
    write(&src.join("b").join("c.jpg"), &body(2, 70_000));
    let out = dir.0.join("Holiday.torrent");
    let core = start(&dir.0).await;
    let id = core.create_torrent(req(&src, &out)).await.unwrap();
    let c = until_made(&core, id).await;
    assert_eq!(c.state, CreationState::Done, "{c:?}");
    assert!(c.total_pieces > 0 && c.hashed_pieces == c.total_pieces, "{c:?}");
    assert_eq!(c.download, None);
    let info = TorrentInfo::from_bytes(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(Some(info.info_hash.to_hex()), c.info_hash);
    assert!(info.info_hash_v2.is_some(), "hybrid by default");
    assert!(core.list_downloads().await.is_empty(), "nothing added");
    assert_eq!(core.torrent_creations().await.len(), 1);
    core.shutdown().await.unwrap();
}

/// Shared at once: a job whose destination is the files themselves, checked
/// there (no "(1)" folder, nothing fetched), then seeding by hand even though
/// the rule for finished downloads is "stop"; a peer gets every byte; the
/// files are untouched; it seeds again after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_shared_at_once_seeds_the_files_where_they_are() {
    let dir = scratch("share");
    let src = dir.0.join("downloads").join("Album");
    write(&src.join("01.flac"), &body(3, 400_000));
    write(&src.join("02.flac"), &body(4, 250_001));
    let before = fingerprint(&src);
    let out = dir.0.join("Album.torrent");
    let core = start(&dir.0).await;
    assert_eq!(core.settings().await.seeding.mode, voltget_app_api::SeedMode::Stop);
    let id = core.create_torrent(CreateTorrentRequest { start_seeding: true, ..req(&src, &out) }).await.unwrap();
    let c = until_made(&core, id).await;
    assert_eq!(c.state, CreationState::Done, "{c:?}");
    let job = c.download.expect("added to VoltGet");
    let s = until(&core, job, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    assert_eq!(s.state, DownloadState::Completed);
    assert_eq!(PathBuf::from(&s.destination), src, "checked where the files are");
    assert!(!dir.0.join("downloads").join("Album (1)").exists(), "never a folder of its own");
    assert_eq!(fingerprint(&src), before, "checked and seeding: the files only read");
    for f in ["01.flac", "02.flac"] {
        let stream = format!("{}:Zone.Identifier", src.join(f).display());
        assert!(std::fs::metadata(&stream).is_err(), "{f}: the user's own file is marked as from the Internet");
    }
    let bytes = std::fs::read(&out).unwrap();
    let got = leech(&core, &bytes, &dir.0).await;
    assert_eq!(fingerprint(&got).into_iter().map(|f| (f.0, f.1)).collect::<Vec<_>>(), before.iter().map(|f| (f.0.clone(), f.1.clone())).collect::<Vec<_>>());
    until(&core, job, "counting what it gave", |s| s.torrent.as_ref().is_some_and(|t| t.uploaded_bytes >= 650_001)).await;
    assert_eq!(fingerprint(&src), before, "seeded to a peer: the files only read");
    // Making it again finds the same torrent, rather than a second job.
    let again = core.create_torrent(CreateTorrentRequest { start_seeding: true, ..req(&src, &dir.0.join("again.torrent")) }).await.unwrap();
    assert_eq!(until_made(&core, again).await.download, Some(job));
    core.shutdown().await.unwrap();
    assert_eq!(fingerprint(&src), before, "the shared files are only read");
    let core = start(&dir.0).await;
    until(&core, job, "seeding after a restart", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    assert_eq!(core.list_downloads().await.len(), 1);
    core.shutdown().await.unwrap();
}

/// A v2-only torrent (no v1 identity) is shared and downloaded like any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_v2_only_torrent_is_shared_and_downloads() {
    let dir = scratch("v2");
    let file = dir.0.join("downloads").join("talk.mp4");
    write(&file, &body(5, 333_333));
    let out = dir.0.join("talk.torrent");
    let core = start(&dir.0).await;
    let id = core.create_torrent(CreateTorrentRequest { format: TorrentFormat::V2, start_seeding: true, ..req(&file, &out) }).await.unwrap();
    let c = until_made(&core, id).await;
    assert_eq!(c.state, CreationState::Done, "{c:?}");
    assert_eq!(c.info_hash.as_ref().map(String::len), Some(64), "a v2 identity");
    let job = c.download.unwrap();
    until(&core, job, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    let got = leech(&core, &std::fs::read(&out).unwrap(), &dir.0).await;
    assert!(std::fs::read(got.join("talk.mp4")).unwrap() == body(5, 333_333));
    core.shutdown().await.unwrap();
}

/// Refused when asked: a file already where it would be saved (never
/// replaced), not a .torrent name, a folder that is not there, nothing to
/// share, a bad tracker. Nothing is made and nothing is started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_cannot_be_met_is_refused_at_once() {
    let dir = scratch("refuse");
    let src = dir.0.join("pack");
    write(&src.join("a.bin"), &body(6, 1_000));
    let taken = dir.0.join("taken.torrent");
    std::fs::write(&taken, b"the user's own").unwrap();
    let core = start(&dir.0).await;
    for (r, why) in [
        (req(&src, &taken), "already there"),
        (req(&src, &dir.0.join("pack.txt")), ".torrent"),
        (req(&src, &dir.0.join("missing").join("x.torrent")), "not there"),
        (req(&dir.0.join("nothing"), &dir.0.join("x.torrent")), "not there"),
        (CreateTorrentRequest { trackers: vec!["gopher://t.example".into()], ..req(&src, &dir.0.join("x.torrent")) }, "tracker"),
    ] {
        let e = core.create_torrent(r).await.expect_err(why).to_string();
        assert!(e.contains(why), "{why}: {e}");
    }
    assert_eq!(std::fs::read(&taken).unwrap(), b"the user's own");
    assert!(core.torrent_creations().await.is_empty());
    core.shutdown().await.unwrap();
}

/// Cancelled part-way, or interrupted by closing VoltGet: nothing is saved,
/// no temporary file is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_being_made_can_be_cancelled_and_leaves_nothing() {
    let dir = scratch("cancel");
    let src = dir.0.join("big.bin");
    write(&src, &body(7, 96 * 1024 * 1024));
    let out = dir.0.join("out").join("big.torrent");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    let core = start(&dir.0).await;
    let mut r = req(&src, &out);
    r.piece_size = Some(16 * 1024);
    let id = core.create_torrent(r.clone()).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while core.torrent_creation(id).await.unwrap().hashed_pieces == 0 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    core.cancel_torrent_creation(id).await.unwrap();
    let c = until_made(&core, id).await;
    assert_eq!(c.state, CreationState::Cancelled, "{c:?}");
    assert!(c.hashed_pieces < c.total_pieces);
    assert!(core.cancel_torrent_creation(id).await.is_err(), "no longer being made");
    // Closing VoltGet stops one too.
    let id = core.create_torrent(r).await.unwrap();
    while core.torrent_creation(id).await.unwrap().hashed_pieces == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    core.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(std::fs::read_dir(out.parent().unwrap()).unwrap().count(), 0, "nothing saved, nothing left behind");
}

/// A file that appears where the torrent was to be saved, while hashing, is
/// never replaced: the creation fails and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_appears_at_the_save_path_is_never_replaced() {
    let dir = scratch("appears");
    let src = dir.0.join("big.bin");
    write(&src, &body(8, 64 * 1024 * 1024));
    let out = dir.0.join("big.torrent");
    let core = start(&dir.0).await;
    let mut r = req(&src, &out);
    r.piece_size = Some(16 * 1024);
    let id = core.create_torrent(r).await.unwrap();
    while core.torrent_creation(id).await.unwrap().hashed_pieces == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    std::fs::write(&out, b"someone else's").unwrap();
    let c = until_made(&core, id).await;
    assert_eq!(c.state, CreationState::Failed, "{c:?}");
    assert!(c.error.as_deref().unwrap_or_default().contains("not replaced"), "{c:?}");
    assert_eq!(std::fs::read(&out).unwrap(), b"someone else's");
    core.shutdown().await.unwrap();
}

/// What the engine applied (libtorrent's status is a cache refreshed four
/// times a second): `on`, within moments.
async fn applied(core: &VoltGetCore, job: DownloadId, on: bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while core.torrent_applied_options(job).await.map(|o| o.super_seeding) != Some(on) {
        assert!(Instant::now() < deadline, "super seeding {on} never applied: {:?}", core.torrent_applied_options(job).await);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Whether a peer that reaches only VoltGet sees it as a seed (it watches
/// until it has a piece and has looked a few times).
async fn seen_as_seed(core: &VoltGetCore, torrent: &[u8], dir: &Path, tag: &str) -> (bool, String) {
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
    let id = peer
        .add(voltget_torrent::engine::AddSpec { torrent_bytes: torrent.to_vec().into(), output_dir: dir.join(format!("{tag}-out")), ..Default::default() })
        .await
        .unwrap();
    let (mut seed, mut looks, mut last) = (false, 0, String::new());
    let deadline = Instant::now() + Duration::from_secs(60);
    // Until something has arrived from VoltGet (what it says it has is known
    // by then) and it was looked at five times; VoltGet's upload is capped by
    // the test, so that is well before the peer has everything.
    while !(looks >= 5 && peer.snapshot(id).is_some_and(|s| s.downloaded_bytes > 0)) {
        assert!(Instant::now() < deadline, "{tag}: the peer never got going: {:?}", peer.snapshot(id));
        let peers = peer.peers(id).await;
        last = format!("{peers:?} {:?}", peer.snapshot(id).map(|s| (s.phase, s.downloaded_bytes)));
        for p in peers {
            if p.address.ends_with(&format!(":{port}")) {
                seed |= p.seed;
                looks += 1;
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    peer.shutdown().await;
    (seed, last)
}

/// Super seeding chosen while a seeding start has read the torrent's choices
/// but not yet given it to the engine still reaches it (it was once lost: the
/// start applied what it had read over the live change).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn super_seeding_chosen_while_seeding_starts_is_applied() {
    let dir = scratch("superseed-start");
    let src = dir.0.join("downloads").join("Pack");
    write(&src.join("a.bin"), &body(9, 300_007));
    let out = dir.0.join("Pack.torrent");
    let core = start(&dir.0).await;
    let id = core.create_torrent(CreateTorrentRequest { start_seeding: true, format: TorrentFormat::V1, ..req(&src, &out) }).await.unwrap();
    let job = until_made(&core, id).await.download.expect("shared");
    until(&core, job, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    core.stop_seeding(job).await.unwrap();
    until(&core, job, "stopped", |s| s.torrent.as_ref().is_some_and(|t| t.phase != TorrentPhase::Seeding)).await;

    let (reached, go) = core.hold_seeding_start_for_test();
    let choose = async {
        reached.await.expect("the start read its choices");
        core.set_torrent_super_seeding(job, true).await.unwrap();
        go.send(()).unwrap();
    };
    let (started, ()) = tokio::join!(core.seed_torrent(job), choose);
    started.unwrap();
    until(&core, job, "seeding again", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    applied(&core, job, true).await;
    core.shutdown().await.unwrap();
}

/// S11 row 5: super seeding is the user's choice for a torrent, kept with it:
/// applied live while it seeds, applied again when it seeds after a restart
/// (the engine is given it, whatever libtorrent's resume data held), and
/// turned off live.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn super_seeding_is_kept_over_a_restart_and_applied_whenever_it_seeds() {
    let dir = scratch("superseed");
    let src = dir.0.join("downloads").join("Pack");
    write(&src.join("a.bin"), &body(7, 600_001));
    let out = dir.0.join("Pack.torrent");
    let core = start(&dir.0).await;
    // Slow enough that a peer looks at VoltGet many times while it downloads.
    core.set_global_upload_limit(Some(200 * 1024)).await.unwrap();
    let id = core.create_torrent(CreateTorrentRequest { start_seeding: true, format: TorrentFormat::V1, ..req(&src, &out) }).await.unwrap();
    let job = until_made(&core, id).await.download.expect("shared");
    until(&core, job, "seeding", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    let bytes = std::fs::read(&out).unwrap();
    let (seed, last) = seen_as_seed(&core, &bytes, &dir.0, "before").await;
    assert!(seed, "an ordinary seed to begin with: {last}");

    core.set_torrent_super_seeding(job, true).await.unwrap();
    applied(&core, job, true).await;
    assert!(core.get_download(job).await.unwrap().torrent.unwrap().super_seeding, "shown as chosen");
    let (seed, last) = seen_as_seed(&core, &bytes, &dir.0, "live").await;
    assert!(!seed, "a super seed is never seen as a seed: {last}");
    core.shutdown().await.unwrap();

    let core = start(&dir.0).await;
    until(&core, job, "seeding again", |s| s.torrent.as_ref().is_some_and(|t| t.phase == TorrentPhase::Seeding)).await;
    applied(&core, job, true).await;
    let (seed, last) = seen_as_seed(&core, &bytes, &dir.0, "restarted").await;
    assert!(!seed, "still super seeding after a restart: {last}");

    core.set_torrent_super_seeding(job, false).await.unwrap();
    applied(&core, job, false).await;
    let (seed, last) = seen_as_seed(&core, &bytes, &dir.0, "off").await;
    assert!(seed, "an ordinary seed again: {last}");
    core.shutdown().await.unwrap();
}
