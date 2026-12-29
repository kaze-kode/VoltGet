// SPDX-License-Identifier: AGPL-3.0-only
//! Unfinished downloads are staged, not left in the user's folder.
//!
//! Through the whole Core and a real origin: the destination folder holds
//! nothing but finished files while a download is paused, across a restart
//! of VoltGet, and after it finishes; a download an earlier build left
//! beside its file (`.voltget-part`, `.voltget-resume.*`) is moved at start
//! and resumes without fetching again what it had; Remove takes staged data
//! with it. The origin counts every body byte it sends, so "resumed" means
//! the bytes on disk were reused, not that a progress bar said so.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
const SIZE: u64 = 12 * MIB;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(908),
        ipv6_if_index: 908,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for staging tests".into(),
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

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("voltget-staging-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    d
}

async fn core(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    VoltGetCore::start(cfg).await.expect("core starts")
}

async fn wait(core: &VoltGetCore, id: DownloadId, within: Duration, what: &str, pred: impl Fn(&voltget_app_api::DownloadDetails) -> bool) {
    let deadline = Instant::now() + within;
    loop {
        let d = core.get_download(id).await.expect("download exists");
        if pred(&d) {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: state {:?}, {} bytes, error {:?}", d.summary.state, d.summary.downloaded_bytes, d.summary.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn sent(o: &TestOrigin) -> u64 {
    o.stats().body_bytes_sent.load(Ordering::Relaxed)
}

/// What is in a folder, sorted.
fn listing(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    v.sort();
    v
}

async fn origin(body: bytes::Bytes) -> TestOrigin {
    let mut b = Behaviour::serving(body);
    b.etag = Some("\"v1\"".into());
    b.throttle_bps = Some(MIB);
    TestOrigin::start(b).await.unwrap()
}

async fn start_and_pause(core: &VoltGetCore, origin: &TestOrigin) -> (DownloadId, u64) {
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("setup.bin".into());
    let id = core.create_download(req).await.unwrap();
    wait(core, id, Duration::from_secs(60), "reaching the pause point", |d| d.summary.downloaded_bytes >= SIZE * 2 / 5).await;
    core.pause(id).await.unwrap();
    wait(core, id, Duration::from_secs(20), "pausing", |d| d.summary.state == DownloadState::Paused).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    (id, core.get_download(id).await.unwrap().summary.downloaded_bytes)
}

/// What the origin sent for the resume beyond the part still missing. Not
/// all of it is fetched again: with several connections the engine opens
/// some it then lets go (a tail raced, a range handed over), and what the
/// origin had already pushed into those sockets counts here. Measured at
/// 0.5-1.8 MiB on RC2 529295e, Phase 3 950b9aa and the integration alike,
/// more under load (50-v1-three-lane-integration/final-gate/g4-attribution).
/// Starting over would send the whole file again, far past this.
const OVER_SEND: u64 = 4 * MIB;

/// Resume to the end. Returns what the origin sent for it, where the file
/// is, and what the download says it restored from the earlier attempt.
async fn resume_and_finish(core: &VoltGetCore, origin: &TestOrigin, id: DownloadId, body: &[u8]) -> (u64, PathBuf, u64) {
    let before = sent(origin);
    origin.set(|b| b.throttle_bps = None);
    core.resume(id).await.unwrap();
    wait(core, id, Duration::from_secs(60), "finishing", |d| d.summary.state.is_terminal()).await;
    let d = core.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
    let got = std::fs::read(&d.summary.destination).unwrap();
    assert_eq!(hex::encode(Sha256::digest(&got)), hex::encode(Sha256::digest(body)), "the finished file is not the origin's");
    (sent(origin) - before, PathBuf::from(&d.summary.destination), d.resumed_bytes)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_download_leaves_nothing_in_its_folder_and_resumes_after_a_restart() {
    let dir = scratch("clean");
    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(body.clone()).await;
    let c = core(&dir).await;
    let (id, kept) = start_and_pause(&c, &o).await;

    // Paused: the folder the user chose is empty.
    assert_eq!(listing(&dir.join("downloads")), Vec::<String>::new(), "nothing of an unfinished download is in its folder");
    let payload = dir.join("state").join("staging").join(format!("{}.part", id.0));
    let meta = dir.join("state").join("downloads").join(id.0.to_string());
    assert!(payload.is_file(), "the payload is staged");
    assert!(meta.join("resume.json").is_file(), "the resume state is in the data folder: {:?}", listing(&meta));

    // Quit and start again: it is found by its id, not by a file beside it.
    c.shutdown().await.unwrap();
    let c = core(&dir).await;
    let (extra, finished, restored) = resume_and_finish(&c, &o, id, &body).await;
    eprintln!("staged: kept {kept}, restored {restored}, resumed with {extra} more of {SIZE}");
    assert_eq!(restored, kept, "the staged payload was not reused: restored {restored} of the {kept} kept");
    assert!(extra <= SIZE - kept + OVER_SEND, "resumed with {extra} bytes: far more than the {} missing", SIZE - kept);

    assert_eq!(listing(&dir.join("downloads")), vec!["setup.bin".to_string()], "only the finished file");
    assert_eq!(finished, dir.join("downloads").join("setup.bin"));
    assert!(!payload.exists(), "the payload became the finished file");
    // Once the finished download's record is on disk.
    let deadline = Instant::now() + Duration::from_secs(10);
    while meta.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!meta.exists(), "nothing of the finished download is left in the data folder: {:?}", listing(&meta));
    c.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Put a staged download back the way an earlier build kept it: the part
/// file and resume files beside the destination, and no staging recorded.
/// `in_place`: with no part file, the data under the final name itself.
fn as_an_earlier_build_left_it(dir: &Path, id: DownloadId, in_place: bool) {
    let dest = dir.join("downloads").join("setup.bin");
    let payload = dir.join("state").join("staging").join(format!("{}.part", id.0));
    let meta = dir.join("state").join("downloads").join(id.0.to_string());
    let data = if in_place { dest.clone() } else { dir.join("downloads").join("setup.bin.voltget-part") };
    std::fs::rename(&payload, &data).unwrap();
    for (from, to) in [("resume.json", ".voltget-resume.json"), ("resume.bak", ".voltget-resume.bak"), ("written.json", ".voltget-resume.written.json")] {
        if meta.join(from).is_file() {
            std::fs::rename(meta.join(from), dir.join("downloads").join(format!("setup.bin{to}"))).unwrap();
        }
    }
    let _ = std::fs::remove_dir_all(&meta);
    forget_staging(dir);
    assert!(data.is_file());
}

/// The one download's record, without the staging folder it names.
fn forget_staging(dir: &Path) {
    let store = dir.join("state").join("voltget-jobs.json");
    let text = std::fs::read_to_string(&store).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&text).unwrap();
    let mut cleared = 0;
    fn strip(v: &mut serde_json::Value, n: &mut u32) {
        match v {
            serde_json::Value::Object(m) => {
                if m.remove("staging").is_some() {
                    *n += 1;
                }
                m.values_mut().for_each(|x| strip(x, n));
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(|x| strip(x, n)),
            _ => {}
        }
    }
    strip(&mut json, &mut cleared);
    assert_eq!(cleared, 1, "one staged record");
    std::fs::write(&store, serde_json::to_vec(&json).unwrap()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_earlier_builds_partial_is_moved_at_start_and_resumes_without_starting_over() {
    let dir = scratch("legacy");
    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(body.clone()).await;
    let c = core(&dir).await;
    let (id, kept) = start_and_pause(&c, &o).await;
    c.shutdown().await.unwrap();
    as_an_earlier_build_left_it(&dir, id, false);
    assert!(listing(&dir.join("downloads")).iter().any(|n| n.ends_with(".voltget-part")));

    // Upgrade: the next start moves it before anything runs.
    let started = Instant::now();
    let c = core(&dir).await;
    eprintln!("start with one legacy partial: {:?}", started.elapsed());
    assert_eq!(listing(&dir.join("downloads")), Vec::<String>::new(), "the folder is clean after the upgrade");
    assert!(dir.join("state").join("staging").join(format!("{}.part", id.0)).is_file());
    let (extra, _, restored) = resume_and_finish(&c, &o, id, &body).await;
    eprintln!("legacy: kept {kept}, restored {restored}, resumed with {extra} more of {SIZE}");
    assert_eq!(restored, kept, "the moved partial was not reused: restored {restored} of the {kept} kept");
    assert!(extra <= SIZE - kept + OVER_SEND, "resumed with {extra} bytes: far more than the {} missing", SIZE - kept);
    assert_eq!(listing(&dir.join("downloads")), vec!["setup.bin".to_string()]);
    c.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// What the user has under the download's name, as long as the download
/// itself: no length tells the two apart.
fn theirs() -> Vec<u8> {
    vec![0x5A; SIZE as usize]
}

/// The three resume files as [`as_an_earlier_build_left_it`] puts them beside
/// the destination.
fn resume_files_beside(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let beside: Vec<(PathBuf, Vec<u8>)> = ["json", "bak", "written.json"]
        .iter()
        .map(|s| dir.join("downloads").join(format!("setup.bin.voltget-resume.{s}")))
        .filter_map(|p| std::fs::read(&p).ok().map(|b| (p, b)))
        .collect();
    assert!(!beside.is_empty(), "no resume state was left");
    beside
}

/// What is in the download folder but the small resume files, which stay
/// where an earlier build left them when there is no part file to move.
fn but_resume_files(dir: &Path) -> Vec<String> {
    listing(&dir.join("downloads")).into_iter().filter(|n| !n.contains(".voltget-resume")).collect()
}

/// A-02: the resume state says a download is under way, its part file is
/// gone, and a file of the user's has its name. Nothing says whose that file
/// is, so it is the user's: the start leaves it, and the resume downloads
/// from the beginning and saves beside it. (The oldest builds wrote under the
/// final name itself; what they left is not taken up again either.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_users_file_under_the_name_is_left_alone_by_a_start_and_a_resume() {
    let dir = scratch("inplace");
    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(body.clone()).await;
    let c = core(&dir).await;
    let (id, _) = start_and_pause(&c, &o).await;
    c.shutdown().await.unwrap();
    as_an_earlier_build_left_it(&dir, id, true);
    let dest = dir.join("downloads").join("setup.bin");
    std::fs::write(&dest, theirs()).unwrap();

    let c = core(&dir).await;
    assert!(std::fs::read(&dest).is_ok_and(|b| b == theirs()), "the start took the user's file");
    let (_, finished, restored) = resume_and_finish(&c, &o, id, &body).await;
    assert_eq!(restored, 0, "the user's file counted as progress");
    assert_eq!(finished, dir.join("downloads").join("setup (1).bin"));
    assert!(std::fs::read(&dest).unwrap() == theirs(), "the resume changed the user's file");
    assert_eq!(but_resume_files(&dir), vec!["setup (1).bin".to_string(), "setup.bin".to_string()]);

    // Finished: removing it from the list leaves both files.
    c.remove(id, false).await.unwrap();
    assert_eq!(but_resume_files(&dir), vec!["setup (1).bin".to_string(), "setup.bin".to_string()]);
    c.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A-02: an earlier build took a file from under the final name into staging,
/// and stopped before it was done. It may be the user's own: the next start
/// puts it back, whether that build had saved where it staged the download or
/// not, and whatever has become of the download since.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_an_earlier_build_took_is_put_back_whatever_became_of_the_download() {
    for became in ["paused", "completed", "removed"] {
        let dir = scratch(&format!("taken-{became}"));
        let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
        let o = origin(body.clone()).await;
        let c = core(&dir).await;
        let (id, _) = start_and_pause(&c, &o).await;
        c.shutdown().await.unwrap();
        drop(c);
        let dest = dir.join("downloads").join("setup.bin");
        let payload = dir.join("state").join("staging").join(format!("{}.part", id.0));
        let note = dir.join("state").join("downloads").join(id.0.to_string()).join("migration.json");
        std::fs::write(&payload, theirs()).unwrap();
        std::fs::create_dir_all(note.parent().unwrap()).unwrap();
        std::fs::write(&note, serde_json::to_vec(&serde_json::json!({ "destination": dest, "from": dest, "payload": payload })).unwrap()).unwrap();
        let store = dir.join("state").join("voltget-jobs.json");
        let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
        match became {
            "removed" => json["jobs"] = serde_json::json!([]),
            state => json["jobs"][0]["state"] = state.into(),
        }
        std::fs::write(&store, serde_json::to_vec(&json).unwrap()).unwrap();

        let c = core(&dir).await;
        assert!(std::fs::read(&dest).is_ok_and(|b| b == theirs()), "{became}: the user's file was not put back");
        assert!(!payload.exists() && !note.exists(), "{became}");
        if became == "paused" {
            let (_, finished, restored) = resume_and_finish(&c, &o, id, &body).await;
            assert_eq!(restored, 0, "the user's file counted as progress");
            assert_eq!(finished, dir.join("downloads").join("setup (1).bin"));
            assert!(std::fs::read(&dest).unwrap() == theirs(), "the resume changed the user's file");
        }
        c.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A-02: the same when VoltGet itself starts the download again, with nobody
/// looking: it was running when VoltGet was ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_users_file_under_the_name_is_left_alone_when_a_download_starts_by_itself() {
    let dir = scratch("byitself");
    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(body.clone()).await;
    let c = core(&dir).await;
    let (id, _) = start_and_pause(&c, &o).await;
    c.shutdown().await.unwrap();
    drop(c);
    as_an_earlier_build_left_it(&dir, id, true);
    let dest = dir.join("downloads").join("setup.bin");
    std::fs::write(&dest, theirs()).unwrap();
    // As a process ended in the middle leaves the record.
    let store = dir.join("state").join("voltget-jobs.json");
    let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    json["jobs"][0]["state"] = "downloading".into();
    std::fs::write(&store, serde_json::to_vec(&json).unwrap()).unwrap();

    o.set(|b| b.throttle_bps = None);
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.resume_interrupted = true;
    let c = VoltGetCore::start(cfg).await.expect("core starts");
    wait(&c, id, Duration::from_secs(60), "finishing by itself", |d| d.summary.state.is_terminal()).await;
    let d = c.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
    assert!(std::fs::read(&dest).is_ok_and(|b| b == theirs()), "the user's file was taken or changed");
    assert_eq!(PathBuf::from(&d.summary.destination), dir.join("downloads").join("setup (1).bin"));
    assert!(std::fs::read(&d.summary.destination).unwrap() == body.as_ref(), "the download is exact");
    c.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A-02: Cancel and Remove, with and without "delete files", of a download
/// kept beside its destination whose part file is gone: the file under the
/// name stays. So does a finished download's own file when an old resume
/// file beside it still says "under way" and only the row is removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_users_file_under_the_name_survives_cancel_and_remove() {
    let dir = scratch("cancelremove");
    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(body.clone()).await;
    let c = core(&dir).await;
    let (id, _) = start_and_pause(&c, &o).await;
    c.shutdown().await.unwrap();
    drop(c);
    as_an_earlier_build_left_it(&dir, id, true);
    let dest = dir.join("downloads").join("setup.bin");
    let resume = resume_files_beside(&dir);
    let store = dir.join("state").join("voltget-jobs.json");
    let record = std::fs::read(&store).unwrap();
    // As the start finds it: nothing beside the destination. The user's file
    // and the resume state are put there once VoltGet runs.
    let clear = || {
        let _ = std::fs::remove_file(&dest);
        resume.iter().for_each(|(p, _)| drop(std::fs::remove_file(p)));
    };
    let put = || {
        std::fs::write(&dest, theirs()).unwrap();
        resume.iter().for_each(|(p, b)| std::fs::write(p, b).unwrap());
    };

    for what in ["cancel", "remove", "remove with files", "cancel, then remove with files"] {
        clear();
        std::fs::write(&store, &record).unwrap();
        let c = core(&dir).await;
        assert_eq!(c.get_download(id).await.unwrap().summary.state, DownloadState::Paused, "{what}");
        put();
        if what.starts_with("cancel") {
            c.cancel(id).await.unwrap();
            assert!(std::fs::read(&dest).is_ok_and(|b| b == theirs()), "{what}: Cancel took the user's file");
            put();
        }
        if what.contains("remove") {
            c.remove(id, what.ends_with("files")).await.unwrap();
        }
        assert!(std::fs::read(&dest).is_ok_and(|b| b == theirs()), "{what}: the user's file is gone or changed");
        c.shutdown().await.unwrap();
    }

    // Finished under its own name, its record naming no staging folder (as
    // an earlier build's does), beside an old resume file.
    clear();
    std::fs::write(&store, &record).unwrap();
    let c = core(&dir).await;
    let (_, finished, _) = resume_and_finish(&c, &o, id, &body).await;
    assert_eq!(finished, dest);
    c.shutdown().await.unwrap();
    drop(c);
    forget_staging(&dir);
    let c = core(&dir).await;
    resume.iter().for_each(|(p, b)| std::fs::write(p, b).unwrap());
    c.remove(id, false).await.unwrap();
    assert!(std::fs::read(&dest).is_ok_and(|b| b == body.as_ref()), "removing the row deleted the finished file");
    c.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_takes_the_staged_data_with_it() {
    let dir = scratch("remove");
    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(body).await;
    let c = core(&dir).await;
    let (id, _) = start_and_pause(&c, &o).await;
    let payload = dir.join("state").join("staging").join(format!("{}.part", id.0));
    assert!(payload.is_file());
    c.remove(id, false).await.unwrap();
    assert!(!payload.exists(), "the staged payload is removed with the download");
    assert!(!dir.join("state").join("downloads").join(id.0.to_string()).exists());
    assert_eq!(listing(&dir.join("downloads")), Vec::<String>::new());
    c.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A destination on another volume stages at that volume's root, hidden and
/// private, and finishes by a rename there. Set VOLTGET_TEST_SECOND_VOLUME
/// to a folder on a volume other than the temp folder's (e.g.
/// `D:\voltget-qa`); the test removes that folder, and the `.VoltGet`
/// folder at the volume root if it made it. Linux stages in the download
/// folder instead: the next test.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs VOLTGET_TEST_SECOND_VOLUME on another volume"]
async fn a_download_to_another_volume_stages_at_its_root_hidden_and_private() {
    let Ok(other) = std::env::var("VOLTGET_TEST_SECOND_VOLUME") else { return };
    let other = PathBuf::from(other);
    let root = voltget_core::storage::volume_root(&other).expect("a volume");
    let voltget_dir = root.join(".VoltGet");
    let made_root = !voltget_dir.exists();
    let dir = scratch("othervol");
    let downloads = other.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    assert!(!voltget_core::storage::same_volume(&dir, &downloads), "the folder must be on another volume");

    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(body.clone()).await;
    let mut cfg = CoreConfig::new(dir.join("state"), downloads.clone());
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    let c = VoltGetCore::start(cfg).await.unwrap();
    let (id, _) = start_and_pause(&c, &o).await;

    let part = c.partial_file(id).await.unwrap();
    eprintln!("staged at {}", part.display());
    assert!(part.starts_with(&voltget_dir), "staged at the volume root: {}", part.display());
    assert!(part.is_file());
    assert_eq!(listing(&downloads), Vec::<String>::new(), "nothing in the destination folder");
    {
        use std::os::windows::fs::MetadataExt;
        if made_root {
            let attrs = std::fs::metadata(&voltget_dir).unwrap().file_attributes();
            assert_eq!(attrs & 0x6, 0x6, "the volume-root folder is hidden and system");
        }
        // Protected ACLs: nothing inherited from the volume root, on any of
        // the three folders (whoever can rename `.VoltGet` or `staging`
        // aside can put another folder under this user's key).
        for folder in [voltget_dir.as_path(), &voltget_dir.join("staging"), part.parent().unwrap()] {
            let out = std::process::Command::new("icacls").arg(folder).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).to_string();
            eprintln!("{text}");
            assert!(!text.contains("(I)"), "no inherited entries on a staging folder: {text}");
            assert!(!text.contains("Everyone") && !text.contains("Authenticated Users") && !text.contains(r"BUILTIN\Users"), "no broad groups: {text}");
            assert!(voltget_core::storage::own_dir(folder, true).is_ok(), "this user's own, and private: {text}");
        }
    }

    let started = Instant::now();
    let (extra, finished, _) = resume_and_finish(&c, &o, id, &body).await;
    eprintln!("other volume: finished in {:?}, {extra} more bytes", started.elapsed());
    assert_eq!(finished, downloads.join("setup.bin"));
    assert!(!part.exists());
    assert_eq!(listing(&downloads), vec!["setup.bin".to_string()]);
    c.shutdown().await.unwrap();

    let _ = std::fs::remove_dir_all(&other);
    if made_root {
        std::fs::remove_dir_all(&voltget_dir).unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Linux, on a file system other than the data folder's: the staging folder
/// lies in the download folder, and each of its three folders is the user's
/// own and private. In a folder others can write in (as `/tmp` is) there is
/// none, and the unfinished data stays beside its file. Either way the
/// download pauses, resumes and finishes. Set VOLTGET_TEST_SECOND_VOLUME to
/// a folder on another file system (e.g. `/dev/shm/voltget-qa`); the test
/// removes it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs VOLTGET_TEST_SECOND_VOLUME on another file system"]
async fn on_linux_another_file_system_stages_privately_or_not_at_all() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(other) = std::env::var("VOLTGET_TEST_SECOND_VOLUME") else { return };
    let other = PathBuf::from(other);
    let dir = scratch("linuxvol");
    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    for (name, mode, staged) in [("own", 0o755, true), ("group", 0o775, false), ("shared", 0o1777, false)] {
        let downloads = other.join(name);
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::set_permissions(&downloads, std::fs::Permissions::from_mode(mode)).unwrap();
        assert!(!voltget_core::storage::same_volume(&dir, &downloads), "the folder must be on another file system");

        let o = origin(body.clone()).await;
        let mut cfg = CoreConfig::new(dir.join(format!("state-{name}")), downloads.clone());
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        let c = VoltGetCore::start(cfg).await.unwrap();
        let (id, _) = start_and_pause(&c, &o).await;

        let part = c.partial_file(id).await.unwrap();
        eprintln!("{name} ({mode:o}): unfinished data at {}", part.display());
        assert!(part.is_file());
        let base = downloads.join(".VoltGet");
        if staged {
            assert!(part.starts_with(base.join("staging")), "staged in the folder: {}", part.display());
            for p in [base.as_path(), &base.join("staging"), part.parent().unwrap()] {
                let m = std::fs::symlink_metadata(p).unwrap();
                assert!(m.file_type().is_dir(), "{}", p.display());
                assert_eq!(m.mode() & 0o7777, 0o700, "{}", p.display());
                assert_eq!(m.uid(), std::fs::metadata(&dir).unwrap().uid(), "{}", p.display());
            }
            assert_eq!(listing(&downloads), vec![".VoltGet".to_string()], "nothing else in the destination folder");
        } else {
            assert_eq!(part.parent(), Some(downloads.as_path()), "kept beside its file: {}", part.display());
            assert!(!base.exists(), "no staging folder in a folder others can write in");
        }

        let (_, finished, _) = resume_and_finish(&c, &o, id, &body).await;
        assert_eq!(finished, downloads.join("setup.bin"));
        assert!(!part.exists());
        let left: Vec<String> = listing(&downloads).into_iter().filter(|n| n != ".VoltGet").collect();
        assert_eq!(left, vec!["setup.bin".to_string()], "{name}: only the finished file is left");
        c.shutdown().await.unwrap();
    }
    let _ = std::fs::remove_dir_all(&other);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Linux (F2 item 3): a paused download whose staging folder (on a file
/// system other than the data folder's) was swapped for a link, opened to
/// others, or replaced by a file is not resumed from: nothing behind the link
/// is touched, no byte kept there is trusted, and the download starts over
/// (the same policy as on Windows). One left intact resumes and finishes. Set
/// VOLTGET_TEST_SECOND_VOLUME as for the test above; the test removes it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs VOLTGET_TEST_SECOND_VOLUME on another file system"]
async fn on_linux_a_staging_folder_that_changed_while_paused_is_not_resumed_from() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(other) = std::env::var("VOLTGET_TEST_SECOND_VOLUME") else { return };
    let other = PathBuf::from(other);
    let dir = scratch("linuxswap");
    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    for case in ["link", "opened", "file", "intact"] {
        let downloads = other.join(case);
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::set_permissions(&downloads, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!voltget_core::storage::same_volume(&dir, &downloads), "the folder must be on another file system");
        let o = origin(body.clone()).await;
        let mut cfg = CoreConfig::new(dir.join(format!("state-{case}")), downloads.clone());
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        let c = VoltGetCore::start(cfg).await.unwrap();
        let (id, _) = start_and_pause(&c, &o).await;
        let part = c.partial_file(id).await.unwrap();
        let staged = part.parent().unwrap().to_path_buf();
        assert!(staged.starts_with(downloads.join(".VoltGet")), "{case}: staged in the folder: {}", part.display());

        // What a link would point at: a private folder of this user's with
        // a file under the part's own name.
        let victim = dir.join(format!("victim-{case}"));
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o700)).unwrap();
        let victim_part = victim.join(part.file_name().unwrap());
        std::fs::write(&victim_part, b"theirs").unwrap();
        // Moved aside on its own file system: a rename does not cross two.
        let aside = other.join(format!("aside-{case}"));
        match case {
            "link" => {
                std::fs::rename(&staged, &aside).unwrap();
                std::os::unix::fs::symlink(&victim, &staged).unwrap();
            }
            "opened" => std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o770)).unwrap(),
            "file" => {
                std::fs::rename(&staged, &aside).unwrap();
                std::fs::write(&staged, b"not a folder").unwrap();
            }
            _ => {}
        }

        if case == "intact" {
            let (_, finished, _) = resume_and_finish(&c, &o, id, &body).await;
            assert_eq!(finished, downloads.join("setup.bin"));
        } else {
            // Not one byte kept there is trusted: it finishes from nothing,
            // beside its file, or in the folder once that is closed.
            finish_from_nothing(&c, &o, id, &body, case).await;
            assert_eq!(std::fs::read(&victim_part).unwrap(), b"theirs", "{case}: the file behind the link is untouched");
            let inside: Vec<String> = listing(&victim);
            assert_eq!(inside, vec![part.file_name().unwrap().to_string_lossy().into_owned()], "{case}: nothing was made behind the link");
            assert_eq!(std::fs::symlink_metadata(&victim).unwrap().mode() & 0o7777, 0o700, "{case}");
            assert_eq!(listing(&downloads), vec![".VoltGet".to_string(), "setup.bin".to_string()], "{case}: only the finished file was added");
            match case {
                "link" => assert!(std::fs::symlink_metadata(&staged).unwrap().file_type().is_symlink(), "the link was not removed"),
                "opened" => assert_eq!(std::fs::symlink_metadata(&staged).unwrap().mode() & 0o7777, 0o700, "the folder was closed"),
                _ => assert_eq!(std::fs::read(&staged).unwrap(), b"not a folder"),
            }
        }
        c.shutdown().await.unwrap();
    }
    let _ = std::fs::remove_dir_all(&other);
    let _ = std::fs::remove_dir_all(&dir);
}


// ---- Audit run 3, F15 (F2 item 3): a recorded staging folder is checked again whenever it is used ----
//
// A download whose destination is on another volume stages at that volume's
// root, `<volume>\.VoltGet\staging\<key>\<id>.part`, and records the path.
// Between two starts, or while it is paused, another user of the computer
// could rename a folder of that path aside and put a folder or a junction of
// theirs under its name. These tests put a paused download's payload where
// such a folder is (on the temp folder's own volume, in a folder given a
// data drive's root ACL), record it there as the app records it, and then
// change what stands under the path. This computer has one account: the
// "other user's" folders are made by the test's own user, so what can be
// shown here is what fails whoever owns it (a junction, a folder above that
// lets others rename things out of it, a last folder that is open to
// others); another user's owner on a folder is covered by the unit tests
// with a stand-in SID (`voltget-core` `storage::tests`, `staging::tests`).

/// The staging key of a data folder, as `staging::owner_key` makes it.
#[cfg(windows)]
fn owner_key(state: &Path) -> String {
    let canonical = state.canonicalize().unwrap_or_else(|_| state.to_path_buf());
    hex::encode(&Sha256::digest(canonical.to_string_lossy().to_lowercase().as_bytes())[..8])
}

#[cfg(windows)]
fn icacls(p: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("icacls").arg(p).args(args).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "icacls {} {args:?}: {text}", p.display());
    text
}

/// A folder with the ACL of a data drive's root as Windows formats it.
#[cfg(windows)]
fn drive_root(d: &Path) -> PathBuf {
    std::fs::create_dir_all(d).unwrap();
    icacls(
        d,
        &[
            "/inheritance:r",
            "/grant",
            "*S-1-5-32-544:(F)",
            "*S-1-5-32-544:(OI)(CI)(IO)(F)",
            "*S-1-5-18:(F)",
            "*S-1-5-18:(OI)(CI)(IO)(F)",
            "*S-1-5-11:(M)",
            "*S-1-5-11:(OI)(CI)(IO)(M)",
            "*S-1-5-32-545:(RX)",
            "*S-1-5-32-545:(OI)(CI)(IO)(GR,GE)",
        ],
    );
    d.to_path_buf()
}

#[cfg(windows)]
fn junction(link: &Path, target: &Path) {
    // cmd reads a forward slash as a switch (`E:/qa` comes from the environment).
    let native = |p: &Path| p.to_string_lossy().replace('/', "\\");
    let out = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(native(link)).arg(native(target)).output().unwrap();
    assert!(out.status.success(), "mklink /J: {}", String::from_utf8_lossy(&out.stderr));
}

#[cfg(windows)]
fn is_junction(p: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_attributes() & 0x400 != 0)
}

/// This user's own and private (asking changes nothing).
#[cfg(windows)]
fn is_private(p: &Path) -> bool {
    p.is_dir() && voltget_core::storage::own_dir(p, true).is_ok()
}

/// Every file under a folder (links not followed) and its bytes' hash.
#[cfg(windows)]
fn tree(dir: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            let p = e.path();
            let t = std::fs::symlink_metadata(&p).unwrap().file_type();
            if t.is_dir() {
                stack.push(p);
            } else {
                let hash = if t.is_file() { hex::encode(Sha256::digest(std::fs::read(&p).unwrap())) } else { "link".into() };
                out.push((p.strip_prefix(dir).unwrap().to_string_lossy().into_owned(), hash));
            }
        }
    }
    out.sort();
    out
}

/// Where a paused download's payload is put: `<dir>\disk\.VoltGet\staging\<key>`,
/// the folder `disk` with a data drive's root ACL.
#[cfg(windows)]
struct Volume {
    base: PathBuf,
    key_dir: PathBuf,
}

#[cfg(windows)]
impl Volume {
    /// `open_parents`: `.VoltGet` and `staging` as every build before
    /// b5c3e438 left them (the root's ACL); else private as they are made
    /// now. The last folder is private either way, as every build made it.
    fn new(dir: &Path, open_parents: bool) -> Volume {
        let disk = drive_root(&dir.join("disk"));
        let base = disk.join(".VoltGet");
        let key_dir = base.join("staging").join(owner_key(&dir.join("state")));
        if open_parents {
            std::fs::create_dir_all(base.join("staging")).unwrap();
        } else {
            voltget_core::storage::own_dir(&base, false).unwrap();
            voltget_core::storage::own_dir(&base.join("staging"), false).unwrap();
        }
        voltget_core::storage::own_dir(&key_dir, true).unwrap();
        Volume { base, key_dir }
    }

    fn levels(&self) -> [PathBuf; 3] {
        [self.base.clone(), self.base.join("staging"), self.key_dir.clone()]
    }
}

/// With VoltGet stopped: move a download's staged payload into `folder` and
/// record it there, as the app records a payload staged at a volume root.
#[cfg(windows)]
fn record_staged_in(dir: &Path, id: DownloadId, folder: &Path) -> PathBuf {
    let from = dir.join("state").join("staging").join(format!("{}.part", id.0));
    let to = folder.join(format!("{}.part", id.0));
    std::fs::rename(&from, &to).unwrap();
    let store = dir.join("state").join("voltget-jobs.json");
    let mut json: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&store).unwrap()).unwrap();
    fn set(v: &mut serde_json::Value, to: &str, n: &mut u32) {
        match v {
            serde_json::Value::Object(m) => {
                if let Some(s) = m.get_mut("staging").filter(|s| s.is_string()) {
                    *s = serde_json::Value::String(to.to_string());
                    *n += 1;
                }
                m.values_mut().for_each(|x| set(x, to, n));
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(|x| set(x, to, n)),
            _ => {}
        }
    }
    let mut n = 0;
    set(&mut json, &to.to_string_lossy(), &mut n);
    assert_eq!(n, 1, "one staged record");
    std::fs::write(&store, serde_json::to_vec(&json).unwrap()).unwrap();
    to
}

/// Resume to the end when the recorded folder must not be used: the file is
/// the origin's, and not one byte of the earlier attempt was trusted.
#[cfg(any(windows, target_os = "linux"))]
async fn finish_from_nothing(core: &VoltGetCore, origin: &TestOrigin, id: DownloadId, body: &[u8], what: &str) {
    let before = sent(origin);
    origin.set(|b| b.throttle_bps = None);
    core.resume(id).await.unwrap();
    wait(core, id, Duration::from_secs(60), "finishing", |d| d.summary.state.is_terminal()).await;
    let d = core.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Completed, "{what}: {:?}", d.summary.error);
    let got = std::fs::read(&d.summary.destination).unwrap();
    assert_eq!(hex::encode(Sha256::digest(&got)), hex::encode(Sha256::digest(body)), "{what}: the finished file is not the origin's");
    assert_eq!(d.resumed_bytes, 0, "{what}: bytes of the refused folder were trusted");
    assert!(sent(origin) - before >= SIZE, "{what}: the whole file is fetched again ({} bytes)", sent(origin) - before);
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_honest_recorded_staging_folder_keeps_its_bytes_and_an_earlier_builds_open_folders_are_closed() {
    let dir = scratch("f15-honest");
    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(body.clone()).await;
    let c = core(&dir).await;
    let (id, kept) = start_and_pause(&c, &o).await;
    c.shutdown().await.unwrap();
    let v = Volume::new(&dir, true);
    let payload = record_staged_in(&dir, id, &v.key_dir);
    assert!(!is_private(&v.base) && !is_private(&v.base.join("staging")), "as an earlier build left them");

    let c = core(&dir).await;
    // At start the recorded folder is checked: this user's own, so the two
    // open folders above the last are closed, and it is kept.
    for p in v.levels() {
        assert!(is_private(&p), "{}: {}", p.display(), icacls(&p, &[]));
    }
    assert_eq!(c.partial_file(id).await, Some(payload.clone()), "the recorded payload is kept");
    let (extra, finished, restored) = resume_and_finish(&c, &o, id, &body).await;
    assert_eq!(restored, kept, "the recorded payload was not reused: restored {restored} of the {kept} kept");
    assert!(extra <= SIZE - kept + OVER_SEND, "resumed with {extra} bytes: far more than the {} missing", SIZE - kept);
    assert_eq!(finished, dir.join("downloads").join("setup.bin"));
    assert!(!payload.exists(), "the payload became the finished file");
    c.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The evidence test of the F2 Windows report (`f2_swap_while_paused.rs`),
/// on a folder shaped as at a volume root: the download is paused, its
/// `.VoltGet` is renamed aside and a junction to another tree, with a part
/// file of the same size holding only 'X', put under its name. The resume
/// used to run to the end inside that tree, into that file.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_staging_folder_swapped_while_the_download_is_paused_is_not_used_again() {
    let dir = scratch("f15-swap");
    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(body.clone()).await;
    let c = core(&dir).await;
    let (id, _) = start_and_pause(&c, &o).await;
    c.shutdown().await.unwrap();
    let v = Volume::new(&dir, false);
    let payload = record_staged_in(&dir, id, &v.key_dir);
    let c = core(&dir).await;
    assert_eq!(c.partial_file(id).await, Some(payload.clone()), "an honest folder is kept at start");
    let len = std::fs::metadata(&payload).unwrap().len();

    // The swap, while paused.
    let aside = v.base.with_extension("aside");
    std::fs::rename(&v.base, &aside).unwrap();
    let planted = dir.join("planted");
    let planted_part = planted.join("staging").join(v.key_dir.file_name().unwrap()).join(format!("{}.part", id.0));
    std::fs::create_dir_all(planted_part.parent().unwrap()).unwrap();
    std::fs::write(&planted_part, vec![b'X'; len as usize]).unwrap();
    junction(&v.base, &planted);
    let (planted_before, aside_before) = (tree(&planted), tree(&aside));
    assert_eq!(std::fs::read(&payload).unwrap(), vec![b'X'; len as usize], "the recorded path now leads to the planted file");

    finish_from_nothing(&c, &o, id, &body, "swapped").await;
    assert_eq!(tree(&planted), planted_before, "nothing was written, made or removed in the planted tree");
    assert_eq!(tree(&aside), aside_before, "nor in the folder renamed aside");
    assert!(is_junction(&v.base), "the junction is left as it is");
    assert_eq!(listing(&dir.join("downloads")), vec!["setup.bin".to_string()]);
    c.shutdown().await.unwrap();
    let _ = std::fs::remove_dir(&v.base);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_junction_at_any_level_of_a_recorded_staging_path_is_refused_at_start_and_never_followed() {
    for level in 0..3 {
        let what = format!("junction at level {level}");
        let dir = scratch(&format!("f15-junction{level}"));
        let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
        let o = origin(body.clone()).await;
        let c = core(&dir).await;
        let (id, _) = start_and_pause(&c, &o).await;
        c.shutdown().await.unwrap();
        let v = Volume::new(&dir, false);
        let payload = record_staged_in(&dir, id, &v.key_dir);
        let len = std::fs::metadata(&payload).unwrap().len();

        // While VoltGet is not running: the folder at `level` renamed aside,
        // and a junction to another tree, laid out as the path expects with
        // a part file in it, put under its name.
        let at = v.levels()[level].clone();
        let aside = at.with_extension("aside");
        std::fs::rename(&at, &aside).unwrap();
        let victim = dir.join("victim");
        let below: PathBuf = payload.strip_prefix(&at).unwrap().to_path_buf();
        std::fs::create_dir_all(victim.join(&below).parent().unwrap()).unwrap();
        std::fs::write(victim.join(&below), vec![b'X'; len as usize]).unwrap();
        junction(&at, &victim);
        let (victim_before, aside_before) = (tree(&victim), tree(&aside));

        // Checked at start: the record no longer names it.
        let c = core(&dir).await;
        let now = c.partial_file(id).await.unwrap();
        assert_ne!(now, payload, "{what}: the recorded path is still used after the start");
        assert!(!now.starts_with(&at), "{what}: {}", now.display());

        finish_from_nothing(&c, &o, id, &body, &what).await;
        assert_eq!(tree(&victim), victim_before, "{what}: nothing was written, made or removed behind the junction");
        assert_eq!(tree(&aside), aside_before, "{what}: nor in the folder renamed aside");
        assert!(is_junction(&at), "{what}: the junction is left as it is");
        c.shutdown().await.unwrap();
        let _ = std::fs::remove_dir(&at);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recorded_staging_folder_that_is_not_private_any_more_is_closed_or_left_alone() {
    // Its last folder, this user's own, opened to every signed-in user: it is
    // closed and used, but nothing it held is trusted.
    {
        let dir = scratch("f15-open-key");
        let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
        let o = origin(body.clone()).await;
        let c = core(&dir).await;
        let (id, _) = start_and_pause(&c, &o).await;
        c.shutdown().await.unwrap();
        let v = Volume::new(&dir, false);
        let payload = record_staged_in(&dir, id, &v.key_dir);
        icacls(&v.key_dir, &["/grant", "*S-1-5-11:(OI)(CI)(M)"]);
        assert!(!is_private(&v.key_dir));

        let c = core(&dir).await;
        assert!(is_private(&v.key_dir), "closed at start: {}", icacls(&v.key_dir, &[]));
        assert!(!payload.exists(), "what the open folder held for the download is not kept");
        finish_from_nothing(&c, &o, id, &body, "open last folder").await;
        assert!(is_private(&v.key_dir));
        c.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
    // The folder above `.VoltGet` now lets everyone rename what is in it:
    // refused, and Remove takes nothing out of it.
    {
        let dir = scratch("f15-open-above");
        let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
        let o = origin(body.clone()).await;
        let c = core(&dir).await;
        let (id, _) = start_and_pause(&c, &o).await;
        c.shutdown().await.unwrap();
        let v = Volume::new(&dir, false);
        let payload = record_staged_in(&dir, id, &v.key_dir);
        let disk = v.base.parent().unwrap().to_path_buf();
        icacls(&disk, &["/grant", "*S-1-1-0:(OI)(CI)(F)"]);
        let before = tree(&v.base);
        let acls: Vec<String> = v.levels().iter().map(|p| icacls(p, &[])).collect();

        let c = core(&dir).await;
        assert_ne!(c.partial_file(id).await, Some(payload.clone()), "refused at start");
        c.remove(id, false).await.unwrap();
        assert_eq!(tree(&v.base), before, "nothing in the refused folder was removed or changed");
        assert_eq!(v.levels().iter().map(|p| icacls(p, &[])).collect::<Vec<_>>(), acls, "nor its permissions");
        assert!(payload.is_file());
        c.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// F15 on a real second volume: the download stages at that volume's root,
/// is paused, and its last staging folder is renamed aside and replaced by a
/// junction to a folder holding a part file of 'X'. The resume must not
/// write there and must finish elsewhere from its first byte. Set
/// VOLTGET_TEST_SECOND_VOLUME as for the test above; the test makes and
/// removes only that folder, its own junction and folder renamed aside, and
/// the `.VoltGet` folder at the volume root if it made it. The volume root's
/// ACL is never changed.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs VOLTGET_TEST_SECOND_VOLUME on another volume"]
async fn on_another_volume_a_swapped_staging_folder_is_not_used_again() {
    let Ok(other) = std::env::var("VOLTGET_TEST_SECOND_VOLUME") else { return };
    let other = PathBuf::from(other).join("swap");
    let root = voltget_core::storage::volume_root(&other).expect("a volume");
    let voltget_dir = root.join(".VoltGet");
    let made_root = !voltget_dir.exists();
    let dir = scratch("f15-othervol");
    let downloads = other.join("downloads");
    // What a run of this test that failed half way left (this test's own).
    let _ = std::fs::remove_dir_all(&downloads);
    std::fs::create_dir_all(&downloads).unwrap();
    assert!(!voltget_core::storage::same_volume(&dir, &downloads), "the folder must be on another volume");

    let body: bytes::Bytes = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(body.clone()).await;
    let mut cfg = CoreConfig::new(dir.join("state"), downloads.clone());
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    let c = VoltGetCore::start(cfg).await.unwrap();
    let (id, _) = start_and_pause(&c, &o).await;
    let part = c.partial_file(id).await.unwrap();
    eprintln!("staged at {}", part.display());
    assert!(part.starts_with(&voltget_dir), "staged at the volume root: {}", part.display());
    let key_dir = part.parent().unwrap().to_path_buf();
    let len = std::fs::metadata(&part).unwrap().len();

    let aside = key_dir.with_extension("aside");
    // What a run of this test that failed half way left (this test's own).
    let _ = std::fs::remove_dir_all(&aside);
    std::fs::rename(&key_dir, &aside).unwrap();
    let planted = other.join("planted");
    let _ = std::fs::remove_dir_all(&planted);
    std::fs::create_dir_all(&planted).unwrap();
    std::fs::write(planted.join(part.file_name().unwrap()), vec![b'X'; len as usize]).unwrap();
    junction(&key_dir, &planted);
    let (planted_before, aside_before) = (tree(&planted), tree(&aside));

    finish_from_nothing(&c, &o, id, &body, "second volume").await;
    let d = c.get_download(id).await.unwrap();
    eprintln!("finished at {}", d.summary.destination);
    assert_eq!(PathBuf::from(&d.summary.destination), downloads.join("setup.bin"));
    assert_eq!(tree(&planted), planted_before, "nothing was written, made or removed behind the junction");
    assert_eq!(tree(&aside), aside_before, "nor in the folder renamed aside");
    assert!(is_junction(&key_dir));
    c.shutdown().await.unwrap();

    std::fs::remove_dir(&key_dir).unwrap();
    std::fs::remove_dir_all(&aside).unwrap();
    let _ = std::fs::remove_dir_all(&other);
    // The folder the variable names, once it is empty.
    let _ = std::fs::remove_dir(other.parent().unwrap());
    if made_root {
        std::fs::remove_dir_all(&voltget_dir).unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}
