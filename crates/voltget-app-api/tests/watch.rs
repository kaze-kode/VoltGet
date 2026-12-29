// SPDX-License-Identifier: AGPL-3.0-only
//! Watched downloads through the public Core API: a first version, nothing
//! fetched while the file is unchanged, a new version when it changes, each
//! version policy, weak evidence reported rather than guessed, a restart in
//! between, and nothing the watch has replaced or deleted before the new
//! version's scan has found it clean (MED-D7).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, OpenGate, RetryTiming, ScanState,
    VersionPolicy, VoltGetCore, Watch, WatchInput, WatchResult,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_scan::testing::{FakeScanner, Step};
use voltget_scan::{Fault, Verdict};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(991),
        ipv6_if_index: 991,
        name: "Ethernet".into(),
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

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("voltget-watch-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.retry_timing = RetryTiming { base: Duration::from_millis(100), cap: Duration::from_millis(400), tick: Duration::from_millis(50) };
    let online = Arc::new(AtomicBool::new(true));
    cfg.network_probe = Some(Arc::new(move || online.load(Ordering::Relaxed)));
    VoltGetCore::start(cfg).await.unwrap()
}

fn body(tag: u8, len: usize) -> Vec<u8> {
    let mut b = Behaviour::pseudo_random(len).to_vec();
    b[0] = tag;
    b
}

fn serving(bytes: Vec<u8>, etag: Option<&str>, last_modified: Option<&str>) -> Behaviour {
    let mut b = Behaviour::serving(bytes);
    b.etag = etag.map(str::to_string);
    b.last_modified = last_modified.map(str::to_string);
    b
}

fn input(url: String, folder: &Path, policy: VersionPolicy) -> WatchInput {
    WatchInput {
        url,
        folder: Some(folder.to_string_lossy().into_owned()),
        file_name: Some("feed.bin".into()),
        every_minutes: 60,
        policy,
        queue: None,
        enabled: true,
    }
}

async fn watch(core: &VoltGetCore, id: u32) -> Watch {
    core.watches().await.into_iter().find(|w| w.id == id).expect("the watch")
}

/// Until the watch has looked `checks` times in all and has nothing in flight.
async fn settled(core: &VoltGetCore, id: u32, what: &str, pred: impl Fn(&Watch) -> bool) -> Watch {
    // Beyond the minute a replace may wait for a scan to let a file go.
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let w = watch(core, id).await;
        if w.pending.is_none() && pred(&w) {
            return w;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} pending {:?} versions {}", w.last_result, w.pending, w.versions.len());
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn read(p: &str) -> Vec<u8> {
    std::fs::read(p).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watched_file_is_fetched_first_and_again_only_when_it_changes() {
    let dir = scratch("keepboth");
    let folder = dir.0.join("downloads");
    let v1 = body(1, 256 * 1024);
    let origin = TestOrigin::start(serving(v1.clone(), Some("\"v1\""), None)).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::KeepBoth)).await.unwrap();
    let w = settled(&core, id, "fetch the first version", |w| w.versions.len() == 1).await;
    assert_eq!(read(&w.versions[0].path), v1);
    assert!(w.versions[0].path.ends_with("feed.bin"));

    // Unchanged: looked at, nothing fetched.
    let gets = origin.stats().total_requests.load(Ordering::Relaxed);
    core.check_watch_now(id).await.unwrap();
    let w = settled(&core, id, "look again", |w| w.last_check_unix.is_some() && w.last_result == Some(WatchResult::Unchanged)).await;
    assert_eq!(w.versions.len(), 1);
    assert!(origin.stats().total_requests.load(Ordering::Relaxed) - gets <= 2, "only a probe went to the origin");

    // Changed: a second version beside the first, both kept.
    let v2 = body(2, 300 * 1024);
    origin.set(|b| {
        b.body = v2.clone().into();
        b.etag = Some("\"v2\"".into());
    });
    core.check_watch_now(id).await.unwrap();
    let w = settled(&core, id, "fetch the second version", |w| w.versions.len() == 2).await;
    assert_eq!(read(&w.versions[0].path), v1, "the first version is kept");
    assert_eq!(read(&w.versions[1].path), v2);
    assert_ne!(w.versions[0].path, w.versions[1].path);
    core.shutdown().await.unwrap();
}

/// The version being replaced may be held open for a moment: a virus scan
/// does that, VoltGet's own of that very version included, and Windows
/// will not replace an open file. The replace waits for it to be let go
/// instead of giving up and keeping both (seen once under a loaded suite).
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replace_waits_for_the_old_version_to_be_let_go() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = scratch("replace-held");
    let folder = dir.0.join("downloads");
    let v1 = body(1, 128 * 1024);
    let origin = TestOrigin::start(serving(v1, Some("\"v1\""), None)).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::Replace)).await.unwrap();
    let w = settled(&core, id, "fetch the first version", |w| w.versions.len() == 1).await;
    let path = w.versions[0].path.clone();

    // Held as a scan holds it: others may read, nobody may replace it.
    const FILE_SHARE_READ: u32 = 1;
    let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&path).unwrap();
    let v2 = body(2, 200 * 1024);
    origin.set(|b| {
        b.body = v2.clone().into();
        b.etag = Some("\"v2\"".into());
    });
    core.check_watch_now(id).await.unwrap();
    // The new version is fetched in full while the old one is held, so its
    // replace is refused at least once before the file is let go.
    let deadline = Instant::now() + Duration::from_secs(40);
    let job = loop {
        if let Some((job, _)) = watch(&core, id).await.pending {
            break job;
        }
        assert!(Instant::now() < deadline, "the new version was never fetched");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    loop {
        let s = core.get_download(job).await.unwrap().summary;
        if s.state == voltget_app_api::DownloadState::Completed {
            break;
        }
        assert!(Instant::now() < deadline, "the new version never finished: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(held);

    let w = settled(&core, id, "replace it", |w| w.current.as_ref().and_then(|c| c.etag.as_deref()) == Some("\"v2\"")).await;
    assert_eq!(w.versions.len(), 1, "replaced once let go, not kept beside it");
    assert_eq!(w.versions[0].path, path, "in the same place");
    assert_eq!(read(&path), v2);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replace_puts_the_new_version_in_the_files_place_and_the_old_record_cannot_delete_it() {
    let dir = scratch("replace");
    let folder = dir.0.join("downloads");
    let v1 = body(1, 128 * 1024);
    let origin = TestOrigin::start(serving(v1, Some("\"v1\""), None)).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::Replace)).await.unwrap();
    let w = settled(&core, id, "fetch the first version", |w| w.versions.len() == 1).await;
    let path = w.versions[0].path.clone();
    let first_job = core.list_downloads().await.into_iter().next().expect("the first fetch").id;

    let v2 = body(2, 200 * 1024);
    origin.set(|b| {
        b.body = v2.clone().into();
        b.etag = Some("\"v2\"".into());
    });
    core.check_watch_now(id).await.unwrap();
    let w = settled(&core, id, "replace it", |w| w.current.as_ref().and_then(|c| c.etag.as_deref()) == Some("\"v2\"")).await;
    assert_eq!(w.versions.len(), 1, "one file, replaced");
    assert_eq!(w.versions[0].path, path, "in the same place");
    assert_eq!(read(&path), v2);
    let leftovers: Vec<_> = std::fs::read_dir(&folder).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(leftovers, ["feed.bin"], "no working copy left behind");

    // The first fetch's record names the same path, which now holds the new
    // version: removing it with its file must not delete that.
    core.remove(first_job, true).await.unwrap();
    assert_eq!(read(&path), v2, "the current version survived the old record's removal");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keep_last_deletes_only_its_own_oldest_versions() {
    let dir = scratch("keeplast");
    let folder = dir.0.join("downloads");
    let origin = TestOrigin::start(serving(body(1, 64 * 1024), Some("\"v1\""), None)).await.unwrap();
    let core = start(&dir.0).await;
    std::fs::write(folder.join("mine.txt"), b"not the watch's").unwrap();
    let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::KeepLast(2))).await.unwrap();
    let w = settled(&core, id, "fetch v1", |w| w.versions.len() == 1).await;
    let first = w.versions[0].path.clone();
    for n in 2..=3u8 {
        origin.set(|b| {
            b.body = body(n, 64 * 1024).into();
            b.etag = Some(format!("\"v{n}\""));
        });
        core.check_watch_now(id).await.unwrap();
        settled(&core, id, "fetch the next version", |w| w.current.as_ref().and_then(|c| c.etag.clone()) == Some(format!("\"v{n}\""))).await;
    }
    let w = watch(&core, id).await;
    assert_eq!(w.versions.len(), 2);
    assert!(!Path::new(&first).exists(), "the oldest version went");
    for v in &w.versions {
        assert!(Path::new(&v.path).exists());
    }
    assert_eq!(std::fs::read(folder.join("mine.txt")).unwrap(), b"not the watch's", "nothing else is touched");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn last_modified_decides_without_an_etag_and_a_size_alone_is_reported_not_trusted() {
    let dir = scratch("evidence");
    let folder = dir.0.join("downloads");
    let origin = TestOrigin::start(serving(body(1, 64 * 1024), None, Some("Mon, 01 Jun 2026 00:00:00 GMT"))).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::KeepBoth)).await.unwrap();
    settled(&core, id, "fetch v1", |w| w.versions.len() == 1).await;
    origin.set(|b| {
        b.body = body(2, 64 * 1024).into();
        b.last_modified = Some("Tue, 02 Jun 2026 00:00:00 GMT".into());
    });
    core.check_watch_now(id).await.unwrap();
    settled(&core, id, "see the new date", |w| w.versions.len() == 2).await;

    // No date and no ETag: the same size proves nothing, and nothing is
    // fetched on a guess.
    origin.set(|b| {
        b.body = body(3, 64 * 1024).into();
        b.last_modified = None;
    });
    core.check_watch_now(id).await.unwrap();
    // The first look without a date compares a dated version with an
    // undated answer: only sizes, equal.
    let w = settled(&core, id, "report it cannot be sure", |w| matches!(w.last_result, Some(WatchResult::Unreliable))).await;
    assert_eq!(w.versions.len(), 2, "nothing fetched on a guess");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watch_and_its_versions_survive_a_restart() {
    let dir = scratch("restart");
    let folder = dir.0.join("downloads");
    let origin = TestOrigin::start(serving(body(1, 64 * 1024), Some("\"v1\""), None)).await.unwrap();
    let id = {
        let core = start(&dir.0).await;
        let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::KeepBoth)).await.unwrap();
        settled(&core, id, "fetch v1", |w| w.versions.len() == 1).await;
        core.shutdown().await.unwrap();
        id
    };
    let core = start(&dir.0).await;
    let w = watch(&core, id).await;
    assert_eq!(w.versions.len(), 1);
    assert_eq!(w.current.as_ref().and_then(|c| c.etag.as_deref()), Some("\"v1\""));
    // Still knows what it has: unchanged is unchanged after the restart.
    core.check_watch_now(id).await.unwrap();
    let w = settled(&core, id, "look after the restart", |w| w.last_result == Some(WatchResult::Unchanged)).await;
    assert_eq!(w.versions.len(), 1);
    // Removing the watch keeps its files.
    core.remove_watch(id).await.unwrap();
    assert!(Path::new(&w.versions[0].path).exists());
    assert!(core.watches().await.is_empty());
    let _ = CreateDownloadRequest::new("http://unused.invalid/", "");
    core.shutdown().await.unwrap();
}

// ── a version VoltGet was ended before taking in ──────────────────────────

/// Put a stopped Core's store in the state VoltGet leaves when it is ended
/// after a watch's new version has downloaded and before it was taken in:
/// the download recorded as completed, still naming its working copy, and
/// the watch still waiting for it — the newest version on record the old
/// one. Which files are where is up to the test; both records say which file
/// theirs is, as they do when the files are written.
fn as_if_ended_before_taking_in(dir: &Path, wid: u32, current: &str, working: &Path, old_len: usize) -> u64 {
    use voltget_core::resume::PublishedFile;
    // The old version's, when that is what is in the file's place.
    let fetched = PublishedFile::of(Path::new(current)).filter(|f| f.len == old_len as u64);
    let store = dir.join("state").join("voltget-jobs.json");
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    let job = v["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|j| j["watch"] == wid)
        .filter_map(|j| j["id"].as_u64())
        .max()
        .expect("the watch's latest download");
    for j in v["jobs"].as_array_mut().unwrap() {
        if j["id"] == job {
            assert_eq!(j["state"], "completed", "the download itself had finished");
            j["destination"] = working.to_string_lossy().into_owned().into();
            if let Some(file) = PublishedFile::of(working) {
                j["owned"] = serde_json::json!([{ "file": file }]);
            }
        } else if let Some(o) = j.as_object_mut() {
            o.remove("superseded");
        }
    }
    let w = v["watches"]["watches"].as_array_mut().unwrap().iter_mut().find(|w| w["id"] == wid).unwrap();
    w["pending"] = serde_json::json!([job, { "etag": "\"v2\"" }]);
    w["current"] = serde_json::json!({ "etag": "\"v1\"" });
    w["versions"] = serde_json::json!([{ "path": current, "fetched_at_unix": 1, "size": old_len, "file": fetched }]);
    std::fs::write(&store, serde_json::to_vec(&v).unwrap()).unwrap();
    job
}

/// Fetch v1 and then v2 under Replace, and stop. Returns the watch, the
/// current version's path, and both bodies.
async fn replaced_once(dir: &Path, origin: &TestOrigin) -> (u32, String, Vec<u8>, Vec<u8>) {
    let folder = dir.join("downloads");
    let core = start(dir).await;
    let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::Replace)).await.unwrap();
    let w = settled(&core, id, "fetch the first version", |w| w.versions.len() == 1).await;
    let path = w.versions[0].path.clone();
    let v1 = read(&path);
    let v2 = body(2, 200 * 1024);
    origin.set(|b| {
        b.body = v2.clone().into();
        b.etag = Some("\"v2\"".into());
    });
    core.check_watch_now(id).await.unwrap();
    settled(&core, id, "replace it", |w| w.current.as_ref().and_then(|c| c.etag.as_deref()) == Some("\"v2\"")).await;
    core.shutdown().await.unwrap();
    (id, path, v1, v2)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_downloaded_just_before_voltget_was_ended_is_taken_in_at_the_next_start() {
    let dir = scratch("ended-before-rename");
    let folder = dir.0.join("downloads");
    let origin = TestOrigin::start(serving(body(1, 128 * 1024), Some("\"v1\""), None)).await.unwrap();
    let (id, path, v1, v2) = replaced_once(&dir.0, &origin).await;

    // Ended before the rename: the old version in place, the new one
    // beside it under its working name.
    let working = folder.join("feed (new version).bin");
    std::fs::write(&path, &v1).unwrap();
    std::fs::write(&working, &v2).unwrap();
    let job = as_if_ended_before_taking_in(&dir.0, id, &path, &working, v1.len());

    // Before, nothing ever finished it: the watch waited for that download
    // for good, and was never looked at again.
    let core = start(&dir.0).await;
    let w = settled(&core, id, "take the version in", |w| w.current.as_ref().and_then(|c| c.etag.as_deref()) == Some("\"v2\"")).await;
    assert_eq!(w.last_result, Some(WatchResult::Changed));
    assert_eq!(w.versions.len(), 1, "one file, replaced");
    assert_eq!(w.versions[0].path, path);
    assert_eq!(w.versions[0].size, v2.len() as u64);
    assert_eq!(read(&path), v2, "the new version is in the file's place");
    assert!(!working.exists(), "and no working copy is left");
    let summary = core.get_download(voltget_app_api::DownloadId(job)).await.unwrap().summary;
    assert_eq!(Path::new(&summary.destination), Path::new(&path), "the download names where its file is now");
    // And the watch looks again as usual.
    core.check_watch_now(id).await.unwrap();
    let w = settled(&core, id, "look again", |w| w.last_result == Some(WatchResult::Unchanged)).await;
    assert_eq!(w.versions.len(), 1);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_that_happened_before_voltget_was_ended_is_recognised_not_redone() {
    let dir = scratch("ended-after-rename");
    let folder = dir.0.join("downloads");
    let origin = TestOrigin::start(serving(body(1, 128 * 1024), Some("\"v1\""), None)).await.unwrap();
    let (id, path, v1, v2) = replaced_once(&dir.0, &origin).await;

    // Ended after the rename and before it was written down: the new version
    // is already in place and the working copy is gone.
    assert_eq!(read(&path), v2);
    let working = folder.join("feed (new version).bin");
    assert!(!working.exists());
    as_if_ended_before_taking_in(&dir.0, id, &path, &working, v1.len());

    let core = start(&dir.0).await;
    let w = settled(&core, id, "recognise it", |w| w.current.as_ref().and_then(|c| c.etag.as_deref()) == Some("\"v2\"")).await;
    assert_eq!(w.last_result, Some(WatchResult::Changed), "not a failure: the version is there");
    assert_eq!(w.versions.len(), 1);
    assert_eq!(w.versions[0].path, path);
    assert_eq!(w.versions[0].size, v2.len() as u64);
    assert_eq!(read(&path), v2);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_whose_file_is_gone_is_reported_and_the_old_one_is_kept() {
    let dir = scratch("ended-file-gone");
    let folder = dir.0.join("downloads");
    let origin = TestOrigin::start(serving(body(1, 128 * 1024), Some("\"v1\""), None)).await.unwrap();
    let (id, path, v1, _v2) = replaced_once(&dir.0, &origin).await;

    // The working copy is gone and the file in place is the *old* version:
    // nothing replaced it, so nothing may be recorded as if it had.
    std::fs::write(&path, &v1).unwrap();
    let working = folder.join("feed (new version).bin");
    as_if_ended_before_taking_in(&dir.0, id, &path, &working, v1.len());

    let core = start(&dir.0).await;
    let w = settled(&core, id, "give up on it", |w| matches!(w.last_result, Some(WatchResult::Failed(_)))).await;
    assert_eq!(w.current.as_ref().and_then(|c| c.etag.as_deref()), Some("\"v1\""), "still what the file is");
    assert_eq!(w.versions.len(), 1);
    assert_eq!(w.versions[0].size, v1.len() as u64);
    assert_eq!(read(&path), v1, "the old version is untouched");
    core.shutdown().await.unwrap();
}

// ── a new version and its scan (MED-D7) ───────────────────────────────────

/// As [`start`], with a scripted scanner in place of Microsoft Defender, so
/// a threat and a scan without a verdict are reached on demand.
async fn start_scanned(dir: &Path, scanner: Arc<FakeScanner>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.retry_timing = RetryTiming { base: Duration::from_millis(100), cap: Duration::from_millis(400), tick: Duration::from_millis(50) };
    let online = Arc::new(AtomicBool::new(true));
    cfg.network_probe = Some(Arc::new(move || online.load(Ordering::Relaxed)));
    cfg.scanner = Some(voltget_scan::testing::shared(scanner));
    let fresh = !dir.join("state").join("voltget-jobs.json").exists();
    let core = VoltGetCore::start(cfg).await.unwrap();
    // Scanning is opt-in; these tests are about what it does when on.
    if fresh {
        core.set_scan_settings(voltget_app_api::ScanSettings { enabled: true, ..Default::default() }).await.unwrap();
    }
    core
}

fn threat() -> Verdict {
    Verdict::Threat { name: Some("Trojan:Win32/Test".into()), removed: false }
}

/// The origin now serves version `n`.
fn serve_version(origin: &TestOrigin, n: u8, len: usize) -> Vec<u8> {
    let v = body(n, len);
    origin.set(|b| {
        b.body = v.clone().into();
        b.etag = Some(format!("\"v{n}\""));
    });
    v
}

/// Until the watch's newest fetch has finished downloading and its scan is
/// in `state`. Returns that download.
async fn fetch_scanning(core: &VoltGetCore, id: u32, state: ScanState) -> DownloadId {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        if let Some((job, _)) = watch(core, id).await.pending {
            let s = core.get_download(job).await.unwrap().summary;
            if s.state == DownloadState::Completed && s.scan.as_ref().map(|s| s.state) == Some(state) {
                return job;
            }
        }
        assert!(Instant::now() < deadline, "the new version never reached a {state:?} scan");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn failed(w: &Watch) -> bool {
    matches!(&w.last_result, Some(WatchResult::Failed(why)) if why.contains("scan"))
}

/// Replace: a new version found to be a threat, or whose scan gave no
/// verdict, never takes the old one's place. Before, the old version was
/// replaced before the scan had even started, so a threat a real-time
/// scanner then quarantines left the user with no version at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replace_keeps_the_old_version_when_the_new_one_does_not_pass_its_scan() {
    let dir = scratch("replace-threat");
    let folder = dir.0.join("downloads");
    let scanner = Arc::new(FakeScanner::default());
    scanner.then(Step::now(Verdict::Clean)).then(Step::now(threat())).then(Step::now(Verdict::Failed(Fault::Timeout)));
    let v1 = body(1, 128 * 1024);
    let origin = TestOrigin::start(serving(v1.clone(), Some("\"v1\""), None)).await.unwrap();
    let core = start_scanned(&dir.0, scanner.clone()).await;
    let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::Replace)).await.unwrap();
    let w = settled(&core, id, "fetch the first version", |w| w.versions.len() == 1).await;
    let path = w.versions[0].path.clone();

    for (n, what) in [(2u8, "a threat"), (3, "a scan that failed")] {
        serve_version(&origin, n, 200 * 1024);
        let fetches = core.list_downloads().await.len();
        core.check_watch_now(id).await.unwrap();
        // The previous refusal reads the same: wait for this fetch first.
        let deadline = Instant::now() + Duration::from_secs(40);
        while core.list_downloads().await.len() == fetches {
            assert!(Instant::now() < deadline, "{what} was never fetched");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let w = settled(&core, id, &format!("refuse {what}"), failed).await;
        assert_eq!(read(&path), v1, "after {what}, the old version is still there, unchanged");
        assert_eq!(w.versions.len(), 1, "after {what}");
        assert_eq!(w.versions[0].path, path);
        assert_eq!(w.current.as_ref().and_then(|c| c.etag.as_deref()), Some("\"v1\""), "still what the file is");
    }

    // A clean one replaces it as before, and its clean verdict follows it to
    // its final name: Open does not call it changed.
    let v4 = serve_version(&origin, 4, 200 * 1024);
    core.check_watch_now(id).await.unwrap();
    let w = settled(&core, id, "replace it", |w| w.current.as_ref().and_then(|c| c.etag.as_deref()) == Some("\"v4\"")).await;
    assert_eq!(w.last_result, Some(WatchResult::Changed));
    assert_eq!(w.versions.len(), 1);
    assert_eq!(w.versions[0].path, path);
    assert_eq!(read(&path), v4);
    let job = core.list_downloads().await.into_iter().map(|d| d.id).max().unwrap();
    assert_eq!(Path::new(&core.get_download(job).await.unwrap().summary.destination), Path::new(&path));
    assert_eq!(core.scan_gate(job).await.unwrap(), OpenGate::Allowed);
    core.shutdown().await.unwrap();
}

/// Keep the last N: nothing is pruned for a new version that did not pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keep_last_prunes_nothing_for_a_new_version_that_is_a_threat() {
    let dir = scratch("keeplast-threat");
    let folder = dir.0.join("downloads");
    let scanner = Arc::new(FakeScanner::default());
    scanner.then(Step::now(Verdict::Clean)).then(Step::now(Verdict::Clean)).then(Step::now(threat()));
    let origin = TestOrigin::start(serving(body(1, 64 * 1024), Some("\"v1\""), None)).await.unwrap();
    let core = start_scanned(&dir.0, scanner.clone()).await;
    let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::KeepLast(2))).await.unwrap();
    let w = settled(&core, id, "fetch v1", |w| w.versions.len() == 1).await;
    let first = w.versions[0].path.clone();
    serve_version(&origin, 2, 64 * 1024);
    core.check_watch_now(id).await.unwrap();
    let w = settled(&core, id, "fetch v2", |w| w.versions.len() == 2).await;
    let kept: Vec<String> = w.versions.iter().map(|v| v.path.clone()).collect();

    serve_version(&origin, 3, 64 * 1024);
    core.check_watch_now(id).await.unwrap();
    let w = settled(&core, id, "refuse the threat", failed).await;
    assert_eq!(w.versions.iter().map(|v| v.path.clone()).collect::<Vec<_>>(), kept, "no version recorded or dropped");
    for p in &kept {
        assert!(Path::new(p).exists(), "{p} was pruned for a version that did not pass");
    }
    assert!(Path::new(&first).exists());

    // A clean one prunes as before.
    serve_version(&origin, 4, 64 * 1024);
    core.check_watch_now(id).await.unwrap();
    let w = settled(&core, id, "fetch v4", |w| w.current.as_ref().and_then(|c| c.etag.as_deref()) == Some("\"v4\"")).await;
    assert_eq!(w.versions.len(), 2);
    assert!(!Path::new(&first).exists(), "the oldest went once a clean version came");
    core.shutdown().await.unwrap();
}

/// While the new version is being scanned, the old one is still what the
/// user has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replace_waits_for_the_scan_before_the_old_version_goes() {
    let dir = scratch("replace-scanning");
    let folder = dir.0.join("downloads");
    let scanner = Arc::new(FakeScanner::default());
    scanner.then(Step::now(Verdict::Clean)).then(Step::after(Verdict::Clean, Duration::from_secs(2)));
    let v1 = body(1, 128 * 1024);
    let origin = TestOrigin::start(serving(v1.clone(), Some("\"v1\""), None)).await.unwrap();
    let core = start_scanned(&dir.0, scanner.clone()).await;
    let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::Replace)).await.unwrap();
    let path = settled(&core, id, "fetch the first version", |w| w.versions.len() == 1).await.versions[0].path.clone();
    let v2 = serve_version(&origin, 2, 200 * 1024);
    core.check_watch_now(id).await.unwrap();
    fetch_scanning(&core, id, ScanState::Scanning).await;
    assert_eq!(read(&path), v1, "the old version is untouched while the new one is scanned");
    assert_eq!(watch(&core, id).await.versions.len(), 1);

    let w = settled(&core, id, "replace it", |w| w.current.as_ref().and_then(|c| c.etag.as_deref()) == Some("\"v2\"")).await;
    assert_eq!(read(&path), v2);
    assert_eq!(w.versions.len(), 1);
    let leftovers: Vec<_> = std::fs::read_dir(&folder).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(leftovers, ["feed.bin"], "no working copy left behind");
    // The scanner was asked about the new version under its working name,
    // before it took the old one's place.
    assert!(scanner.calls().iter().any(|c| c.to_string_lossy().ends_with("feed (new version).bin")), "{:?}", scanner.calls());
    core.shutdown().await.unwrap();
}

/// VoltGet ended while the new version was being scanned: on the next start
/// the scan runs again, and the version is taken in once, when it is clean.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_whose_scan_voltget_was_ended_in_is_taken_in_once_it_is_clean() {
    let dir = scratch("replace-scan-restart");
    let folder = dir.0.join("downloads");
    let origin = TestOrigin::start(serving(body(1, 128 * 1024), Some("\"v1\""), None)).await.unwrap();
    let (id, path, v1) = {
        let scanner = Arc::new(FakeScanner::default());
        scanner.then(Step::now(Verdict::Clean)).then(Step::after(Verdict::Clean, Duration::from_secs(60)));
        let core = start_scanned(&dir.0, scanner).await;
        let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::Replace)).await.unwrap();
        let path = settled(&core, id, "fetch the first version", |w| w.versions.len() == 1).await.versions[0].path.clone();
        let v1 = read(&path);
        serve_version(&origin, 2, 200 * 1024);
        core.check_watch_now(id).await.unwrap();
        fetch_scanning(&core, id, ScanState::Scanning).await;
        core.shutdown().await.unwrap();
        (id, path, v1)
    };
    assert_eq!(read(&path), v1, "ended mid-scan: the old version is still in place");
    let v2 = body(2, 200 * 1024);
    let scanner = Arc::new(FakeScanner::always(Verdict::Clean));
    let core = start_scanned(&dir.0, scanner.clone()).await;
    let w = settled(&core, id, "take it in after the restart", |w| w.current.as_ref().and_then(|c| c.etag.as_deref()) == Some("\"v2\"")).await;
    assert_eq!(w.versions.len(), 1, "taken in once");
    assert_eq!(read(&path), v2);
    assert!(!folder.join("feed (new version).bin").exists());
    assert_eq!(scanner.calls().len(), 1, "scanned again once: {:?}", scanner.calls());
    core.shutdown().await.unwrap();
}

/// Scanning off: a new version is taken in at once, as it always was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_scanning_off_a_new_version_replaces_the_old_one_at_once() {
    let dir = scratch("replace-unscanned");
    let folder = dir.0.join("downloads");
    let scanner = Arc::new(FakeScanner::always(threat()));
    let origin = TestOrigin::start(serving(body(1, 128 * 1024), Some("\"v1\""), None)).await.unwrap();
    let core = start_scanned(&dir.0, scanner.clone()).await;
    let mut off = core.scan_settings().await;
    off.enabled = false;
    core.set_scan_settings(off).await.unwrap();
    let id = core.add_watch(input(origin.file_url(), &folder, VersionPolicy::Replace)).await.unwrap();
    let path = settled(&core, id, "fetch the first version", |w| w.versions.len() == 1).await.versions[0].path.clone();
    let v2 = serve_version(&origin, 2, 200 * 1024);
    core.check_watch_now(id).await.unwrap();
    let w = settled(&core, id, "replace it", |w| w.current.as_ref().and_then(|c| c.etag.as_deref()) == Some("\"v2\"")).await;
    assert_eq!((w.versions.len(), read(&path)), (1, v2));
    assert!(scanner.calls().is_empty(), "nothing was scanned");
    core.shutdown().await.unwrap();
}
