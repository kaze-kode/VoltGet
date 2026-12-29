// SPDX-License-Identifier: AGPL-3.0-only
//! Malware scanning as a Core job: queued on completion, one at a time, a
//! normalized result, the Open gate, restart, archives.
//!
//! A scripted scanner stands in for Microsoft Defender, so every state —
//! including the ones a real scanner will not produce on demand — is
//! reached deterministically. That the Defender adapter reads Defender
//! correctly is `voltget-scan`'s own suite, against the real thing.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{
    ArchivePolicy, ArchiveSettings, ArchiveState, CoreConfig, DownloadId, InterfaceSource, OpenGate, ScanFaultCode,
    ScanSettings, ScanState, VoltGetCore,
};
use voltget_archive::testing::{FakeEngine, Item, Script};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_scan::testing::{FakeScanner, Step};
use voltget_scan::{Fault, Verdict};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(933),
        ipv6_if_index: 933,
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
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "voltget-scan-core-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

/// A Core on `dir`, with scanning turned on the first time (scanning is
/// opt-in; these tests are about what it does when on). A restart reads the
/// stored choice back, as the app does.
async fn start(dir: &Path, scanner: Arc<FakeScanner>, engine: Arc<FakeEngine>) -> VoltGetCore {
    let fresh = !dir.join("state").join("voltget-jobs.json").exists();
    let core = start_raw(dir, scanner, engine).await;
    if fresh {
        core.set_scan_settings(ScanSettings { enabled: true, ..ScanSettings::default() }).await.unwrap();
    }
    core
}

/// A Core on `dir` with the settings as stored (none: the defaults).
async fn start_raw(dir: &Path, scanner: Arc<FakeScanner>, engine: Arc<FakeEngine>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(30);
    cfg.schedule_ticks = false;
    cfg.archive_engine = Some(engine);
    cfg.scanner = Some(scanner);
    VoltGetCore::start(cfg).await.unwrap()
}

struct Harness {
    core: VoltGetCore,
    scanner: Arc<FakeScanner>,
    engine: Arc<FakeEngine>,
    dir: PathBuf,
}

impl Harness {
    async fn new(tag: &str, scanner: FakeScanner) -> (Harness, Scratch) {
        let dir = scratch(tag);
        let scanner = Arc::new(scanner);
        let engine = Arc::new(FakeEngine::new(Script::ok()));
        let core = start(&dir.0, scanner.clone(), engine.clone()).await;
        (Harness { core, scanner, engine, dir: dir.0.clone() }, dir)
    }

    /// A finished download of one file.
    async fn finished(&self, name: &str, body: &[u8]) -> (DownloadId, PathBuf) {
        let path = self.dir.join("downloads").join(name);
        std::fs::write(&path, body).unwrap();
        (self.core.complete_for_test(&path).await, path)
    }

    async fn scan(&self, id: DownloadId) -> Option<voltget_app_api::ScanSummary> {
        self.core.get_download(id).await?.summary.scan
    }

    async fn until(&self, id: DownloadId, want: ScanState) -> voltget_app_api::ScanSummary {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let now = self.scan(id).await;
            if now.as_ref().map(|s| s.state) == Some(want) {
                return now.unwrap();
            }
            if Instant::now() >= deadline {
                panic!("never reached {want:?}: {now:?}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[tokio::test]
async fn a_finished_download_is_scanned_once_as_a_local_path_and_found_clean() {
    let (h, _d) = Harness::new("clean", FakeScanner::always(Verdict::Clean)).await;
    let (id, path) = h.finished("setup (1) & 'x'.exe", b"MZ harmless").await;
    let s = h.until(id, ScanState::Clean).await;
    assert_eq!(s.scanner.as_deref(), Some("Test scanner"));
    assert!(s.scanned_at_unix.is_some());
    assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Allowed);
    // Exactly one scan, of the file on disk: never the URL.
    assert_eq!(h.scanner.calls(), vec![path]);
    for call in h.scanner.calls() {
        assert!(!call.to_string_lossy().contains("http"));
    }
    // The download's own numbers were never touched.
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!((d.summary.downloaded_bytes, d.summary.state), (1, voltget_app_api::DownloadState::Completed));
    h.core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_threat_is_recorded_and_blocks_open() {
    let (h, _d) = Harness::new("threat", FakeScanner::always(Verdict::Threat { name: Some("Virus:DOS/EICAR_Test_File".into()), removed: true })).await;
    let (id, _) = h.finished("eicar.com", b"not really").await;
    let s = h.until(id, ScanState::Threat).await;
    assert_eq!(s.threat.as_deref(), Some("Virus:DOS/EICAR_Test_File"));
    assert!(s.removed);
    assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Threat);
    h.core.shutdown().await.unwrap();
}

#[tokio::test]
async fn failures_are_never_clean_and_leave_the_decision_to_the_user() {
    for (fault, code) in [
        (Fault::AccessDenied, ScanFaultCode::AccessDenied),
        (Fault::Missing, ScanFaultCode::Missing),
        (Fault::ProcessFailed, ScanFaultCode::ProcessFailed),
        (Fault::Timeout, ScanFaultCode::Timeout),
        (Fault::Unknown, ScanFaultCode::Unknown),
    ] {
        let (h, _d) = Harness::new("failed", FakeScanner::always(Verdict::Failed(fault))).await;
        let (id, _) = h.finished("file.bin", b"x").await;
        let s = h.until(id, ScanState::Failed).await;
        assert_eq!(s.fault, Some(code));
        assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Decide);
        // Scan again: this time it is clean.
        h.scanner.otherwise(Step::now(Verdict::Clean));
        h.core.rescan(id).await.unwrap();
        h.until(id, ScanState::Clean).await;
        h.core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn no_scanner_is_said_as_such_and_is_not_a_pass() {
    let scanner = FakeScanner::always(Verdict::Clean);
    scanner.set_available(false);
    let (h, _d) = Harness::new("unavailable", scanner).await;
    let (id, _) = h.finished("file.bin", b"x").await;
    let s = h.until(id, ScanState::Unavailable).await;
    assert_eq!(s.scanner, None);
    assert!(h.scanner.calls().is_empty());
    let settings = h.core.scan_settings().await;
    assert!(settings.enabled && !settings.scanner_available);
    assert!(settings.scanner_problem.is_some());
    h.core.shutdown().await.unwrap();
}

#[tokio::test]
async fn while_scanning_open_waits_and_one_scan_runs_at_a_time() {
    let scanner = FakeScanner::default();
    scanner.otherwise(Step::after(Verdict::Clean, Duration::from_millis(80)));
    let (h, _d) = Harness::new("bounded", scanner).await;
    let mut ids = Vec::new();
    for i in 0..5 {
        ids.push(h.finished(&format!("f{i}.bin"), b"x").await.0);
    }
    assert_eq!(h.core.scan_gate(ids[4]).await.unwrap(), OpenGate::Scanning);
    for id in &ids {
        h.until(*id, ScanState::Clean).await;
    }
    assert_eq!(h.scanner.most_running(), 1);
    assert_eq!(h.scanner.calls().len(), 5);
    h.core.shutdown().await.unwrap();
}

/// perf/v2-speed-recovery: VoltGet's own on-demand scan is opt-in. A new
/// profile scans nothing, and a finished download opens at once.
#[tokio::test]
async fn a_new_profile_does_not_scan_and_opens_at_once() {
    let dir = scratch("default-off");
    let scanner = Arc::new(FakeScanner::default());
    let core = start_raw(&dir.0, scanner.clone(), Arc::new(FakeEngine::new(Script::ok()))).await;
    assert!(!core.settings().await.scan.enabled, "scanning is off until the user turns it on");
    let path = dir.0.join("downloads").join("f.zip");
    std::fs::write(&path, b"x").unwrap();
    let id = core.complete_for_test(&path).await;
    assert_eq!(core.scan_gate(id).await.unwrap(), OpenGate::Allowed);
    assert!(scanner.calls().is_empty(), "no scanner process for a download");
    core.shutdown().await.unwrap();
}

/// A store written while scanning was on by default says `enabled: true`
/// without the user having chosen it: it loads as off. A choice made in
/// this version (on or off) survives a restart.
#[tokio::test]
async fn an_old_default_on_loads_as_off_and_a_choice_is_kept() {
    let dir = scratch("upgrade");
    let scanner = Arc::new(FakeScanner::default());
    let engine = Arc::new(FakeEngine::new(Script::ok()));
    let core = start_raw(&dir.0, scanner.clone(), engine.clone()).await;
    core.set_scan_settings(ScanSettings { enabled: true, ..ScanSettings::default() }).await.unwrap();
    core.shutdown().await.unwrap();
    drop(core);
    let core = start_raw(&dir.0, scanner.clone(), engine.clone()).await;
    assert!(core.settings().await.scan.enabled, "the user's own 'on' is kept");
    core.shutdown().await.unwrap();
    drop(core);
    // Rewrite the store as Build 12 wrote it: on, with no mark of a choice.
    let state = dir.0.join("state").join("voltget-jobs.json");
    let mut store: serde_json::Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    let scan = store["settings"]["scan"].as_object_mut().expect("scan settings are stored");
    assert_eq!(scan.remove("enabled_chosen"), Some(serde_json::Value::Bool(true)), "the store records the choice");
    assert_eq!(scan["enabled"], serde_json::Value::Bool(true));
    std::fs::write(&state, serde_json::to_vec(&store).unwrap()).unwrap();
    let core = start_raw(&dir.0, scanner.clone(), engine).await;
    assert!(!core.settings().await.scan.enabled, "an unchosen old default loads as off");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_second_completion_while_scanning_does_not_scan_twice() {
    let scanner = FakeScanner::default();
    scanner.otherwise(Step::after(Verdict::Clean, Duration::from_millis(150)));
    let (h, _d) = Harness::new("duplicate", scanner).await;
    let (id, _) = h.finished("f.bin", b"x").await;
    h.core.finish_held_for_test(id).await;
    h.core.finish_held_for_test(id).await;
    h.until(id, ScanState::Clean).await;
    assert_eq!(h.scanner.calls().len(), 1);
    h.core.shutdown().await.unwrap();
}

/// GUI-076: two quick changes to the scanning settings, the second built on
/// the first (as the Options window sends them): both are what the next
/// start reads.
#[tokio::test]
async fn two_quick_scan_changes_are_both_kept_across_a_restart() {
    let (h, d) = Harness::new("two-changes", FakeScanner::default()).await;
    let first = ScanSettings { scan_extracted: false, ..h.core.settings().await.scan };
    let second = ScanSettings { enabled: false, ..first.clone() };
    let (a, b) = tokio::join!(h.core.set_scan_settings(first), async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        h.core.set_scan_settings(second).await
    });
    a.unwrap();
    b.unwrap();
    let now = h.core.settings().await.scan;
    assert_eq!((now.enabled, now.scan_extracted), (false, false));
    h.core.shutdown().await.unwrap();
    drop(h.core);
    let core = start(&d.0, h.scanner.clone(), h.engine.clone()).await;
    let read = core.settings().await.scan;
    assert_eq!((read.enabled, read.scan_extracted), (false, false), "both changes are what the next start reads");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn scanning_off_scans_nothing_and_turning_it_off_stops_what_waits() {
    let scanner = FakeScanner::default();
    scanner.otherwise(Step::after(Verdict::Clean, Duration::from_millis(300)));
    let (h, _d) = Harness::new("off", scanner).await;
    let (a, _) = h.finished("a.bin", b"x").await;
    let (b, _) = h.finished("b.bin", b"x").await;
    h.until(a, ScanState::Scanning).await;
    h.core.set_scan_settings(ScanSettings { enabled: false, ..ScanSettings::default() }).await.unwrap();
    // The running one and the waiting one are cancelled, not clean.
    h.until(a, ScanState::Cancelled).await;
    h.until(b, ScanState::Cancelled).await;
    // Cancelled is not clean: Open asks.
    assert_eq!(h.core.scan_gate(a).await.unwrap(), OpenGate::Decide);
    let (c, _) = h.finished("c.bin", b"x").await;
    assert_eq!(h.scan(c).await, None);
    assert_eq!(h.core.scan_gate(c).await.unwrap(), OpenGate::Allowed);
    assert_eq!(h.scanner.calls().len(), 1);
    h.core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_file_that_changes_after_a_clean_scan_is_no_longer_called_clean() {
    let (h, _d) = Harness::new("changed", FakeScanner::always(Verdict::Clean)).await;
    let (id, path) = h.finished("f.bin", b"first").await;
    h.until(id, ScanState::Clean).await;
    assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Allowed);
    std::fs::write(&path, b"something else entirely").unwrap();
    assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Decide);
    assert_eq!(h.scan(id).await.unwrap().state, ScanState::Changed);
    h.core.rescan(id).await.unwrap();
    h.until(id, ScanState::Clean).await;
    assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Allowed);
    h.core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_during_a_scan_is_interrupted_then_scanned_again_never_clean_in_between() {
    let dir = scratch("restart");
    let slow = Arc::new(FakeScanner::default());
    slow.otherwise(Step::after(Verdict::Clean, Duration::from_secs(30)));
    let engine = Arc::new(FakeEngine::new(Script::ok()));
    let core = start(&dir.0, slow.clone(), engine.clone()).await;
    let path = dir.0.join("downloads").join("f.bin");
    std::fs::write(&path, b"x").unwrap();
    let id = core.complete_for_test(&path).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(core.get_download(id).await.unwrap().summary.scan.unwrap().state, ScanState::Scanning);
    core.shutdown().await.unwrap();
    drop(core);

    // The next run: what it loads is interrupted, and it scans again.
    let quick = Arc::new(FakeScanner::default());
    quick.otherwise(Step::after(Verdict::Clean, Duration::from_millis(200)));
    let core = start(&dir.0, quick.clone(), engine).await;
    let first = core.get_download(id).await.unwrap().summary.scan.unwrap().state;
    assert!(matches!(first, ScanState::Queued | ScanState::Scanning), "{first:?}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while core.get_download(id).await.unwrap().summary.scan.unwrap().state != ScanState::Clean {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(quick.calls(), vec![path]);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn removing_a_download_stops_its_scan() {
    let scanner = FakeScanner::default();
    scanner.otherwise(Step::after(Verdict::Clean, Duration::from_secs(30)));
    let (h, _d) = Harness::new("remove", scanner).await;
    let (id, _) = h.finished("f.bin", b"x").await;
    h.until(id, ScanState::Scanning).await;
    let started = Instant::now();
    h.core.remove(id, true).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(h.core.get_download(id).await.is_none());
    h.core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_torrent_folder_is_scanned_as_one_folder() {
    let (h, _d) = Harness::new("folder", FakeScanner::always(Verdict::Clean)).await;
    let folder = h.dir.join("downloads").join("Season 1");
    std::fs::create_dir_all(folder.join("extras")).unwrap();
    std::fs::write(folder.join("ep01.mkv"), b"x").unwrap();
    std::fs::write(folder.join("extras").join("notes.txt"), b"y").unwrap();
    let id = h.core.complete_for_test(&folder).await;
    h.until(id, ScanState::Clean).await;
    assert_eq!(h.scanner.calls(), vec![folder]);
    h.core.shutdown().await.unwrap();
}

async fn auto_extract(core: &VoltGetCore) {
    core.set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, concurrency: 1, ..Default::default() })
        .await
        .unwrap();
}

fn zip() -> Vec<u8> {
    voltget_archive::testing::zip(&[Item::file("Release/a.txt", b"hello")])
}

#[tokio::test]
async fn an_archive_is_extracted_only_after_a_clean_scan_and_what_comes_out_is_scanned_too() {
    let scanner = FakeScanner::default();
    scanner.otherwise(Step::after(Verdict::Clean, Duration::from_millis(150)));
    let (h, _d) = Harness::new("archive", scanner).await;
    auto_extract(&h.core).await;
    let (id, path) = h.finished("release.zip", &zip()).await;
    // While the archive is being scanned, nothing is extracted.
    h.until(id, ScanState::Scanning).await;
    assert_eq!(h.engine.extracts(), 0);
    h.until(id, ScanState::Clean).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let d = h.core.get_download(id).await.unwrap().summary;
        if d.archive.map(|a| a.state) == Some(ArchiveState::Complete) && d.scan.and_then(|s| s.extracted) == Some(ScanState::Clean) {
            break;
        }
        assert!(Instant::now() < deadline, "{:?}", h.core.get_download(id).await.unwrap().summary);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let calls = h.scanner.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], path);
    assert_ne!(calls[1], path, "the second scan is of what was extracted");
    h.core.shutdown().await.unwrap();
}

/// Deleting the archive after extracting waits for the scan of what came
/// out: while that runs the archive is still there, a clean verdict lets it
/// go, and a threat keeps it for the user to decide (MP3 Phase L, IR-2).
#[tokio::test]
async fn an_archive_deleted_after_extracting_waits_for_the_scan_of_what_came_out() {
    for (verdict, deleted) in [(Verdict::Clean, true), (Verdict::Threat { name: None, removed: false }, false)] {
        let after = if deleted { ScanState::Clean } else { ScanState::Threat };
        let scanner = FakeScanner::default();
        scanner.then(Step::now(Verdict::Clean)).then(Step::after(verdict, Duration::from_millis(600)));
        let (h, _d) = Harness::new(if deleted { "delete-clean" } else { "delete-threat" }, scanner).await;
        h.core
            .set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, delete_after: true, concurrency: 1, ..Default::default() })
            .await
            .unwrap();
        let (id, path) = h.finished("release.zip", &zip()).await;
        let reached = |want: Option<ScanState>| {
            let h = &h;
            async move {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    let d = h.core.get_download(id).await.unwrap().summary;
                    if d.archive.map(|a| a.state) == Some(ArchiveState::Complete) && d.scan.and_then(|s| s.extracted) == want {
                        return;
                    }
                    assert!(Instant::now() < deadline, "{want:?}: {:?}", h.core.get_download(id).await.unwrap().summary);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        };
        reached(Some(ScanState::Scanning)).await;
        assert!(path.is_file(), "deleted before what came out of it was scanned");
        reached(Some(after)).await;
        if deleted {
            let deadline = Instant::now() + Duration::from_secs(10);
            while path.exists() {
                assert!(Instant::now() < deadline, "a clean verdict never let the archive go");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } else {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(path.is_file(), "a threat in what came out keeps the archive");
        }
        h.core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_threat_in_an_archive_stops_its_extraction() {
    let (h, _d) = Harness::new("archive-threat", FakeScanner::always(Verdict::Threat { name: None, removed: false })).await;
    auto_extract(&h.core).await;
    let (id, _) = h.finished("release.zip", &zip()).await;
    h.until(id, ScanState::Threat).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.engine.extracts(), 0);
    assert!(h.core.start_extraction(id, None).await.is_err());
    h.core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_scan_does_not_extract_by_itself_but_the_user_may() {
    let (h, _d) = Harness::new("archive-failed", FakeScanner::always(Verdict::Failed(Fault::Timeout))).await;
    auto_extract(&h.core).await;
    let (id, _) = h.finished("release.zip", &zip()).await;
    h.until(id, ScanState::Failed).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.engine.extracts(), 0);
    h.core.start_extraction(id, None).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.core.get_download(id).await.unwrap().summary.archive.map(|a| a.state) != Some(ArchiveState::Complete) {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_cancelled_scan_is_not_clean_and_never_extracts_by_itself() {
    let (h, _d) = Harness::new("archive-cancelled", FakeScanner::always(Verdict::Cancelled)).await;
    auto_extract(&h.core).await;
    let (id, _) = h.finished("release.zip", &zip()).await;
    h.until(id, ScanState::Cancelled).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.engine.extracts(), 0, "cancelled is not clean");
    // The user may still decide to.
    h.core.start_extraction(id, None).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.core.get_download(id).await.unwrap().summary.archive.map(|a| a.state) != Some(ArchiveState::Complete) {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.core.shutdown().await.unwrap();
}

/// The race behind 5c515bd, made deterministic: the automatic request
/// arrives after a verdict that does not allow it. Asking must not be
/// enough; the gate is checked where the extraction would start.
#[tokio::test]
async fn an_automatic_request_that_arrives_after_the_verdict_is_still_refused() {
    for (tag, verdict, want) in [
        ("late-failed", Verdict::Failed(Fault::Timeout), ScanState::Failed),
        ("late-cancelled", Verdict::Cancelled, ScanState::Cancelled),
        ("late-threat", Verdict::Threat { name: None, removed: false }, ScanState::Threat),
    ] {
        let (h, _d) = Harness::new(tag, FakeScanner::always(verdict)).await;
        auto_extract(&h.core).await;
        let (id, _) = h.finished("release.zip", &zip()).await;
        h.until(id, want).await;
        h.core.want_auto_extraction_for_test(id).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(h.engine.extracts(), 0, "{want:?}: extracted after a late automatic request");
        let a = h.core.get_download(id).await.unwrap().summary.archive.unwrap();
        assert_eq!(a.state, ArchiveState::Pending, "{want:?}: left for the user, not started");
        h.core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_file_changed_since_its_clean_scan_is_scanned_again_before_it_is_extracted() {
    let scanner = FakeScanner::default();
    scanner.then(Step::now(Verdict::Clean));
    // The second scan — of the changed file — finds a threat.
    scanner.otherwise(Step::now(Verdict::Threat { name: None, removed: false }));
    let (h, _d) = Harness::new("archive-changed", scanner).await;
    let (id, path) = h.finished("release.zip", &zip()).await;
    h.until(id, ScanState::Clean).await;
    // Something else rewrites the file after the scan said it was clean.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut other = zip();
    other.extend_from_slice(b"appended");
    std::fs::write(&path, other).unwrap();

    h.core.start_extraction(id, None).await.unwrap();
    h.until(id, ScanState::Threat).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.engine.extracts(), 0, "the clean verdict was about a different file");
    assert_eq!(h.scanner.calls().len(), 2, "the changed file was scanned again");
    h.core.shutdown().await.unwrap();
}

#[tokio::test]
async fn with_scanning_off_a_changed_file_is_left_to_the_user() {
    let (h, _d) = Harness::new("archive-changed-off", FakeScanner::always(Verdict::Clean)).await;
    // Ask: nothing extracts until the user says so.
    h.core.set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Ask, concurrency: 1, ..Default::default() }).await.unwrap();
    let (id, path) = h.finished("release.zip", &zip()).await;
    h.until(id, ScanState::Clean).await;
    h.core.set_scan_settings(ScanSettings { enabled: false, ..Default::default() }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    std::fs::write(&path, b"PK changed").unwrap();

    h.core.start_extraction(id, None).await.unwrap();
    h.until(id, ScanState::Changed).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.engine.extracts(), 0);
    // Asked again, now seeing that it changed: the user's decision.
    h.core.start_extraction(id, None).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.engine.extracts() == 0 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.core.shutdown().await.unwrap();
}

/// Found live with the real Defender and EICAR: real-time protection
/// quarantined the file five seconds after it detected it, after VoltGet's
/// scan had finished and recorded "not removed". The Core now asks again.
#[tokio::test]
async fn a_threat_the_scanner_removes_a_moment_later_is_then_reported_removed() {
    let (h, _d) = Harness::new("removed-later", FakeScanner::always(Verdict::Threat { name: Some("Virus:DOS/EICAR_Test_File".into()), removed: false })).await;
    let (id, _) = h.finished("eicar.txt", b"x").await;
    let s = h.until(id, ScanState::Threat).await;
    assert!(!s.removed);
    h.scanner.set_removed(true);
    let deadline = Instant::now() + voltget_app_api_removal_first() + Duration::from_secs(3);
    loop {
        if h.scan(id).await.unwrap().removed {
            break;
        }
        assert!(Instant::now() < deadline, "never reported removed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    h.core.shutdown().await.unwrap();
}

/// The first follow-up check, as the Core schedules it.
fn voltget_app_api_removal_first() -> Duration {
    Duration::from_secs(5)
}

/// Found by the security audit: a download that finished while scanning was
/// on but had no scan yet (the moment before it is queued, or VoltGet ended
/// in that moment) opened without one.
#[tokio::test]
async fn a_finished_download_without_a_scan_is_scanned_before_it_opens() {
    let scanner = FakeScanner::default();
    scanner.otherwise(Step::after(Verdict::Clean, Duration::from_millis(100)));
    let (h, _d) = Harness::new("unscanned", scanner).await;
    // Finished while scanning was off: no scan.
    h.core.set_scan_settings(ScanSettings { enabled: false, ..ScanSettings::default() }).await.unwrap();
    let (id, _) = h.finished("f.bin", b"x").await;
    assert_eq!(h.scan(id).await, None);
    // Scanning is on now: the first Open scans it first.
    h.core.set_scan_settings(ScanSettings { enabled: true, ..ScanSettings::default() }).await.unwrap();
    assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Scanning);
    h.until(id, ScanState::Clean).await;
    assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Allowed);
    h.core.shutdown().await.unwrap();
}

/// Also from the audit: "no scanner" from a scanner that is there is a
/// failed scan, not a pass.
#[tokio::test]
async fn unavailable_from_an_available_scanner_is_a_failure() {
    let (h, _d) = Harness::new("unavailable-midscan", FakeScanner::always(Verdict::Failed(Fault::Unavailable))).await;
    let (id, _) = h.finished("f.bin", b"x").await;
    let s = h.until(id, ScanState::Failed).await;
    assert_eq!(s.fault, Some(ScanFaultCode::Unknown));
    assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Decide);
    h.core.shutdown().await.unwrap();
}

/// The same, when the file was swapped for another of the same size and its
/// time put back, which size and time alone cannot see: the file's NTFS id
/// and change time can.
#[tokio::test]
async fn a_file_swapped_for_one_of_the_same_size_and_time_is_no_longer_called_clean() {
    let (h, _d) = Harness::new("swapped", FakeScanner::always(Verdict::Clean)).await;
    let (id, path) = h.finished("swap.bin", b"the real one").await;
    h.until(id, ScanState::Clean).await;
    assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Allowed);

    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let other = path.with_extension("tmp");
    std::fs::write(&other, b"an impostor!").unwrap();
    std::fs::rename(&other, &path).unwrap();
    std::fs::File::options().write(true).open(&path).unwrap().set_modified(modified).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), b"the real one".len() as u64);
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), modified);

    assert_eq!(h.core.scan_gate(id).await.unwrap(), OpenGate::Decide, "the impostor passed for the scanned file");
    assert_eq!(h.scan(id).await.unwrap().state, ScanState::Changed);
    h.core.shutdown().await.unwrap();
}

/// Wait until the archive of `id` is extracted and what came out scanned.
async fn extracted_and_scanned(core: &VoltGetCore, id: DownloadId) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let d = core.get_download(id).await.unwrap().summary;
        if d.archive.as_ref().map(|a| a.state) == Some(ArchiveState::Complete) && d.scan.as_ref().and_then(|s| s.extracted) == Some(ScanState::Clean) {
            return;
        }
        assert!(Instant::now() < deadline, "{:?} {:?}", d.archive, d.scan);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A crash between recording a completion and running what follows it
/// (the scan, archive detection, extraction): the next start runs it,
/// once, and the start after that runs nothing (MP3 Phase L, IR-3).
#[tokio::test]
async fn a_completion_cut_off_by_a_crash_runs_its_pipeline_once_at_the_next_start() {
    let dir = scratch("cutoff");
    let quick = || {
        let s = FakeScanner::default();
        s.otherwise(Step::after(Verdict::Clean, Duration::from_millis(50)));
        Arc::new(s)
    };
    let (scanner, engine) = (quick(), Arc::new(FakeEngine::new(Script::ok())));
    let core = start(&dir.0, scanner.clone(), engine.clone()).await;
    auto_extract(&core).await;
    let path = dir.0.join("downloads").join("release.zip");
    std::fs::write(&path, zip()).unwrap();
    let id = core.complete_cut_off_for_test(&path).await;
    let d = core.get_download(id).await.unwrap().summary;
    assert!(d.scan.is_none() && d.archive.is_none(), "nothing of the pipeline ran");
    core.shutdown().await.unwrap();
    drop(core);
    assert!(scanner.calls().is_empty() && engine.extracts() == 0);

    // The next start finds it and runs it.
    let (scanner, engine) = (quick(), Arc::new(FakeEngine::new(Script::ok())));
    let core = start(&dir.0, scanner.clone(), engine.clone()).await;
    extracted_and_scanned(&core, id).await;
    assert_eq!(engine.extracts(), 1);
    let calls = scanner.calls();
    assert_eq!(calls.len(), 2, "the archive, then what came out: {calls:?}");
    assert_eq!(calls[0], path);
    core.shutdown().await.unwrap();
    drop(core);

    // The one after finds nothing to redo.
    let (scanner, engine) = (quick(), Arc::new(FakeEngine::new(Script::ok())));
    let core = start(&dir.0, scanner.clone(), engine.clone()).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(scanner.calls().is_empty(), "scanned again: {:?}", scanner.calls());
    assert_eq!(engine.extracts(), 0, "extracted again");
    let d = core.get_download(id).await.unwrap().summary;
    assert_eq!(d.archive.map(|a| a.state), Some(ArchiveState::Complete));
    assert_eq!(d.scan.map(|s| s.state), Some(ScanState::Clean));
    core.shutdown().await.unwrap();
}

/// Running what follows a completion again, as a start that finds it cut
/// off half-way does, repeats none of what already happened.
#[tokio::test]
async fn a_pipeline_run_again_repeats_no_step() {
    let scanner = FakeScanner::default();
    scanner.otherwise(Step::after(Verdict::Clean, Duration::from_millis(50)));
    let (h, _d) = Harness::new("rerun", scanner).await;
    auto_extract(&h.core).await;
    let (id, _) = h.finished("release.zip", &zip()).await;
    extracted_and_scanned(&h.core, id).await;
    let (scans, extracts) = (h.scanner.calls().len(), h.engine.extracts());
    h.core.rerun_completion_pipeline_for_test(id).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(h.scanner.calls().len(), scans, "no second scan of a settled verdict");
    assert_eq!(h.engine.extracts(), extracts, "no second extraction");
    let d = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(d.archive.map(|a| a.state), Some(ArchiveState::Complete));
    h.core.shutdown().await.unwrap();
}

/// A completion cut off by a crash, of an archive set to be deleted after
/// extracting: at the next start it is scanned, extracted, what came out
/// scanned, and only then deleted; never before its pipeline has run.
#[tokio::test]
async fn a_cut_off_archive_set_to_be_deleted_goes_only_after_its_pipeline_has_run() {
    let dir = scratch("cutoff-delete");
    let scanner = Arc::new(FakeScanner::default());
    scanner.otherwise(Step::after(Verdict::Clean, Duration::from_millis(50)));
    let engine = Arc::new(FakeEngine::new(Script::ok()));
    let core = start(&dir.0, scanner.clone(), engine.clone()).await;
    core.set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, delete_after: true, concurrency: 1, ..Default::default() })
        .await
        .unwrap();
    let path = dir.0.join("downloads").join("release.zip");
    std::fs::write(&path, zip()).unwrap();
    let id = core.complete_cut_off_for_test(&path).await;
    core.shutdown().await.unwrap();
    drop(core);
    assert!(path.is_file());

    let core = start(&dir.0, scanner.clone(), engine.clone()).await;
    extracted_and_scanned(&core, id).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while path.exists() {
        assert!(Instant::now() < deadline, "the archive was never let go after its pipeline ran");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(scanner.calls().first(), Some(&path), "scanned before it went");
    core.shutdown().await.unwrap();
}

/// An archive set to be deleted after extracting is not deleted while a
/// download that is one of its files has not had its own pipeline run (a
/// crash cut it off): that file is still to be scanned and exported. Once
/// that pipeline has run, the deletion goes ahead (MP3 Phase L, IR-3).
#[tokio::test]
async fn an_archive_waits_to_be_deleted_for_the_pipeline_of_every_download_it_is_made_of() {
    let scanner = FakeScanner::default();
    scanner.otherwise(Step::after(Verdict::Clean, Duration::from_millis(50)));
    let (h, _d) = Harness::new("held-volume", scanner).await;
    h.core
        .set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, delete_after: true, concurrency: 1, ..Default::default() })
        .await
        .unwrap();
    let path = h.dir.join("downloads").join("release.zip");
    std::fs::write(&path, zip()).unwrap();
    // A download of that same file whose completion a crash cut off...
    let cut_off = h.core.complete_cut_off_for_test(&path).await;
    // ...and the one that extracts it, all the way.
    let id = h.core.complete_for_test(&path).await;
    extracted_and_scanned(&h.core, id).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(path.is_file(), "deleted before the pipeline of a download it is made of had run");

    // That pipeline runs, with nothing left for it to do that would settle
    // anything else: no scanning, no extraction of its own.
    h.core.set_scan_settings(ScanSettings { enabled: false, ..ScanSettings::default() }).await.unwrap();
    h.core
        .set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Ask, delete_after: true, concurrency: 1, ..Default::default() })
        .await
        .unwrap();
    h.core.rerun_completion_pipeline_for_test(cut_off).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while path.exists() {
        assert!(Instant::now() < deadline, "never let go once every pipeline had run");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.core.shutdown().await.unwrap();
}

/// A crash between moving what was extracted into the user's folder and
/// recording it: the next start finds the files where they were moved and
/// records the extraction complete, scans what came out, makes no second
/// copy, and keeps the archive although it was set to be deleted: a restart
/// keeps what it is unsure about (MP3 Phase L, IR-5).
#[tokio::test]
async fn an_extraction_cut_off_after_moving_its_files_is_complete_and_never_copied_twice() {
    let dir = scratch("placed");
    let quick = || {
        let s = FakeScanner::default();
        s.otherwise(Step::after(Verdict::Clean, Duration::from_millis(50)));
        Arc::new(s)
    };
    let core = start(&dir.0, quick(), Arc::new(FakeEngine::new(Script::ok()))).await;
    core.set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, delete_after: true, concurrency: 1, ..Default::default() })
        .await
        .unwrap();
    core.crash_after_placing_for_test();
    let downloads = dir.0.join("downloads");
    let path = downloads.join("release.zip");
    std::fs::write(&path, zip()).unwrap();
    let id = core.complete_for_test(&path).await;
    let placed = downloads.join("Release");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !placed.join("a.txt").is_file() {
        assert!(Instant::now() < deadline, "never placed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let before = core.get_download(id).await.unwrap().summary.archive.map(|a| a.state);
    assert_ne!(before, Some(ArchiveState::Complete), "the crash came before it was recorded");
    core.shutdown().await.unwrap();
    drop(core);

    let (scanner, engine) = (quick(), Arc::new(FakeEngine::new(Script::ok())));
    let core = start(&dir.0, scanner.clone(), engine.clone()).await;
    let d = core.get_download(id).await.unwrap();
    assert_eq!(d.summary.archive.map(|a| a.state), Some(ArchiveState::Complete), "found where it was moved");
    assert_eq!(d.archive.and_then(|a| a.output_dir).map(PathBuf::from), Some(placed.clone()));
    extracted_and_scanned(&core, id).await;
    assert_eq!(scanner.calls(), vec![placed.clone()], "what came out is scanned, once");
    // Asking again extracts nothing: it is done.
    assert!(core.start_extraction(id, None).await.is_err());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(engine.extracts(), 0);
    assert!(!downloads.join("Release (1)").exists(), "no second copy beside the first");
    assert!(path.is_file(), "the archive is kept after a restart that had to work out what happened");
    core.shutdown().await.unwrap();
}
