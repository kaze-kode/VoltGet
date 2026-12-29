// SPDX-License-Identifier: AGPL-3.0-only
//! ENG-077: the user's own command-line scanner, as a real process the Core
//! starts on each finished download. `voltget-fake-scanner` stands in for a
//! vendor's scanner: it answers by exit code, as they do. A real third-party
//! scanner is external validation, pending.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::scan::custom::CustomScannerConfig;
use voltget_app_api::{CoreConfig, DownloadId, InterfaceSource, OpenGate, ScanFaultCode, ScanState, VoltGetCore};

/// By its full path, as the product requires (a cross-built test program has
/// a path that is relative on the machine it runs on).
fn fake_exe() -> String {
    std::path::absolute(env!("CARGO_BIN_EXE_voltget-fake-scanner")).unwrap().to_string_lossy().into_owned()
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("voltget-scan-custom-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

/// No scanner supplied: the Core picks its own, as the app does.
async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![]);
    cfg.schedule_ticks = false;
    let fresh = !dir.join("state").join("voltget-jobs.json").exists();
    let core = VoltGetCore::start(cfg).await.unwrap();
    // Scanning is opt-in; these tests are about what it does when on.
    if fresh {
        core.set_scan_settings(voltget_app_api::ScanSettings { enabled: true, ..Default::default() }).await.unwrap();
    }
    core
}

fn fake(timeout_secs: Option<u32>) -> CustomScannerConfig {
    CustomScannerConfig {
        name: "Other AV".into(),
        exe: fake_exe(),
        args: vec!["/scan".into(), "--file={path}".into()],
        clean_codes: vec![0],
        threat_codes: vec![3],
        timeout_secs,
    }
}

async fn finished(core: &VoltGetCore, dir: &Path, name: &str, body: &[u8]) -> (DownloadId, PathBuf) {
    let path = dir.join("downloads").join(name);
    std::fs::write(&path, body).unwrap();
    (core.complete_for_test(&path).await, path)
}

async fn settled(core: &VoltGetCore, id: DownloadId) -> voltget_app_api::ScanSummary {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.unwrap().summary.scan;
        if let Some(s) = s.as_ref().filter(|s| !matches!(s.state, ScanState::Queued | ScanState::Scanning)) {
            return s.clone();
        }
        assert!(Instant::now() < deadline, "the scan never settled: {s:?}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_custom_scanners_exit_codes_are_mapped_and_nothing_unlisted_is_clean() {
    let dir = scratch("codes");
    let core = start(&dir.0).await;
    let s = core.set_scan_engine(Some(fake(Some(3)))).await.unwrap();
    assert_eq!((s.scanner_name.as_deref(), s.scanner_available), (Some("Other AV"), true));

    // A name a shell would split, quote or run: one argument all the same.
    let (clean, _) = finished(&core, &dir.0, "setup (1) & 'x' ; v2.exe", b"MZ harmless").await;
    let s = settled(&core, clean).await;
    assert_eq!(s.state, ScanState::Clean, "{s:?}");
    assert_eq!(s.scanner.as_deref(), Some("Other AV"));
    assert_eq!(core.scan_gate(clean).await.unwrap(), OpenGate::Allowed);

    let (bad, bad_path) = finished(&core, &dir.0, "invoice.exe", b"MZ FAKE-THREAT").await;
    let s = settled(&core, bad).await;
    assert_eq!(s.state, ScanState::Threat, "{s:?}");
    assert!(!s.removed && bad_path.exists());
    assert_ne!(core.scan_gate(bad).await.unwrap(), OpenGate::Allowed, "a threat is never opened");

    let (gone, gone_path) = finished(&core, &dir.0, "dropper.exe", b"MZ FAKE-REMOVE").await;
    let s = settled(&core, gone).await;
    assert_eq!(s.state, ScanState::Threat);
    assert!(s.removed && !gone_path.exists(), "the scanner took the file: said so");

    let (odd, _) = finished(&core, &dir.0, "odd.bin", b"FAKE-ODD").await;
    let s = settled(&core, odd).await;
    assert_eq!((s.state, s.fault), (ScanState::Failed, Some(ScanFaultCode::ProcessFailed)), "an unlisted code is a failure: {s:?}");
    assert_ne!(core.scan_gate(odd).await.unwrap(), OpenGate::Allowed);

    // A scanner that never answers is stopped at the user's limit.
    let began = Instant::now();
    let (hang, _) = finished(&core, &dir.0, "hang.bin", b"FAKE-HANG").await;
    let s = settled(&core, hang).await;
    assert_eq!((s.state, s.fault), (ScanState::Failed, Some(ScanFaultCode::Timeout)), "{s:?}");
    assert!(began.elapsed() < Duration::from_secs(30), "{:?}", began.elapsed());
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scanner_that_cannot_be_run_safely_is_refused_and_the_choice_survives_a_restart() {
    let dir = scratch("choice");
    let core = start(&dir.0).await;
    let before = core.scan_settings().await;
    let bat = dir.0.join("scan.bat");
    std::fs::write(&bat, "@echo off\r\nexit 0\r\n").unwrap();
    for refused in [
        CustomScannerConfig { exe: bat.to_string_lossy().into_owned(), ..fake(None) },
        CustomScannerConfig { exe: "fake-scanner.exe".into(), ..fake(None) },
        CustomScannerConfig { args: vec!["/scan".into()], ..fake(None) },
        CustomScannerConfig { threat_codes: vec![0], ..fake(None) },
    ] {
        assert!(core.set_scan_engine(Some(refused)).await.is_err());
    }
    assert_eq!(core.scan_settings().await.scanner_name, before.scanner_name, "the scanner in use stays");
    assert!(core.scan_settings().await.custom_scanner.is_none());

    core.set_scan_engine(Some(fake(None))).await.unwrap();
    // Turning scanning on and off keeps the chosen scanner.
    let mut s = core.scan_settings().await;
    s.custom_scanner = None;
    s.scan_extracted = false;
    core.set_scan_settings(s).await.unwrap();
    core.shutdown().await.unwrap();

    let core = start(&dir.0).await;
    let s = core.scan_settings().await;
    assert_eq!(s.custom_scanner, Some(fake(None)));
    assert_eq!(s.scanner_name.as_deref(), Some("Other AV"));
    let (id, _) = finished(&core, &dir.0, "after-restart.bin", b"FAKE-THREAT").await;
    assert_eq!(settled(&core, id).await.state, ScanState::Threat);
    // And back to the scanner this PC has.
    let s = core.set_scan_engine(None).await.unwrap();
    assert!(s.custom_scanner.is_none());
    assert_ne!(s.scanner_name.as_deref(), Some("Other AV"));
    core.shutdown().await.unwrap();
}
