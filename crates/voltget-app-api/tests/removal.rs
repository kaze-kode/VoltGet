// SPDX-License-Identifier: AGPL-3.0-only
//! "Remove and delete the file" deletes the files a download made, and only
//! while each is still the one it made (F01, B-37, B-41); and a download
//! whose file got its name before the list of downloads was saved is found
//! finished by the next start, not downloaded again (F03).
//!
//! Everything is on this computer: a loopback server, a swarm of one, and
//! folders of the test's own.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use voltget_app_api::dto::{FilesKept, KeptReason};
use voltget_app_api::{CoreApiError, CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentRequest, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};
use voltget_torrent::testing::{make_torrent, seed, MadeTorrent, Seeder};
use voltget_torrent::TorrentInfo;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("voltget-removal-{tag}-{}", std::process::id()));
    voltget_testserver::scratch::remove_dir(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

fn loopback() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(931),
        ipv6_if_index: 931,
        name: "TestLink".into(),
        description: "synthetic loopback adapter".into(),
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

fn config(dir: &Path) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg
}

async fn until(core: &VoltGetCore, id: DownloadId, want: DownloadState) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.expect("the download exists").summary;
        if s.state == want {
            return;
        }
        assert!(Instant::now() < deadline, "never reached {want:?}: it is {:?}, {:?}", s.state, s.error);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn destination(core: &VoltGetCore, id: DownloadId) -> PathBuf {
    PathBuf::from(core.get_download(id).await.unwrap().summary.destination)
}

async fn fetched(core: &VoltGetCore, origin: &TestOrigin) -> (DownloadId, PathBuf) {
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    until(core, id, DownloadState::Completed).await;
    (id, destination(core, id).await)
}

/// What stayed, as the user is told.
async fn told(events: &mut tokio::sync::broadcast::Receiver<CoreEvent>) -> FilesKept {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(CoreEvent::FilesKept(k)) = events.recv().await {
                return k;
            }
        }
    })
    .await
    .expect("a FilesKept event")
}

fn nothing_told(events: &mut tokio::sync::broadcast::Receiver<CoreEvent>) {
    while let Ok(e) = events.try_recv() {
        assert!(!matches!(e, CoreEvent::FilesKept(_)), "{e:?}");
    }
}

fn reasons(k: &FilesKept) -> Vec<(String, KeptReason)> {
    let mut v: Vec<_> = k.kept.iter().map(|f| (Path::new(&f.path).file_name().unwrap().to_string_lossy().into_owned(), f.reason)).collect();
    v.sort();
    v
}

/// A person's own file under the finished file's name, as long as it was:
/// a length and a name are not a file (B-41). It stays, and the user is told.
#[tokio::test]
async fn a_persons_file_of_the_same_name_and_length_stays() {
    let dir = scratch("same-length");
    let body = Behaviour::pseudo_random(40_000);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let mut events = core.subscribe_events();

    let (id, at) = fetched(&core, &origin).await;
    let theirs = vec![7u8; body.len()];
    // The finished file is moved away and theirs saved in its place.
    std::fs::rename(&at, at.with_extension("moved")).unwrap();
    std::fs::write(&at, &theirs).unwrap();
    core.remove(id, true).await.unwrap();
    assert!(std::fs::read(&at).unwrap() == theirs, "a file VoltGet never wrote was deleted");
    assert!(core.get_download(id).await.is_none());
    let k = told(&mut events).await;
    assert_eq!((k.id, k.deleted, k.kept_total, k.still_listed), (id, 0, 1, false));
    assert_eq!(k.kept[0].reason, KeptReason::Replaced);

    // Its own file, renamed or not touched at all: a rename the record does
    // not know leaves nothing at its name, so nothing to say either.
    let (id, at) = fetched(&core, &origin).await;
    let stamp = std::fs::File::options().write(true).open(&at).unwrap();
    stamp.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000)).unwrap();
    drop(stamp);
    core.remove(id, true).await.unwrap();
    assert!(!at.exists(), "a changed time does not make it another file");
    nothing_told(&mut events);
    core.shutdown().await.unwrap();
}

/// What cannot be shown to be the download's (a record from an earlier
/// VoltGet) stays, and is said; the hash the record has shows it as well.
#[tokio::test]
async fn an_earlier_records_file_stays_unless_its_hash_shows_it() {
    use sha2::Digest;
    let dir = scratch("old-record");
    let body = Behaviour::pseudo_random(30_000);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let (unknown, unknown_at) = fetched(&core, &origin).await;
    let (hashed, hashed_at) = fetched(&core, &origin).await;
    let (changed, changed_at) = fetched(&core, &origin).await;
    core.shutdown().await.unwrap();

    // As RC5 wrote them: no files recorded.
    let store = dir.0.join("state").join("voltget-jobs.json");
    let mut root: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    let sha: String = sha2::Sha256::digest(&body).iter().map(|b| format!("{b:02x}")).collect();
    for job in root["jobs"].as_array_mut().unwrap() {
        let o = job.as_object_mut().unwrap();
        assert!(o.remove("owned").is_some_and(|v| v.as_array().is_some_and(|a| a.len() == 1)), "a finished file is written down");
        let known = [hashed.0, changed.0].contains(&o["id"].as_u64().unwrap());
        o.insert("sha256".into(), if known { sha.clone().into() } else { serde_json::Value::Null });
    }
    std::fs::write(&store, serde_json::to_vec(&root).unwrap()).unwrap();
    let mut theirs = body.to_vec();
    theirs[20_000] ^= 1;
    std::fs::write(&changed_at, &theirs).unwrap();

    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let mut events = core.subscribe_events();
    core.remove(unknown, true).await.unwrap();
    assert!(unknown_at.is_file(), "nothing shows whose it is, so it stays");
    assert_eq!(told(&mut events).await.kept[0].reason, KeptReason::NotRecorded);
    core.remove(hashed, true).await.unwrap();
    assert!(!hashed_at.exists(), "its hash says it is the file that was downloaded");
    core.remove(changed, true).await.unwrap();
    assert!(changed_at.is_file(), "its hash says it is not");
    core.shutdown().await.unwrap();
}

/// A file another program has open is not deleted, and the download is not
/// forgotten with it: it stays in the list, and removing it again works.
#[cfg(windows)]
#[tokio::test]
async fn a_file_in_use_keeps_its_download_in_the_list() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = scratch("in-use");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(20_000))).await.unwrap();
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let mut events = core.subscribe_events();
    let (id, at) = fetched(&core, &origin).await;
    // Open for reading, shared for reading only, as a player has it.
    let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&at).unwrap();
    let e = core.remove(id, true).await.unwrap_err();
    assert!(matches!(e, CoreApiError::FilesInUse(1)), "{e:?}");
    let k = told(&mut events).await;
    assert_eq!((k.kept[0].reason, k.still_listed, k.deleted), (KeptReason::InUse, true, 0));
    assert_eq!(core.get_download(id).await.expect("it stays in the list").summary.state, DownloadState::Completed);
    assert!(at.is_file());
    drop(held);
    core.remove(id, true).await.unwrap();
    assert!(!at.exists() && core.get_download(id).await.is_none());
    core.shutdown().await.unwrap();
}

// ── torrents ───────────────────────────────────────────────────────────────

async fn torrent_core(peer: SocketAddr, dir: &Path) -> VoltGetCore {
    let mut cfg = config(dir);
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.initial_peers = vec![peer];
    VoltGetCore::start(cfg).await.unwrap()
}

fn bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

async fn swarm(dir: &Scratch, name: &str, files: &[(&str, Vec<u8>)]) -> (MadeTorrent, Seeder, VoltGetCore, TorrentInfo) {
    let made = make_torrent(&dir.0.join("seed"), name, files).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let core = torrent_core(seeder.addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    (made, seeder, core, info)
}

async fn add(core: &VoltGetCore, made: &MadeTorrent, info: &TorrentInfo) -> DownloadId {
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    core.create_download(req).await.unwrap()
}

/// F01: the torrent's folder holds other files too, one of its files was
/// renamed in VoltGet, another replaced by a person's own of the same length,
/// and a folder in it turned into a way to somewhere else. Only the torrent's
/// own files go; the rest stays, all of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_torrent_with_its_files_leaves_everything_else_in_its_folder() {
    let dir = scratch("torrent");
    let files = [("a.bin", bytes(1, 60_000)), ("sub/b.bin", bytes(2, 60_000)), ("sub/deep/c.bin", bytes(3, 60_000)), ("linked/d.bin", bytes(4, 60_000)), ("e.bin", bytes(5, 60_000))];
    let (made, _seeder, core, info) = swarm(&dir, "pack", &files).await;
    let mut events = core.subscribe_events();
    let id = add(&core, &made, &info).await;
    until(&core, id, DownloadState::Completed).await;
    let root = destination(&core, id).await;
    let index = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    core.rename_torrent_file(id, index("sub/b.bin"), "sub/renamed.bin".into()).await.unwrap();
    assert!(root.join("sub/renamed.bin").is_file());

    // Another folder altogether, reached through a link of the same name.
    let elsewhere = dir.0.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("d.bin"), bytes(4, 60_000)).unwrap();
    std::fs::remove_dir_all(root.join("linked")).unwrap();
    link_folder(&elsewhere, &root.join("linked"));
    // Theirs, in the torrent's folder and in one of its own.
    std::fs::write(root.join("my notes.txt"), b"mine").unwrap();
    std::fs::write(root.join("sub").join("b.bin"), b"mine as well").unwrap();
    std::fs::remove_file(root.join("e.bin")).unwrap();
    std::fs::write(root.join("e.bin"), vec![9u8; 60_000]).unwrap();

    core.remove(id, true).await.unwrap();
    let k = told(&mut events).await;
    assert_eq!(k.deleted, 3, "{k:?}");
    assert_eq!(reasons(&k), vec![("d.bin".into(), KeptReason::Link), ("e.bin".into(), KeptReason::Replaced)]);
    assert!(!root.join("a.bin").exists() && !root.join("sub/renamed.bin").exists() && !root.join("sub/deep").exists(), "its own files and the folders they leave empty");
    assert_eq!(std::fs::read(root.join("my notes.txt")).unwrap(), b"mine");
    assert_eq!(std::fs::read(root.join("sub/b.bin")).unwrap(), b"mine as well");
    assert_eq!(std::fs::read(root.join("e.bin")).unwrap(), vec![9u8; 60_000]);
    assert_eq!(std::fs::read(elsewhere.join("d.bin")).unwrap(), bytes(4, 60_000), "nothing beyond a link is touched");
    core.shutdown().await.unwrap();
}

#[cfg(windows)]
fn link_folder(to: &Path, at: &Path) {
    // A junction: no privilege needed.
    let ok = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(at).arg(to).output().unwrap();
    assert!(ok.status.success(), "{ok:?}");
}

#[cfg(unix)]
fn link_folder(to: &Path, at: &Path) {
    std::os::unix::fs::symlink(to, at).unwrap();
}

/// A torrent whose folder holds nothing else: the folder goes too, and there
/// is nothing to say. One stopped before its end: what it wrote goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_own_folder_goes_with_its_files_finished_or_not() {
    let dir = scratch("torrent-all");
    let (made, _seeder, core, info) = swarm(&dir, "whole", &[("a.bin", bytes(1, 50_000)), ("sub/b.bin", bytes(2, 50_000))]).await;
    let mut events = core.subscribe_events();
    let id = add(&core, &made, &info).await;
    until(&core, id, DownloadState::Completed).await;
    let root = destination(&core, id).await;
    core.remove(id, true).await.unwrap();
    assert!(!root.exists());
    nothing_told(&mut events);

    // Slow enough to be stopped on the way.
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.policy.limit_bps = Some(16 * 1024);
    let id = core.create_download(req).await.unwrap();
    let root = destination(&core, id).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !root.join("a.bin").exists() && !root.join("sub/b.bin").exists() {
        assert!(Instant::now() < deadline, "it never wrote anything");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    core.remove(id, true).await.unwrap();
    assert!(!root.exists(), "an unfinished torrent's files are its own as well: {:?}", std::fs::read_dir(&root).map(|d| d.count()));
    core.shutdown().await.unwrap();
}

/// VoltGet was ended in the middle of a torrent where files keep no id
/// (Android, FAT, exFAT, shares): what the torrent wrote and what a person put
/// there since look the same. All of it stays, and is said, whether the
/// torrent is removed at once or after it went on to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_crash_a_torrents_file_that_may_be_a_persons_stays() {
    for goes_on in [false, true] {
        let dir = scratch(if goes_on { "torrent-cut-on" } else { "torrent-cut" });
        let (made, seeder, core, info) = swarm(&dir, "cut", &[("a.bin", bytes(1, 60_000)), ("b.bin", bytes(2, 60_000))]).await;
        let id = add(&core, &made, &info).await;
        until(&core, id, DownloadState::Completed).await;
        let root = destination(&core, id).await;
        core.shutdown().await.unwrap();

        // As the crash leaves the list there: running, one file told by what
        // it held at an earlier stop, and nothing of the other.
        let store = dir.0.join("state").join("voltget-jobs.json");
        let mut list: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        let job = list["jobs"].as_array_mut().unwrap().iter_mut().find(|j| j["id"] == id.0).unwrap();
        job["state"] = "downloading".into();
        let a = info.files.iter().position(|f| f.path.join("/") == "a.bin").unwrap();
        let owned = job["owned"].as_array_mut().unwrap();
        owned.retain(|o| o["index"] == a);
        assert_eq!(owned.len(), 1, "a finished torrent's files are written down");
        owned[0]["file"]["sample"] = "what it held before".into();
        std::fs::write(&store, serde_json::to_vec(&list).unwrap()).unwrap();
        // The person's own copy, put where the torrent's file was.
        std::fs::remove_file(root.join("b.bin")).unwrap();
        std::fs::write(root.join("b.bin"), bytes(2, 60_000)).unwrap();

        let core = torrent_core(seeder.addr, &dir.0).await;
        if goes_on {
            core.resume(id).await.unwrap();
            until(&core, id, DownloadState::Completed).await;
        }
        let mut events = core.subscribe_events();
        core.remove(id, true).await.unwrap();
        let k = told(&mut events).await;
        assert_eq!((k.deleted, k.still_listed), (0, false), "went on: {goes_on}, {k:?}");
        assert_eq!(reasons(&k), vec![("a.bin".into(), KeptReason::NotRecorded), ("b.bin".into(), KeptReason::NotRecorded)]);
        assert_eq!(std::fs::read(root.join("a.bin")).unwrap(), bytes(1, 60_000));
        assert_eq!(std::fs::read(root.join("b.bin")).unwrap(), bytes(2, 60_000));
        core.shutdown().await.unwrap();
    }
}

/// A torrent added and not started, so that its place is chosen and free.
async fn add_later(core: &VoltGetCore, made: &MadeTorrent, info: &TorrentInfo) -> DownloadId {
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.start_immediately = false;
    core.create_download(req).await.unwrap()
}

/// A-02: between a torrent being added and started, a person's own files take
/// the places its files were to have. One that is not the torrent's is never
/// written into: the torrent's own is saved beside it. One that is the same
/// file already is kept and used as it is. Neither is taken when the torrent
/// is removed with its files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_file_where_a_torrents_was_to_be_is_never_written_into() {
    // Whole pieces each (32 KiB), so that each file is checked by itself.
    let dir = scratch("torrent-theirs");
    let (made, _seeder, core, info) = swarm(&dir, "theirs", &[("a.bin", bytes(1, 65_536)), ("sub/b.bin", bytes(2, 98_304)), ("c.bin", bytes(3, 65_536))]).await;
    let mut events = core.subscribe_events();
    let id = add_later(&core, &made, &info).await;
    let root = destination(&core, id).await;
    std::fs::create_dir_all(root.join("sub")).unwrap();
    // As long as the torrent's, with nothing of it; shorter; and the same.
    std::fs::write(root.join("a.bin"), vec![9u8; 65_536]).unwrap();
    std::fs::write(root.join("sub/b.bin"), b"their notes").unwrap();
    std::fs::write(root.join("c.bin"), bytes(3, 65_536)).unwrap();

    core.start_download(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("a.bin")).unwrap() == vec![9u8; 65_536], "a person's file was written into");
    assert!(std::fs::read(root.join("sub/b.bin")).unwrap() == b"their notes", "a person's file was written into");
    assert!(std::fs::read(root.join("a (1).bin")).unwrap() == bytes(1, 65_536));
    assert!(std::fs::read(root.join("sub/b (1).bin")).unwrap() == bytes(2, 98_304));
    assert!(std::fs::read(root.join("c.bin")).unwrap() == bytes(3, 65_536) && !root.join("c (1).bin").exists(), "the same file is used as it is");
    // The list says where each file is.
    let files = core.get_download(id).await.unwrap().torrent.unwrap().files;
    let mut at: Vec<String> = files.iter().map(|f| f.path.replace('\\', "/")).collect();
    at.sort();
    assert_eq!(at, ["a (1).bin", "c.bin", "sub/b (1).bin"]);

    core.remove(id, true).await.unwrap();
    let k = told(&mut events).await;
    assert_eq!(k.deleted, 2, "{k:?}");
    assert!(!root.join("a (1).bin").exists() && !root.join("sub/b (1).bin").exists(), "its own files go");
    for theirs in ["a.bin", "sub/b.bin", "c.bin"] {
        assert!(root.join(theirs).is_file(), "{theirs} is a person's");
    }
    core.shutdown().await.unwrap();
}

/// The same for a torrent of one file: it is saved beside, and the download
/// says where.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_file_where_a_one_file_torrents_was_to_be_is_never_written_into() {
    let dir = scratch("torrent-theirs-one");
    let content = bytes(1, 120_000);
    let made = voltget_torrent::testing::make_single_file_torrent(&dir.0.join("seed"), "solo.bin", &content).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let core = torrent_core(seeder.addr, &dir.0).await;
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let id = add_later(&core, &made, &info).await;
    let planned = destination(&core, id).await;
    std::fs::write(&planned, vec![9u8; 120_000]).unwrap();
    core.start_download(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(&planned).unwrap() == vec![9u8; 120_000], "a person's file was written into");
    let at = destination(&core, id).await;
    assert_eq!(at, voltget_core::naming::numbered(&planned, 1));
    assert!(std::fs::read(&at).unwrap() == content);
    core.remove(id, true).await.unwrap();
    assert!(planned.is_file() && !at.exists());
    core.shutdown().await.unwrap();
}

/// A-02: a finished torrent's file was replaced by a person's own. Seeding it
/// again, or checking it again, never writes into theirs: seeding stops and
/// says why; the check saves the torrent's file beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_replaced_a_finished_torrents_is_not_written_into_by_seeding_or_checking() {
    let dir = scratch("torrent-replaced");
    let (made, seeder, core, info) = swarm(&dir, "replaced", &[("a.bin", bytes(1, 400_000)), ("b.bin", bytes(2, 60_000))]).await;
    let id = add(&core, &made, &info).await;
    until(&core, id, DownloadState::Completed).await;
    let root = destination(&core, id).await;
    core.shutdown().await.unwrap();
    // Their own version of it: the second half is another.
    let mut theirs = bytes(1, 400_000);
    theirs[200_000..].fill(9);
    std::fs::write(root.join("new"), &theirs).unwrap();
    std::fs::remove_file(root.join("a.bin")).unwrap();
    std::fs::rename(root.join("new"), root.join("a.bin")).unwrap();

    let core = torrent_core(seeder.addr, &dir.0).await;
    core.seed_torrent(id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while core.get_download(id).await.unwrap().summary.torrent.unwrap().phase == voltget_app_api::TorrentPhase::Seeding {
        assert!(Instant::now() < deadline, "it goes on seeding what it does not have");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(std::fs::read(root.join("a.bin")).unwrap() == theirs, "seeding wrote into a person's file");

    core.recheck_torrent(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("a.bin")).unwrap() == theirs, "the check wrote into a person's file");
    assert!(std::fs::read(root.join("a (1).bin")).unwrap() == bytes(1, 400_000));
    core.shutdown().await.unwrap();
}

/// Where files keep no id, and in a list an older VoltGet wrote, nothing says
/// whose the file of an interrupted torrent is, except what it holds: pieces
/// of the torrent, fetched before. It goes on in that file; it is not
/// fetched a second time beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_torrent_nothing_is_recorded_of_goes_on_in_its_own_file() {
    let dir = scratch("torrent-goes-on");
    let content = bytes(1, 3 * 1024 * 1024);
    let (made, seeder, core, info) = swarm(&dir, "goes-on", &[("a.bin", content.clone())]).await;
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    req.policy.limit_bps = Some(512 * 1024);
    let id = core.create_download(req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while core.get_download(id).await.unwrap().summary.downloaded_bytes < 1024 * 1024 {
        assert!(Instant::now() < deadline, "nothing arrives");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    let root = destination(&core, id).await;
    core.shutdown().await.unwrap();
    let store = dir.0.join("state").join("voltget-jobs.json");
    let mut list: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    let job = list["jobs"].as_array_mut().unwrap().iter_mut().find(|j| j["id"] == id.0).unwrap();
    job.as_object_mut().unwrap().remove("owned");
    std::fs::write(&store, serde_json::to_vec(&list).unwrap()).unwrap();
    // Written to since the engine last said how far it was.
    std::fs::OpenOptions::new().write(true).open(root.join("a.bin")).unwrap().set_modified(std::time::SystemTime::now() + Duration::from_secs(60)).unwrap();

    let core = torrent_core(seeder.addr, &dir.0).await;
    core.set_download_limit(id, None).await.unwrap();
    core.resume(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("a.bin")).unwrap() == content);
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1, "one file, not a second beside it");
    core.shutdown().await.unwrap();
}

/// A request for the torrent, held to `bps` and not started yet.
fn slow(made: &MadeTorrent, info: &TorrentInfo, bps: Option<u64>, files: Option<Vec<usize>>) -> CreateDownloadRequest {
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files });
    req.policy.limit_bps = bps;
    req.start_immediately = false;
    req
}

async fn until_bytes(core: &VoltGetCore, id: DownloadId, bytes: u64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while core.get_download(id).await.unwrap().summary.downloaded_bytes < bytes {
        assert!(Instant::now() < deadline, "nothing arrives");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn names(root: &Path) -> Vec<String> {
    let mut n: Vec<String> = std::fs::read_dir(root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| !n.ends_with(".parts")).collect();
    n.sort();
    n
}

/// A-02: while a torrent was stopped, a person put a file of their own where
/// one of its files was still to come: another version of it, the same at its
/// start. Resumed, the torrent saves its own beside it. Nothing says that the
/// torrent left a file there, and what it holds proves nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_file_put_there_while_a_torrent_was_stopped_is_never_written_into() {
    let dir = scratch("torrent-since");
    let (a, b) = (bytes(1, 3 * 1024 * 1024), bytes(2, 256 * 1024));
    let (made, _seeder, core, info) = swarm(&dir, "since", &[("a.bin", a.clone()), ("b.bin", b.clone())]).await;
    let id = core.create_download(slow(&made, &info, Some(512 * 1024), None)).await.unwrap();
    // The first file first: the second is not begun when it stops.
    core.set_torrent_piece_mode(id, voltget_app_api::PieceMode::Sequential).await.unwrap();
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 1024 * 1024).await;
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    let root = destination(&core, id).await;
    assert_eq!(names(&root), ["a.bin"], "the second file is not begun");
    let mut theirs = b.clone();
    theirs[128 * 1024..].fill(9);
    std::fs::write(root.join("b.bin"), &theirs).unwrap();

    core.set_download_limit(id, None).await.unwrap();
    core.resume(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("b.bin")).unwrap() == theirs, "a person's file was written into");
    assert_eq!(names(&root), ["a.bin", "b (1).bin", "b.bin"]);
    assert!(std::fs::read(root.join("a.bin")).unwrap() == a && std::fs::read(root.join("b (1).bin")).unwrap() == b);
    core.shutdown().await.unwrap();
}

/// A-02: one more file is chosen of a torrent that is not running, and a
/// person's own file is where it is to go. The engine still holds the
/// torrent, and has the start of that file (the piece it shares with the one
/// before it): it writes nothing into theirs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_more_file_chosen_of_a_stopped_torrent_is_never_written_into_a_persons() {
    // Also in place of the one it has, and no larger than that.
    for how in ["both", "both-by-priority", "only-the-other"] {
        let dir = scratch(&format!("torrent-more-{how}"));
        // Not whole pieces: one holds the end of a.bin and the start of b.bin.
        let (made, _seeder, core, info) = swarm(&dir, "more", &[("a.bin", bytes(1, 60_000)), ("b.bin", bytes(2, 60_000))]).await;
        let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
        let id = core.create_download(slow(&made, &info, None, Some(vec![at("a.bin")]))).await.unwrap();
        core.start_download(id).await.unwrap();
        until(&core, id, DownloadState::Completed).await;
        let root = destination(&core, id).await;
        assert_eq!(names(&root), ["a.bin"]);
        std::fs::write(root.join("b.bin"), vec![9u8; 60_000]).unwrap();

        match how {
            "both" => core.set_torrent_files(id, vec![at("a.bin"), at("b.bin")]).await.unwrap(),
            "only-the-other" => core.set_torrent_files(id, vec![at("b.bin")]).await.unwrap(),
            _ => core.set_torrent_file_priorities(id, vec![voltget_app_api::FilePriority::Normal; 2]).await.unwrap(),
        }
        until(&core, id, DownloadState::Completed).await;
        assert!(std::fs::read(root.join("b.bin")).unwrap() == vec![9u8; 60_000], "a person's file was written into ({how})");
        assert_eq!(names(&root), ["a.bin", "b (1).bin", "b.bin"]);
        assert!(std::fs::read(root.join("a.bin")).unwrap() == bytes(1, 60_000) && std::fs::read(root.join("b (1).bin")).unwrap() == bytes(2, 60_000));
        core.shutdown().await.unwrap();
    }
}

/// The same while the torrent runs: their file was put there since it began,
/// where one it had not been asked for goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_more_file_chosen_of_a_running_torrent_is_never_written_into_a_persons() {
    let dir = scratch("torrent-more-running");
    let (a, b) = (bytes(1, 3 * 1024 * 1024), bytes(2, 256 * 1024));
    let (made, _seeder, core, info) = swarm(&dir, "running", &[("a.bin", a.clone()), ("b.bin", b.clone())]).await;
    let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let id = core.create_download(slow(&made, &info, Some(512 * 1024), Some(vec![at("a.bin")]))).await.unwrap();
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 512 * 1024).await;
    let root = destination(&core, id).await;
    assert_eq!(names(&root), ["a.bin"]);
    std::fs::write(root.join("b.bin"), vec![9u8; b.len()]).unwrap();
    core.set_torrent_files(id, vec![at("a.bin"), at("b.bin")]).await.unwrap();
    core.set_download_limit(id, None).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("b.bin")).unwrap() == vec![9u8; b.len()], "a person's file was written into");
    assert_eq!(names(&root), ["a.bin", "b (1).bin", "b.bin"]);
    assert!(std::fs::read(root.join("a.bin")).unwrap() == a && std::fs::read(root.join("b (1).bin")).unwrap() == b);
    core.shutdown().await.unwrap();
}

/// A file chosen while the torrent looks into what is in its folder: the
/// choice reaches this run, once each file has its place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_chosen_while_a_torrent_looks_into_its_folder_is_downloaded() {
    let dir = scratch("torrent-look-choose");
    let (made, _seeder, core, info) = swarm(&dir, "choose", &[("a.bin", bytes(1, 65_536)), ("b.bin", bytes(2, 65_536))]).await;
    let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let id = core.create_download(slow(&made, &info, None, Some(vec![at("a.bin")]))).await.unwrap();
    let root = destination(&core, id).await;
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("b.bin"), vec![9u8; 65_536]).unwrap();
    let (reached, go) = core.hold_torrent_for_test("look");
    core.start_download(id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), reached).await.expect("it looks into the folder").unwrap();
    core.set_torrent_files(id, vec![at("a.bin"), at("b.bin")]).await.unwrap();
    go.send(()).unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("b.bin")).unwrap() == vec![9u8; 65_536], "a person's file was written into");
    assert_eq!(names(&root), ["a.bin", "b (1).bin", "b.bin"], "both files chosen are there, theirs too");
    assert!(std::fs::read(root.join("a.bin")).unwrap() == bytes(1, 65_536) && std::fs::read(root.join("b (1).bin")).unwrap() == bytes(2, 65_536));
    core.shutdown().await.unwrap();
}

/// A-02: while the torrent looks into what is in its folder, nobody knows yet
/// whose the files are: none is renamed as the torrent's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_is_not_renamed_while_a_torrent_looks_into_its_folder() {
    let dir = scratch("torrent-look-rename");
    let (made, _seeder, core, info) = swarm(&dir, "rename", &[("a.bin", bytes(1, 65_536)), ("b.bin", bytes(2, 65_536))]).await;
    let a = info.files.iter().position(|f| f.path.join("/") == "a.bin").unwrap();
    let id = core.create_download(slow(&made, &info, None, None)).await.unwrap();
    let root = destination(&core, id).await;
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.bin"), vec![9u8; 65_536]).unwrap();
    let (reached, go) = core.hold_torrent_for_test("look");
    core.start_download(id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), reached).await.expect("it looks into the folder").unwrap();
    let renamed = core.rename_torrent_file(id, a, "z.bin".into()).await;
    assert_eq!(names(&root), ["a.bin"], "a person's file was renamed: {renamed:?}");
    let refused = renamed.expect_err("refused").to_string();
    assert!(refused.contains("starting"), "{refused}");
    go.send(()).unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("a.bin")).unwrap() == vec![9u8; 65_536], "a person's file was written into");
    // Its own, once it is known, as ever.
    core.rename_torrent_file(id, a, "z.bin".into()).await.unwrap();
    assert_eq!(names(&root), ["a.bin", "b.bin", "z.bin"]);
    assert!(std::fs::read(root.join("z.bin")).unwrap() == bytes(1, 65_536));
    core.shutdown().await.unwrap();
}

/// A person puts `own` in place of a file of a running torrent. The engine
/// may have it open: its own is put aside, as a program that saves a new
/// version does.
async fn replace(at: &Path, own: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while let Err(e) = std::fs::rename(at, at.with_extension("aside")) {
        assert!(Instant::now() < deadline, "the file cannot be put aside: {e}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    std::fs::write(at, own).unwrap();
}

/// What the list of downloads says of the job, as the last save left it.
/// (`Null` in the moment it is being replaced).
fn listed(dir: &Scratch, id: DownloadId) -> serde_json::Value {
    let list = std::fs::read(dir.0.join("state").join("voltget-jobs.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).unwrap_or_default();
    list["jobs"].as_array().and_then(|jobs| jobs.iter().find(|j| j["id"] == id.0)).cloned().unwrap_or_default()
}

/// Until the torrent's file `index` is written down as its own.
async fn until_recorded(dir: &Scratch, id: DownloadId, index: usize) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !listed(dir, id)["owned"].as_array().is_some_and(|o| o.iter().any(|f| f["index"] == index)) {
        assert!(Instant::now() < deadline, "never written down");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A-02: a person puts another file in place of one of a torrent's while it
/// runs. Stopping the torrent does not make it the torrent's: "Remove and
/// delete the files" leaves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_replaced_a_running_torrents_is_never_deleted_with_it() {
    let dir = scratch("torrent-replaced-running");
    let (made, _seeder, core, info) = swarm(&dir, "replaced", &[("a.bin", bytes(1, 8 * 1024 * 1024)), ("b.bin", bytes(2, 65_536))]).await;
    let a = info.files.iter().position(|f| f.path.join("/") == "a.bin").unwrap();
    let id = core.create_download(slow(&made, &info, Some(256 * 1024), None)).await.unwrap();
    core.set_torrent_piece_mode(id, voltget_app_api::PieceMode::Sequential).await.unwrap();
    core.start_download(id).await.unwrap();
    until_recorded(&dir, id, a).await;
    let root = destination(&core, id).await;
    replace(&root.join("a.bin"), b"a person's own").await;
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    core.remove(id, true).await.unwrap();
    assert!(std::fs::read(root.join("a.bin")).is_ok_and(|c| c == b"a person's own"), "a person's file was deleted");
    core.shutdown().await.unwrap();
}

/// A-02: a file is unticked while the torrent runs, a person puts another in
/// its place, and it is ticked again: nothing is written into theirs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_unticked_replaced_and_ticked_again_is_never_written_into() {
    let dir = scratch("torrent-again");
    let (a, b) = (bytes(1, 6 * 1024 * 1024), bytes(2, 512 * 1024));
    let (made, _seeder, core, info) = swarm(&dir, "ticked", &[("a.bin", a.clone()), ("b.bin", b.clone())]).await;
    let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let id = core.create_download(slow(&made, &info, Some(128 * 1024), None)).await.unwrap();
    core.set_torrent_piece_mode(id, voltget_app_api::PieceMode::Sequential).await.unwrap();
    core.start_download(id).await.unwrap();
    until_recorded(&dir, id, at("a.bin")).await;
    core.set_torrent_files(id, vec![at("b.bin")]).await.unwrap();
    let root = destination(&core, id).await;
    let theirs = vec![9u8; a.len()];
    replace(&root.join("a.bin"), &theirs).await;
    core.set_torrent_files(id, vec![at("a.bin"), at("b.bin")]).await.unwrap();
    core.set_download_limit(id, None).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("a.bin")).unwrap() == theirs, "a person's file was written into");
    assert_eq!(names(&root), ["a (1).bin", "a.aside", "a.bin", "b.bin"]);
    assert!(std::fs::read(root.join("a (1).bin")).unwrap() == a && std::fs::read(root.join("b.bin")).unwrap() == b);
    core.shutdown().await.unwrap();
}

/// A-02: a person's file is where a file just chosen goes, and the torrent
/// was held with it there. A start that is cut off right after it wrote that
/// down does not settle whose the file is: the next one looks into it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_cut_off_before_it_looked_leaves_a_persons_file_to_the_next() {
    let dir = scratch("torrent-cut-start");
    let (a, b) = (bytes(1, 3 * 1024 * 1024), bytes(2, 256 * 1024));
    let (made, _seeder, core, info) = swarm(&dir, "cut", &[("a.bin", a.clone()), ("b.bin", b.clone())]).await;
    let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let id = core.create_download(slow(&made, &info, Some(512 * 1024), Some(vec![at("a.bin")]))).await.unwrap();
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 512 * 1024).await;
    let root = destination(&core, id).await;
    let theirs = vec![9u8; b.len()];
    std::fs::write(root.join("b.bin"), &theirs).unwrap();
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    core.set_torrent_files(id, vec![at("a.bin"), at("b.bin")]).await.unwrap();
    core.cut_off_torrent_start_for_test(id).await;
    core.set_download_limit(id, None).await.unwrap();
    core.resume(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("b.bin")).unwrap() == theirs, "a person's file was written into");
    assert_eq!(names(&root), ["a.bin", "b (1).bin", "b.bin"]);
    assert!(std::fs::read(root.join("a.bin")).unwrap() == a && std::fs::read(root.join("b (1).bin")).unwrap() == b);
    core.shutdown().await.unwrap();
}

/// After a crash, nothing recorded: the file may be the torrent's own. A
/// start that finds the folder gone (its drive is not there) does not settle
/// that: with the drive back, the torrent goes on in its file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_torrent_started_without_its_drive_goes_on_in_its_file() {
    let dir = scratch("torrent-no-drive");
    let content = bytes(1, 3 * 1024 * 1024);
    let (made, seeder, core, info) = swarm(&dir, "drive", &[("a.bin", content.clone()), ("b.bin", bytes(2, 65_536))]).await;
    let id = core.create_download(slow(&made, &info, Some(512 * 1024), None)).await.unwrap();
    core.set_torrent_piece_mode(id, voltget_app_api::PieceMode::Sequential).await.unwrap();
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 1024 * 1024).await;
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    let root = destination(&core, id).await;
    core.shutdown().await.unwrap();
    // As a crash while it checked its files leaves the list.
    let store = dir.0.join("state").join("voltget-jobs.json");
    let mut list: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    let job = list["jobs"].as_array_mut().unwrap().iter_mut().find(|j| j["id"] == id.0).unwrap();
    job["state"] = "downloading".into();
    job["downloaded_bytes"] = 0.into();
    job.as_object_mut().unwrap().remove("owned");
    std::fs::write(&store, serde_json::to_vec(&list).unwrap()).unwrap();
    // No folder can be made there.
    let away = root.with_extension("away");
    std::fs::rename(&root, &away).unwrap();
    std::fs::write(&root, b"").unwrap();

    let core = torrent_core(seeder.addr, &dir.0).await;
    core.set_download_limit(id, None).await.unwrap();
    let mut events = core.subscribe_events();
    core.resume(id).await.unwrap();
    // It fails, or waits to be tried again.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(CoreEvent::DownloadStateChanged { state: DownloadState::Failed | DownloadState::Queued, reason: Some(why), .. }) = events.recv().await {
                if core.get_download(id).await.unwrap().summary.error.is_some() {
                    return why;
                }
            }
        }
    })
    .await
    .expect("it cannot run");
    std::fs::remove_file(&root).unwrap();
    std::fs::rename(&away, &root).unwrap();
    // Unless it is being tried again already.
    let _ = core.start_download(id).await;
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(names(&root), ["a.bin", "b.bin"], "its own file, not a second beside it");
    assert!(std::fs::read(root.join("a.bin")).unwrap() == content);
    core.shutdown().await.unwrap();
}

/// A person's file where one goes that was not chosen, put there while the
/// torrent runs: it is not marked as downloaded, nor its mode changed. Not
/// even when the torrent has all of its own by then, in a piece shared with
/// the file that was chosen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_file_at_an_unticked_place_is_not_marked_as_downloaded() {
    let dir = scratch("torrent-not-marked");
    let (made, _seeder, core, info) = swarm(&dir, "marks", &[("a.bin", bytes(1, 1024 * 1024 - 4096)), ("b.bin", bytes(2, 1000))]).await;
    let a = info.files.iter().position(|f| f.path.join("/") == "a.bin").unwrap();
    let id = core.create_download(slow(&made, &info, Some(512 * 1024), Some(vec![a]))).await.unwrap();
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 256 * 1024).await;
    let theirs = destination(&core, id).await.join("b.bin");
    std::fs::write(&theirs, b"a person's own").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&theirs, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    until(&core, id, DownloadState::Completed).await;
    #[cfg(unix)]
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&theirs).unwrap().permissions()) & 0o777, 0o755, "a person's file is no longer a program");
    assert!(voltget_core::motw::read(&theirs).unwrap().is_none(), "a person's file is marked as downloaded");
    core.shutdown().await.unwrap();
}

/// A file chosen in the moment the torrent ends is still downloaded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_chosen_as_a_torrent_ends_is_downloaded() {
    let dir = scratch("torrent-end-choose");
    let (made, _seeder, core, info) = swarm(&dir, "ending", &[("a.bin", bytes(1, 65_536)), ("b.bin", bytes(2, 65_536))]).await;
    let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let id = core.create_download(slow(&made, &info, None, Some(vec![at("a.bin")]))).await.unwrap();
    let (reached, go) = core.hold_torrent_for_test("finish");
    core.start_download(id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), reached).await.expect("it ends").unwrap();
    core.set_torrent_files(id, vec![at("a.bin"), at("b.bin")]).await.unwrap();
    go.send(()).unwrap();
    until(&core, id, DownloadState::Completed).await;
    let root = destination(&core, id).await;
    assert_eq!(names(&root), ["a.bin", "b.bin"]);
    assert!(std::fs::read(root.join("a.bin")).unwrap() == bytes(1, 65_536) && std::fs::read(root.join("b.bin")).unwrap() == bytes(2, 65_536));
    core.shutdown().await.unwrap();
}

/// Two choices one after the other: the last one holds, however long looking
/// for what is at the first one's file takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_last_of_two_quick_choices_of_files_holds() {
    let dir = scratch("torrent-two-choices");
    let (made, _seeder, core, info) = swarm(&dir, "choices", &[("a.bin", bytes(1, 2 * 1024 * 1024)), ("b.bin", bytes(2, 8 * 1024 * 1024))]).await;
    let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let id = core.create_download(slow(&made, &info, Some(512 * 1024), Some(vec![at("a.bin")]))).await.unwrap();
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 256 * 1024).await;
    let (reached, go) = core.hold_torrent_for_test("choice");
    let second = async {
        tokio::time::timeout(Duration::from_secs(30), reached).await.expect("the first is being told").unwrap();
        let second = core.set_torrent_files(id, vec![at("a.bin")]);
        let first_goes_on = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            go.send(()).unwrap();
        };
        tokio::join!(second, first_goes_on).0
    };
    let (first, second) = tokio::join!(core.set_torrent_files(id, vec![at("a.bin"), at("b.bin")]), second);
    first.unwrap();
    second.unwrap();
    core.set_download_limit(id, None).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    // The first choice made the file, for the moment it held.
    let root = destination(&core, id).await;
    assert!(std::fs::read(root.join("a.bin")).unwrap() == bytes(1, 2 * 1024 * 1024));
    assert!(!std::fs::read(root.join("b.bin")).is_ok_and(|c| c == bytes(2, 8 * 1024 * 1024)), "a file unticked again is not downloaded");
    core.shutdown().await.unwrap();
}

/// A file unticked part-way, and chosen in place of the finished one: the
/// torrent has only some of it, and fetches the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_unticked_part_way_is_finished_when_it_is_chosen_again() {
    unticked_part_way("torrent-part-way", false).await;
}

/// The same after the finished torrent was moved: the part it has of the file
/// is not taken for all of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_unticked_part_way_is_finished_after_a_move_too() {
    unticked_part_way("torrent-part-way-moved", true).await;
}

async fn unticked_part_way(tag: &str, move_it: bool) {
    let dir = scratch(tag);
    let (a, b) = (bytes(1, 8 * 1024 * 1024), bytes(2, 1024 * 1024));
    let (made, _seeder, core, info) = swarm(&dir, "part", &[("a.bin", a.clone()), ("b.bin", b.clone())]).await;
    let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let id = core.create_download(slow(&made, &info, Some(256 * 1024), None)).await.unwrap();
    core.set_torrent_piece_mode(id, voltget_app_api::PieceMode::Sequential).await.unwrap();
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 256 * 1024).await;
    core.set_torrent_files(id, vec![at("b.bin")]).await.unwrap();
    core.set_download_limit(id, None).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    if move_it {
        let folder = dir.0.join("moved");
        std::fs::create_dir_all(&folder).unwrap();
        core.move_torrent_data(id, folder.to_string_lossy().into_owned()).await.unwrap();
    }
    let root = destination(&core, id).await;
    assert!(std::fs::read(root.join("a.bin")).unwrap() != a, "only a part of it is there");
    core.set_torrent_files(id, vec![at("a.bin")]).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(names(&root), ["a.bin", "b.bin"]);
    assert!(std::fs::read(root.join("a.bin")).unwrap() == a && std::fs::read(root.join("b.bin")).unwrap() == b);
    core.shutdown().await.unwrap();
}

/// A person deletes the torrent's folder while it is stopped, and goes on:
/// what it fetches anew is its own. It goes on in it after the next stop, and
/// deletes it with itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_whose_folder_was_deleted_knows_the_files_it_makes_anew() {
    let dir = scratch("torrent-anew");
    let (a, b) = (bytes(1, 3 * 1024 * 1024), bytes(2, 65_536));
    let (made, _seeder, core, info) = swarm(&dir, "anew", &[("a.bin", a.clone()), ("b.bin", b.clone())]).await;
    let id = core.create_download(slow(&made, &info, Some(1024 * 1024), None)).await.unwrap();
    core.set_torrent_piece_mode(id, voltget_app_api::PieceMode::Sequential).await.unwrap();
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 1024 * 1024).await;
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    let root = destination(&core, id).await;
    std::fs::remove_dir_all(&root).unwrap();
    core.resume(id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let there = std::fs::read(root.join("a.bin")).unwrap_or_default();
        if there.starts_with(&a[..512 * 1024]) {
            break;
        }
        let (state, wrong) = (core.get_download(id).await.unwrap().summary.state, there.iter().zip(&a).filter(|(x, y)| x != y).count());
        assert!(Instant::now() < deadline, "what was deleted is not fetched again: {state:?}, {} of {} bytes long, {wrong} of them wrong", there.len(), a.len());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    core.set_download_limit(id, None).await.unwrap();
    core.resume(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(names(&root), ["a.bin", "b.bin"], "its own files, not others beside them");
    assert!(std::fs::read(root.join("a.bin")).unwrap() == a && std::fs::read(root.join("b.bin")).unwrap() == b);
    core.remove(id, true).await.unwrap();
    assert!(!root.join("a.bin").exists() && !root.join("b.bin").exists(), "its own files go with it");
    core.shutdown().await.unwrap();
}

/// A torrent is started while its drive is away and an empty folder stands in
/// its place (a mount point): with the drive back, it goes on in its files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_started_at_an_empty_mount_point_still_knows_its_files() {
    let dir = scratch("torrent-mount");
    let (a, b) = (bytes(1, 3 * 1024 * 1024), bytes(2, 65_536));
    let (made, _seeder, core, info) = swarm(&dir, "mount", &[("a.bin", a.clone()), ("b.bin", b.clone())]).await;
    let id = core.create_download(slow(&made, &info, Some(1024 * 1024), None)).await.unwrap();
    core.set_torrent_piece_mode(id, voltget_app_api::PieceMode::Sequential).await.unwrap();
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 1024 * 1024).await;
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    let root = destination(&core, id).await;
    let away = root.with_extension("away");
    std::fs::rename(&root, &away).unwrap();
    std::fs::create_dir(&root).unwrap();
    core.cut_off_torrent_start_for_test(id).await;
    std::fs::remove_dir(&root).unwrap();
    std::fs::rename(&away, &root).unwrap();
    core.set_download_limit(id, None).await.unwrap();
    core.resume(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(names(&root), ["a.bin", "b.bin"], "its own files, not others beside them");
    assert!(std::fs::read(root.join("a.bin")).unwrap() == a && std::fs::read(root.join("b.bin")).unwrap() == b);
    core.shutdown().await.unwrap();
}

/// A-02: a person puts another file in place of one of a running torrent's,
/// and then only takes the tick off a third: the torrent looks at what is
/// there before it goes on, and does not write into theirs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn any_choice_of_files_finds_one_that_was_replaced() {
    let dir = scratch("torrent-any-choice");
    let a = bytes(1, 6 * 1024 * 1024);
    let (made, _seeder, core, info) = swarm(&dir, "any", &[("a.bin", a.clone()), ("b.bin", bytes(2, 65_536))]).await;
    let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let id = core.create_download(slow(&made, &info, Some(128 * 1024), None)).await.unwrap();
    core.set_torrent_piece_mode(id, voltget_app_api::PieceMode::Sequential).await.unwrap();
    core.start_download(id).await.unwrap();
    until_recorded(&dir, id, at("a.bin")).await;
    let root = destination(&core, id).await;
    let theirs = vec![9u8; a.len()];
    replace(&root.join("a.bin"), &theirs).await;
    core.set_torrent_files(id, vec![at("a.bin")]).await.unwrap();
    core.set_download_limit(id, None).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("a.bin")).unwrap() == theirs, "a person's file was written into");
    assert!(std::fs::read(root.join("a (1).bin")).unwrap() == a);
    core.shutdown().await.unwrap();
}

/// A file unticked part-way and ticked again in the moment the torrent ends:
/// the torrent is not finished with a part of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_part_of_a_file_ticked_again_as_the_torrent_ends_is_not_all_of_it() {
    let dir = scratch("torrent-end-again");
    let (a, b) = (bytes(1, 8 * 1024 * 1024), bytes(2, 1024 * 1024));
    let (made, _seeder, core, info) = swarm(&dir, "endagain", &[("a.bin", a.clone()), ("b.bin", b.clone())]).await;
    let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let id = core.create_download(slow(&made, &info, Some(256 * 1024), None)).await.unwrap();
    core.set_torrent_piece_mode(id, voltget_app_api::PieceMode::Sequential).await.unwrap();
    let (reached, go) = core.hold_torrent_for_test("finish");
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 256 * 1024).await;
    core.set_torrent_files(id, vec![at("b.bin")]).await.unwrap();
    core.set_download_limit(id, None).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), reached).await.expect("it ends").unwrap();
    let root = destination(&core, id).await;
    assert!(std::fs::read(root.join("a.bin")).unwrap() != a, "only a part of it is there");
    core.set_torrent_files(id, vec![at("a.bin"), at("b.bin")]).await.unwrap();
    go.send(()).unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert!(std::fs::read(root.join("a.bin")).unwrap() == a, "finished with a part of a file");
    assert!(std::fs::read(root.join("b.bin")).unwrap() == b);
    core.shutdown().await.unwrap();
}

/// One more file chosen as the torrent ends, and then paused: it is paused,
/// not left waiting for a turn that never comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_as_a_torrent_ends_with_more_chosen_is_a_pause() {
    let dir = scratch("torrent-end-pause");
    let (made, _seeder, core, info) = swarm(&dir, "endpause", &[("a.bin", bytes(1, 65_536)), ("b.bin", bytes(2, 65_536))]).await;
    let at = |name: &str| info.files.iter().position(|f| f.path.join("/") == name).unwrap();
    let id = core.create_download(slow(&made, &info, None, Some(vec![at("a.bin")]))).await.unwrap();
    let (reached, go) = core.hold_torrent_for_test("finish");
    core.start_download(id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), reached).await.expect("it ends").unwrap();
    core.set_torrent_files(id, vec![at("a.bin"), at("b.bin")]).await.unwrap();
    let ends = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        go.send(()).unwrap();
    };
    tokio::join!(core.pause(id), ends).0.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    until(&core, id, DownloadState::Paused).await;
    core.resume(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(names(&destination(&core, id).await), ["a.bin", "b.bin"]);
    core.shutdown().await.unwrap();
}

/// After a crash, nothing recorded: the file may be the torrent's own. Stopped
/// again before the look into it was over, that is still so at the next start:
/// it goes on in its file and does not fetch it all again beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_look_into_an_interrupted_torrents_file_that_is_stopped_is_taken_up_again() {
    let dir = scratch("torrent-look-again");
    let content = bytes(1, 3 * 1024 * 1024);
    let (made, seeder, core, info) = swarm(&dir, "again", &[("a.bin", content.clone())]).await;
    let id = core.create_download(slow(&made, &info, Some(512 * 1024), None)).await.unwrap();
    core.start_download(id).await.unwrap();
    until_bytes(&core, id, 1024 * 1024).await;
    core.pause(id).await.unwrap();
    until(&core, id, DownloadState::Paused).await;
    let root = destination(&core, id).await;
    core.shutdown().await.unwrap();
    // As a crash while it checked its files leaves the list.
    let store = dir.0.join("state").join("voltget-jobs.json");
    let mut list: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    let job = list["jobs"].as_array_mut().unwrap().iter_mut().find(|j| j["id"] == id.0).unwrap();
    job["state"] = "downloading".into();
    job["downloaded_bytes"] = 0.into();
    job.as_object_mut().unwrap().remove("owned");
    std::fs::write(&store, serde_json::to_vec(&list).unwrap()).unwrap();
    std::fs::OpenOptions::new().write(true).open(root.join("a.bin")).unwrap().set_modified(std::time::SystemTime::now() + Duration::from_secs(60)).unwrap();

    let core = torrent_core(seeder.addr, &dir.0).await;
    core.set_download_limit(id, None).await.unwrap();
    let (reached, go) = core.hold_torrent_for_test("look");
    core.resume(id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), reached).await.expect("it looks into the folder").unwrap();
    core.pause(id).await.unwrap();
    go.send(()).unwrap();
    until(&core, id, DownloadState::Paused).await;
    core.resume(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(names(&root), ["a.bin"], "one file, not a second beside it");
    assert!(std::fs::read(root.join("a.bin")).unwrap() == content);
    core.shutdown().await.unwrap();
}

// ── finished, and not yet written down ─────────────────────────────────────

/// F03: the list cannot be saved while a download finishes. The user is told;
/// the engine's receipt stays; a start that reads the old list finds the
/// download finished, asks the server for nothing and makes no second file.
#[tokio::test]
async fn a_download_finished_before_the_list_was_saved_is_found_finished() {
    let dir = scratch("receipt");
    let body = Behaviour::pseudo_random(3 * 1024 * 1024);
    for (tag, ranges, named) in [("ranges", true, None), ("stream", false, None), ("named by the server", true, Some("attachment; filename=\"setup.exe\""))] {
        let home = dir.0.join(tag);
        std::fs::create_dir_all(home.join("downloads")).unwrap();
        let origin = TestOrigin::start(Behaviour { support_ranges: ranges, advertise_accept_ranges: ranges, throttle_bps: Some(2 * 1024 * 1024), content_disposition: named.map(str::to_string), ..Behaviour::serving(body.clone()) }).await.unwrap();
        let core = VoltGetCore::start(config(&home)).await.unwrap();
        let mut events = core.subscribe_events();
        let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
        until(&core, id, DownloadState::Downloading).await;
        // Its staging is chosen and on disk by now; then the list is a folder,
        // and no save of it can succeed.
        let store = home.join("state").join("voltget-jobs.json");
        let deadline = Instant::now() + Duration::from_secs(20);
        let before = loop {
            let b = std::fs::read(&store).unwrap_or_default();
            let v: serde_json::Value = serde_json::from_slice(&b).unwrap_or_default();
            if v["jobs"][0]["staging"].is_string() && v["jobs"][0]["state"] != "completed" {
                break b;
            }
            assert!(Instant::now() < deadline, "{tag}: {v}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        std::fs::remove_file(&store).unwrap();
        std::fs::create_dir(&store).unwrap();
        until(&core, id, DownloadState::Completed).await;
        let at = destination(&core, id).await;
        assert_eq!(at.ends_with("setup.exe"), named.is_some(), "{tag}: {}", at.display());
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(events.recv().await, Ok(CoreEvent::StoreFailing { why: Some(_) })) {}
        })
        .await
        .expect("the user is told that the list cannot be saved");
        assert!(core.snapshot().await.store_failing.is_some());
        let receipt = home.join("state").join("downloads").join(id.0.to_string());
        assert!(receipt.is_dir(), "{tag}: the receipt stays until the list is saved");
        // As a crash leaves it: nothing more is written.
        core.shutdown().await.unwrap_err();
        drop(core);
        std::fs::remove_dir(&store).unwrap();
        std::fs::write(&store, &before).unwrap();

        let asked = origin.stats().total_requests.load(Ordering::Relaxed);
        let core = VoltGetCore::start(config(&home)).await.unwrap();
        let d = core.get_download(id).await.unwrap().summary;
        assert_eq!((d.state, d.downloaded_bytes, d.total_bytes), (DownloadState::Completed, body.len() as u64, Some(body.len() as u64)), "{tag}");
        assert_eq!(PathBuf::from(&d.destination), at, "{tag}");
        assert!(std::fs::read(&at).unwrap() == body.as_ref());
        assert_eq!(std::fs::read_dir(home.join("downloads")).unwrap().count(), 1, "{tag}: no second file");
        assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), asked, "{tag}: the server was asked again");
        assert!(!receipt.exists(), "{tag}: the list is saved, so the receipt is gone");
        // It is the download's own file as any finished one is.
        core.remove(id, true).await.unwrap();
        assert!(!at.exists(), "{tag}");
        core.shutdown().await.unwrap();
    }
}

/// The list is saved again by itself once it can be, and says so; what waited
/// for it is cleared up.
#[tokio::test]
async fn a_list_that_can_be_saved_again_is_saved_without_being_asked() {
    let dir = scratch("again");
    let origin = TestOrigin::start(Behaviour { throttle_bps: Some(1024 * 1024), ..Behaviour::serving(Behaviour::pseudo_random(1024 * 1024)) }).await.unwrap();
    let mut cfg = config(&dir.0);
    cfg.retry_timing.tick = Duration::from_millis(50);
    let core = VoltGetCore::start(cfg).await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    until(&core, id, DownloadState::Downloading).await;
    let store = dir.0.join("state").join("voltget-jobs.json");
    std::fs::remove_file(&store).unwrap();
    std::fs::create_dir(&store).unwrap();
    let mut events = core.subscribe_events();
    until(&core, id, DownloadState::Completed).await;
    let receipt = dir.0.join("state").join("downloads").join(id.0.to_string());
    assert!(receipt.is_dir());
    std::fs::remove_dir(&store).unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !matches!(events.recv().await, Ok(CoreEvent::StoreFailing { why: None })) {}
    })
    .await
    .expect("saved again, and said");
    let deadline = Instant::now() + Duration::from_secs(10);
    while receipt.exists() {
        assert!(Instant::now() < deadline, "the receipt was never cleared");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(core.snapshot().await.store_failing.is_none());
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    assert_eq!(saved["jobs"][0]["state"], "completed");
    core.shutdown().await.unwrap();
}
