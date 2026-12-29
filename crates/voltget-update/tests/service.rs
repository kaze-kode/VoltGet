// SPDX-License-Identifier: AGPL-3.0-only
//! The update service end to end, over a scripted transport: discovery,
//! refusal of bad releases, download, verification, staging, cancellation,
//! restart recovery and install hand-over.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use voltget_update::testing::{fake_installer, package_name, Answer, ManifestSpec, ScriptedTransport, TestSigner};
use voltget_update::{
    AppVersion, DistributionSite, FaultCode, GitHubReleases, NetFault, ServiceConfig, Target, UpdateMode, UpdateNotice, UpdateService, UpdateSource, UpdateState, UpdateStatus,
};

const MANIFEST: &str = "https://github.com/voltget/voltget/releases/download/updates/windows-x86_64.json";

fn asset(v: &str) -> String {
    format!("https://github.com/voltget/voltget/releases/download/v{v}/{}", package_name(v))
}

struct Rig {
    dir: PathBuf,
    signer: TestSigner,
    net: ScriptedTransport,
}

impl Rig {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("voltget-update-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self { dir, signer: TestSigner::generate(), net: ScriptedTransport::new() }
    }

    fn service_at(&self, current: &str) -> Arc<UpdateService> {
        let mut cfg = ServiceConfig::new(AppVersion::parse(current).unwrap(), &self.dir);
        cfg.source = Some(Arc::new(GitHubReleases::new("voltget", "voltget").unwrap()) as Arc<dyn UpdateSource>);
        cfg.key = Some(self.signer.key());
        UpdateService::new(cfg, Arc::new(self.net.clone()))
    }

    /// Publish `v` with a correctly signed package of `len` bytes.
    fn publish(&self, v: &str, len: usize) -> Vec<u8> {
        let pkg = fake_installer(len);
        let sig = self.signer.sign_release(&pkg, v);
        self.net.answer(MANIFEST, Answer::Body(self.signer.manifest(&ManifestSpec { version: v, url: &asset(v), signature: &sig, package: &pkg, notes: "Fixes.", ..Default::default() })));
        self.net.answer(&asset(v), Answer::Body(pkg.clone()));
        pkg
    }

    /// A validly signed manifest saying whatever it likes about its package.
    fn manifest_with(&self, v: &str, sig: &str, size: Option<u64>) {
        self.net.answer(MANIFEST, Answer::Body(self.signer.manifest(&ManifestSpec { version: v, url: &asset(v), signature: sig, size, ..Default::default() })));
    }

    fn staged(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.dir.join("updates"))
            .map(|r| r.flatten().map(|e| e.file_name().into_string().unwrap()).collect())
            .unwrap_or_default();
        v.sort();
        v
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn settle(svc: &UpdateService, want: impl Fn(&UpdateStatus) -> bool) -> UpdateStatus {
    let mut rx = svc.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let s = rx.borrow_and_update().clone();
        if want(&s) {
            return s;
        }
        if tokio::time::timeout_at(deadline, rx.changed()).await.is_err() {
            panic!("state not reached in time; last: {s:?}");
        }
    }
}

fn not_busy(s: &UpdateStatus) -> bool {
    !matches!(s.state, UpdateState::Downloading | UpdateState::Verifying | UpdateState::Checking)
}

// ── discovery ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_newer_release_is_offered_without_its_url() {
    let rig = Rig::new("newer");
    rig.publish("1.1.0", 4096);
    let svc = rig.service_at("1.0.0");
    let s = svc.check(true).await;
    assert_eq!(s.state, UpdateState::Available);
    let r = s.release.as_ref().unwrap();
    assert_eq!((r.version.as_str(), r.size, r.notes.as_str()), ("1.1.0", Some(4096), "Fixes."));
    assert!(s.last_checked_unix.is_some());
    let json = serde_json::to_string(&s).unwrap();
    assert!(!json.contains("github.com") && !json.contains("signature"), "{json}");
}

#[tokio::test]
async fn equal_and_older_releases_are_up_to_date_never_offered() {
    let rig = Rig::new("equal");
    rig.publish("1.0.0", 1024);
    let svc = rig.service_at("1.0.0");
    assert_eq!(svc.check(true).await.state, UpdateState::UpToDate);
    // A stale or compromised source offering an older build: refused.
    rig.publish("0.9.9", 1024);
    let s = svc.check(true).await;
    assert_eq!(s.state, UpdateState::UpToDate);
    assert!(s.release.is_none());
    assert_eq!(svc.download().state, UpdateState::UpToDate, "nothing to download");
    assert_eq!(rig.net.downloads.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn versions_compare_numerically_in_discovery() {
    let rig = Rig::new("numeric");
    rig.publish("1.0.10", 512);
    assert_eq!(rig.service_at("1.0.9").check(true).await.state, UpdateState::Available);
    rig.publish("1.10.0", 512);
    assert_eq!(rig.service_at("1.9.0").check(true).await.state, UpdateState::Available);
    rig.publish("1.9.0", 512);
    assert_eq!(rig.service_at("1.10.0").check(true).await.state, UpdateState::UpToDate);
}

#[tokio::test]
async fn a_manual_check_reports_each_way_it_can_fail() {
    let cases: Vec<(Answer, FaultCode)> = vec![
        (Answer::Fail(NetFault::Offline("no route".into())), FaultCode::Offline),
        (Answer::Fail(NetFault::Timeout), FaultCode::Timeout),
        (Answer::Fail(NetFault::Status(403)), FaultCode::RateLimited),
        (Answer::Fail(NetFault::Status(429)), FaultCode::RateLimited),
        (Answer::Fail(NetFault::Status(404)), FaultCode::NotFound),
        (Answer::Fail(NetFault::Status(502)), FaultCode::ServerError),
        (Answer::Fail(NetFault::TooLarge), FaultCode::ManifestTooLarge),
        (Answer::Body(b"<html>".to_vec()), FaultCode::MalformedManifest),
        (Answer::Body(vec![b' '; 70 * 1024]), FaultCode::ManifestTooLarge),
        (Answer::Slow(Duration::from_secs(5), Box::new(Answer::Body(vec![]))), FaultCode::Timeout),
    ];
    for (i, (answer, code)) in cases.into_iter().enumerate() {
        let rig = Rig::new(&format!("fail{i}"));
        rig.net.answer(MANIFEST, answer);
        let mut cfg = ServiceConfig::new(AppVersion::parse("1.0.0").unwrap(), &rig.dir);
        cfg.source = Some(Arc::new(GitHubReleases::new("voltget", "voltget").unwrap()));
        cfg.key = Some(rig.signer.key());
        cfg.check_timeout = Duration::from_millis(200);
        let svc = UpdateService::new(cfg, Arc::new(rig.net.clone()));
        let s = svc.check(true).await;
        assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(code)), "case {i}");
        assert!(s.last_checked_unix.is_none(), "a failed check is not a check");
    }
}

#[tokio::test]
async fn an_automatic_check_that_fails_stays_quiet_and_backs_off() {
    let rig = Rig::new("autofail");
    rig.net.answer(MANIFEST, Answer::Fail(NetFault::Offline("down".into())));
    let svc = rig.service_at("1.0.0");
    assert_eq!(svc.next_check_in(), Some(Duration::ZERO), "never checked: due now");
    let s = svc.check(false).await;
    assert_eq!((s.state, s.fault), (UpdateState::Idle, None));
    let wait = svc.next_check_in().unwrap();
    assert!(wait > Duration::from_secs(5 * 3600), "{wait:?}");
    // And a success schedules the next one a day out.
    rig.publish("1.0.0", 64);
    assert_eq!(svc.check(true).await.state, UpdateState::UpToDate);
    assert!(svc.next_check_in().unwrap() > Duration::from_secs(23 * 3600));
    svc.set_auto_check(false);
    assert_eq!(svc.next_check_in(), None);
    assert!(!svc.status().auto_check);
}

#[tokio::test]
async fn an_unconfigured_build_says_so_and_never_touches_the_network() {
    let rig = Rig::new("unconfigured");
    let cfg = ServiceConfig::new(AppVersion::parse("1.0.0").unwrap(), &rig.dir);
    let svc = UpdateService::new(cfg, Arc::new(rig.net.clone()));
    assert!(!svc.status().configured);
    assert_eq!(svc.next_check_in(), None);
    assert_eq!(svc.check(false).await.state, UpdateState::Idle);
    let s = svc.check(true).await;
    assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(FaultCode::NotConfigured)));
    assert_eq!(rig.net.fetches.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn simultaneous_checks_make_one_request() {
    let rig = Rig::new("simul");
    let pkg = fake_installer(256);
    let sig = rig.signer.sign_release(&pkg, "1.1.0");
    rig.net.answer(
        MANIFEST,
        Answer::Slow(Duration::from_millis(300), Box::new(Answer::Body(rig.signer.manifest(&ManifestSpec { url: &asset("1.1.0"), signature: &sig, ..Default::default() })))),
    );
    let svc = rig.service_at("1.0.0");
    let (a, b, c) = tokio::join!(svc.check(false), svc.check(true), svc.check(true));
    assert_eq!(rig.net.fetches.load(std::sync::atomic::Ordering::SeqCst), 1);
    let states = [a.state, b.state, c.state];
    assert!(states.contains(&UpdateState::Available) && states.contains(&UpdateState::Checking), "{states:?}");
}

// ── security ───────────────────────────────────────────────────────────────

async fn download_outcome(_rig: &Rig, svc: &Arc<UpdateService>) -> UpdateStatus {
    assert_eq!(svc.check(true).await.state, UpdateState::Available);
    svc.download();
    settle(svc, not_busy).await
}

#[tokio::test]
async fn a_valid_signature_reaches_ready_and_nothing_else_does() {
    let rig = Rig::new("valid");
    rig.publish("1.1.0", 70_000);
    let svc = rig.service_at("1.0.0");
    let s = download_outcome(&rig, &svc).await;
    assert_eq!(s.state, UpdateState::Ready);
    assert_eq!(s.received, 70_000);
    assert_eq!(rig.staged(), ["VoltGet-1.1.0-setup.exe"]);
    let pkg = svc.prepare_install().unwrap();
    assert_eq!(pkg.version.to_string(), "1.1.0");
    assert_eq!(svc.status().state, UpdateState::Installing);
}

async fn assert_rejected(rig: &Rig, code: FaultCode) {
    let svc = rig.service_at("1.0.0");
    let s = download_outcome(rig, &svc).await;
    assert_eq!((s.state, s.fault, s.security), (UpdateState::Failed, Some(code), true));
    assert!(s.release.is_none(), "a rejected release is not offered again");
    assert!(rig.staged().is_empty(), "an invalid package is not kept: {:?}", rig.staged());
    assert!(svc.prepare_install().is_err(), "an invalid package never reaches the installer");
    assert_eq!(svc.download().state, UpdateState::Failed, "no install-anyway path");
}

#[tokio::test]
async fn a_package_modified_after_signing_is_rejected() {
    let rig = Rig::new("modified");
    let mut pkg = rig.publish("1.1.0", 50_000);
    pkg[40_000] ^= 0xFF;
    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    assert_rejected(&rig, FaultCode::SignatureInvalid).await;
}

#[tokio::test]
async fn a_package_signed_with_another_key_is_rejected() {
    let rig = Rig::new("wrongkey");
    let pkg = fake_installer(2048);
    let sig = TestSigner::generate().sign_release(&pkg, "1.1.0");
    rig.manifest_with("1.1.0", &sig, Some(2048));
    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    assert_rejected(&rig, FaultCode::SignatureInvalid).await;
}

#[tokio::test]
async fn a_garbage_signature_is_rejected() {
    let rig = Rig::new("garbage");
    rig.manifest_with("1.1.0", "dW50cnVzdGVkIGNvbW1lbnQ6IHg=", Some(2048));
    rig.net.answer(&asset("1.1.0"), Answer::Body(fake_installer(2048)));
    assert_rejected(&rig, FaultCode::SignatureInvalid).await;
}

#[tokio::test]
async fn a_release_without_a_signature_is_never_downloaded() {
    let rig = Rig::new("nosig");
    rig.net.answer(MANIFEST, Answer::Body(rig.signer.manifest(&ManifestSpec { url: &asset("1.1.0"), ..Default::default() })));
    let svc = rig.service_at("1.0.0");
    let s = svc.check(true).await;
    assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(FaultCode::SignatureMissing)));
    assert_eq!(rig.net.downloads.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_older_genuine_package_announced_as_newer_is_rejected() {
    // Even under a genuine manifest signature: a new version number paired
    // with a real, validly signed older package would be a silent downgrade.
    let rig = Rig::new("replay");
    let old = fake_installer(3000);
    let sig = rig.signer.sign_release(&old, "0.9.0");
    rig.manifest_with("1.1.0", &sig, Some(3000));
    rig.net.answer(&asset("1.1.0"), Answer::Body(old));
    assert_rejected(&rig, FaultCode::VersionMismatch).await;
}

#[tokio::test]
async fn a_signature_that_names_no_version_is_rejected() {
    let rig = Rig::new("noversion");
    let pkg = fake_installer(3000);
    let sig = rig.signer.sign_as(&pkg, "pkg.bin");
    rig.manifest_with("1.1.0", &sig, Some(3000));
    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    assert_rejected(&rig, FaultCode::VersionMismatch).await;
}

#[tokio::test]
async fn a_signed_file_that_is_not_an_executable_is_rejected() {
    let rig = Rig::new("notexe");
    let pkg = b"#!/bin/sh\necho not an installer\n".to_vec();
    let sig = rig.signer.sign_release(&pkg, "1.1.0");
    rig.manifest_with("1.1.0", &sig, Some(pkg.len() as u64));
    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    assert_rejected(&rig, FaultCode::NotAnInstaller).await;
}

#[tokio::test]
async fn tampered_asset_urls_are_refused_before_any_download() {
    for (url, code) in [
        ("http://github.com/voltget/voltget/releases/download/v1.1.0/x.exe", FaultCode::InsecureUrl),
        ("https://evil.example/VoltGet_1.1.0_x64-setup.exe", FaultCode::UntrustedHost),
        ("file:///C:/Windows/System32/calc.exe", FaultCode::InsecureUrl),
        ("https://github.com/voltget/voltget/releases/download/v1.1.0/../../../../evil/x.exe", FaultCode::UntrustedHost),
    ] {
        let rig = Rig::new("tamper");
        rig.net.answer(MANIFEST, Answer::Body(rig.signer.manifest(&ManifestSpec { url, signature: "c2ln", ..Default::default() })));
        let svc = rig.service_at("1.0.0");
        let s = svc.check(true).await;
        assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(code)), "{url}");
        assert_eq!(rig.net.downloads.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn malicious_release_notes_arrive_as_inert_text() {
    let rig = Rig::new("notes");
    let pkg = fake_installer(100);
    let sig = rig.signer.sign_release(&pkg, "1.1.0");
    let notes = "<img src=x onerror=alert(1)>\u{202E}exe.txt\u{0000}";
    rig.net.answer(MANIFEST, Answer::Body(rig.signer.manifest(&ManifestSpec { url: &asset("1.1.0"), signature: &sig, notes, ..Default::default() })));
    let s = rig.service_at("1.0.0").check(true).await;
    assert_eq!(s.release.unwrap().notes, "<img src=x onerror=alert(1)>exe.txt");
}

#[tokio::test]
async fn a_package_bigger_or_smaller_than_announced_is_rejected() {
    let rig = Rig::new("size");
    let pkg = fake_installer(5000);
    let sig = rig.signer.sign_release(&pkg, "1.1.0");
    // Says 4000: the download is capped there and fails.
    rig.manifest_with("1.1.0", &sig, Some(4000));
    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg.clone()));
    let svc = rig.service_at("1.0.0");
    let s = download_outcome(&rig, &svc).await;
    assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(FaultCode::PackageTooLarge)));
    // Says 6000: the whole file arrives and is short.
    rig.manifest_with("1.1.0", &sig, Some(6000));
    let svc = rig.service_at("1.0.0");
    let s = download_outcome(&rig, &svc).await;
    assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(FaultCode::SizeMismatch)));
    assert!(rig.staged().is_empty());
}

#[tokio::test]
async fn a_staged_package_changed_on_disk_is_not_installed() {
    let rig = Rig::new("swap");
    rig.publish("1.1.0", 9000);
    let svc = rig.service_at("1.0.0");
    assert_eq!(download_outcome(&rig, &svc).await.state, UpdateState::Ready);
    let staged = rig.dir.join("updates").join("VoltGet-1.1.0-setup.exe");
    let mut bytes = std::fs::read(&staged).unwrap();
    bytes[100] ^= 1;
    std::fs::write(&staged, bytes).unwrap();
    let e = svc.prepare_install().unwrap_err();
    assert_eq!(e.code, FaultCode::SignatureInvalid);
    assert_eq!(svc.status().state, UpdateState::Failed);
    assert!(rig.staged().is_empty());
}

/// A Windows sharing mode. Elsewhere the package is installed from the handle
/// it was verified through, or verified again by the installer.
#[cfg(windows)]
#[tokio::test]
async fn the_held_package_cannot_be_replaced_while_it_is_being_installed() {
    let rig = Rig::new("held");
    rig.publish("1.1.0", 9000);
    let svc = rig.service_at("1.0.0");
    assert_eq!(download_outcome(&rig, &svc).await.state, UpdateState::Ready);
    let pkg = svc.prepare_install().unwrap();
    assert!(std::fs::write(&pkg.path, b"MZ evil").is_err(), "writers are shut out");
    assert!(std::fs::remove_file(&pkg.path).is_err(), "deleters are shut out");
    assert!(std::fs::rename(&pkg.path, pkg.path.with_extension("x")).is_err(), "renames are shut out");
    assert!(std::fs::read(&pkg.path).is_ok(), "readers, like the installer, are not");
    drop(pkg);
}

// ── lifecycle ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn progress_is_reported_and_bounded() {
    let rig = Rig::new("progress");
    rig.publish("1.1.0", 3 * 1024 * 1024);
    let svc = rig.service_at("1.0.0");
    svc.check(true).await;
    let mut rx = svc.subscribe();
    svc.download();
    let mut seen = Vec::new();
    loop {
        let s = rx.borrow_and_update().clone();
        if s.state == UpdateState::Downloading {
            seen.push(s.received);
        }
        if not_busy(&s) {
            assert_eq!(s.state, UpdateState::Ready);
            break;
        }
        rx.changed().await.unwrap();
    }
    assert!(seen.len() >= 2, "{seen:?}");
    assert!(seen.len() < 400, "progress floods: {}", seen.len());
    assert!(seen.windows(2).all(|w| w[0] <= w[1]));
}

#[tokio::test]
async fn an_interrupted_download_leaves_nothing_and_can_be_retried() {
    let rig = Rig::new("interrupt");
    let pkg = rig.publish("1.1.0", 40_000);
    rig.net.answer(&asset("1.1.0"), Answer::Cut(pkg.clone(), 10_000, NetFault::Offline("reset".into())));
    let svc = rig.service_at("1.0.0");
    let s = download_outcome(&rig, &svc).await;
    assert_eq!((s.state, s.fault, s.security), (UpdateState::Failed, Some(FaultCode::Offline), false));
    assert_eq!(s.notice, Some(voltget_update::service::UpdateNotice::Failed));
    assert!(rig.staged().is_empty(), "{:?}", rig.staged());
    // Retry works once the network is back.
    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    svc.download();
    assert_eq!(settle(&svc, not_busy).await.state, UpdateState::Ready);
}

// ── resuming an interrupted download ──────────────────────────────────────

const TAG: &str = "\"pkg-v1\"";

fn part_of(rig: &Rig, v: &str) -> std::path::PathBuf {
    rig.dir.join("updates").join(format!("VoltGet-{v}-setup.exe.part"))
}

fn resumes(rig: &Rig) -> Vec<Option<u64>> {
    rig.net.resumes.lock().unwrap().clone()
}

/// A download the network cut short keeps what arrived, under the one
/// resumable name, and the next attempt asks only for the rest. The part is
/// never Ready and never installable.
#[tokio::test]
async fn an_interrupted_download_is_resumed_not_restarted() {
    let rig = Rig::new("resume-net");
    let pkg = rig.publish("1.1.0", 40_000);
    rig.net.validator(&asset("1.1.0"), TAG);
    rig.net.answer(&asset("1.1.0"), Answer::Cut(pkg.clone(), 10_000, NetFault::Offline("reset".into())));
    let svc = rig.service_at("1.0.0");
    let s = download_outcome(&rig, &svc).await;
    assert_eq!((s.state, s.fault, s.security), (UpdateState::Failed, Some(FaultCode::Offline), false));
    assert_eq!(rig.staged(), ["VoltGet-1.1.0-setup.exe.part"]);
    assert_eq!(std::fs::metadata(part_of(&rig, "1.1.0")).unwrap().len(), 10_000);
    assert!(svc.prepare_install().is_err(), "a partial package is never installable");

    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    let _ = svc.later();
    svc.download();
    assert_eq!(settle(&svc, not_busy).await.state, UpdateState::Ready);
    assert_eq!(resumes(&rig), [None, Some(10_000)], "the second attempt asked for the rest only");
    assert_eq!(rig.staged(), ["VoltGet-1.1.0-setup.exe"]);
}

/// VoltGet closed in the middle of a download: the next start resumes it
/// from what is on disk, with the version tag recorded when it began.
#[tokio::test]
async fn a_download_cut_off_by_closing_voltget_resumes_on_the_next_start() {
    let rig = Rig::new("resume-restart");
    let pkg = rig.publish("1.1.0", 30_000);
    rig.net.validator(&asset("1.1.0"), TAG);
    rig.net.answer(&asset("1.1.0"), Answer::Hang(pkg.clone(), 12_000));
    let svc = rig.service_at("1.0.0");
    svc.check(true).await;
    svc.download();
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while std::fs::metadata(part_of(&rig, "1.1.0")).map(|m| m.len()).unwrap_or(0) < 12_000 {
        assert!(std::time::Instant::now() < until, "the partial file never appeared");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    svc.shutdown().await;
    drop(svc);

    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    assert_eq!(settle(&svc, |s| s.state == UpdateState::Ready).await.state, UpdateState::Ready);
    assert_eq!(resumes(&rig), [None, Some(12_000)]);
    assert_eq!(rig.staged(), ["VoltGet-1.1.0-setup.exe"]);
}

/// A part of one package is worth nothing for another: a release published
/// again under the same version (a new signature and size) starts over.
#[tokio::test]
async fn a_republished_package_does_not_reuse_the_old_part() {
    let rig = Rig::new("resume-republished");
    let pkg = rig.publish("1.1.0", 40_000);
    rig.net.validator(&asset("1.1.0"), TAG);
    rig.net.answer(&asset("1.1.0"), Answer::Cut(pkg, 10_000, NetFault::Timeout));
    let svc = rig.service_at("1.0.0");
    assert_eq!(download_outcome(&rig, &svc).await.fault, Some(FaultCode::Timeout));
    assert!(part_of(&rig, "1.1.0").exists());

    rig.publish("1.1.0", 41_000);
    rig.net.validator(&asset("1.1.0"), TAG);
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    assert_eq!(download_outcome(&rig, &svc).await.state, UpdateState::Ready);
    assert_eq!(resumes(&rig).last(), Some(&None), "the new package was fetched whole");
}

/// The server has another version of the file now (its tag changed): the
/// resume is refused by `If-Range` and everything is sent again.
#[tokio::test]
async fn a_changed_version_tag_sends_the_whole_package_again() {
    let rig = Rig::new("resume-tag");
    let pkg = rig.publish("1.1.0", 40_000);
    rig.net.validator(&asset("1.1.0"), TAG);
    rig.net.answer(&asset("1.1.0"), Answer::Cut(pkg.clone(), 20_000, NetFault::Offline("reset".into())));
    let svc = rig.service_at("1.0.0");
    download_outcome(&rig, &svc).await;
    rig.net.validator(&asset("1.1.0"), "\"pkg-v2\"");
    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    let _ = svc.later();
    svc.download();
    assert_eq!(settle(&svc, not_busy).await.state, UpdateState::Ready);
    assert_eq!(resumes(&rig), [None, Some(20_000)], "the resume was asked for, and refused by the server");
}

/// A part changed on disk between attempts does not make a tampered
/// package out of a genuine one: the resumed file fails verification, is
/// thrown away, and the package is fetched once more from its first byte.
#[tokio::test]
async fn a_part_damaged_on_disk_is_fetched_again_not_reported_as_tampering() {
    let rig = Rig::new("resume-damaged");
    let pkg = rig.publish("1.1.0", 40_000);
    rig.net.validator(&asset("1.1.0"), TAG);
    rig.net.answer(&asset("1.1.0"), Answer::Cut(pkg.clone(), 10_000, NetFault::Offline("reset".into())));
    let svc = rig.service_at("1.0.0");
    download_outcome(&rig, &svc).await;
    let part = part_of(&rig, "1.1.0");
    let mut bytes = std::fs::read(&part).unwrap();
    bytes[5000] ^= 0xff;
    std::fs::write(&part, bytes).unwrap();

    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    let _ = svc.later();
    svc.download();
    let s = settle(&svc, not_busy).await;
    assert_eq!((s.state, s.security), (UpdateState::Ready, false));
    assert_eq!(resumes(&rig), [None, Some(10_000), None], "resumed, then fetched whole");
}

/// Resuming never excuses a bad package: one that really is tampered fails
/// the fresh copy's check too, and is reported as the failure of trust it
/// is.
#[tokio::test]
async fn a_tampered_package_is_still_rejected_after_a_resume() {
    let rig = Rig::new("resume-tampered");
    let pkg = rig.publish("1.1.0", 40_000);
    let mut evil = pkg.clone();
    evil[30_000] ^= 0x55;
    rig.net.validator(&asset("1.1.0"), TAG);
    rig.net.answer(&asset("1.1.0"), Answer::Cut(evil.clone(), 10_000, NetFault::Offline("reset".into())));
    let svc = rig.service_at("1.0.0");
    download_outcome(&rig, &svc).await;
    rig.net.answer(&asset("1.1.0"), Answer::Body(evil));
    let _ = svc.later();
    svc.download();
    let s = settle(&svc, not_busy).await;
    assert_eq!((s.state, s.fault, s.security), (UpdateState::Failed, Some(FaultCode::SignatureInvalid), true));
    assert_eq!(resumes(&rig), [None, Some(10_000), None]);
    assert!(rig.staged().is_empty(), "nothing of a rejected package is kept: {:?}", rig.staged());
}

/// A cancelled download keeps nothing to resume.
#[tokio::test]
async fn a_cancelled_download_is_not_resumed() {
    let rig = Rig::new("resume-cancel");
    let pkg = rig.publish("1.1.0", 40_000);
    rig.net.validator(&asset("1.1.0"), TAG);
    rig.net.answer(&asset("1.1.0"), Answer::Hang(pkg.clone(), 10_000));
    let svc = rig.service_at("1.0.0");
    svc.check(true).await;
    svc.download();
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while !part_of(&rig, "1.1.0").exists() {
        assert!(std::time::Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    svc.cancel_download();
    assert!(rig.staged().is_empty());
    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    svc.download();
    assert_eq!(settle(&svc, not_busy).await.state, UpdateState::Ready);
    assert_eq!(resumes(&rig), [None, None]);
}

#[tokio::test]
async fn a_full_disk_is_its_own_failure() {
    let rig = Rig::new("disk");
    rig.publish("1.1.0", 1000);
    rig.net.answer(&asset("1.1.0"), Answer::Fail(NetFault::DiskFull));
    let svc = rig.service_at("1.0.0");
    let s = download_outcome(&rig, &svc).await;
    assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(FaultCode::DiskFull)));
}

#[tokio::test]
async fn cancelling_a_download_removes_the_partial_file() {
    let rig = Rig::new("cancel");
    let pkg = rig.publish("1.1.0", 10_000);
    rig.net.answer(&asset("1.1.0"), Answer::Slow(Duration::from_secs(30), Box::new(Answer::Body(pkg))));
    let svc = rig.service_at("1.0.0");
    svc.check(true).await;
    assert_eq!(svc.download().state, UpdateState::Downloading);
    std::fs::create_dir_all(rig.dir.join("updates")).unwrap();
    std::fs::write(rig.dir.join("updates").join("VoltGet-1.1.0-setup.exe.0000000000000001.part"), b"MZ partial").unwrap();
    let s = svc.cancel_download();
    assert_eq!(s.state, UpdateState::Available);
    assert!(rig.staged().is_empty());
    assert_eq!(svc.status().state, UpdateState::Available, "the aborted task changes nothing afterwards");
}

#[tokio::test]
async fn later_hides_the_prompt_but_keeps_the_release() {
    let rig = Rig::new("later");
    rig.publish("1.1.0", 100);
    let svc = rig.service_at("1.0.0");
    svc.check(false).await;
    let s = svc.later();
    assert!(s.dismissed);
    assert_eq!(s.state, UpdateState::Available);
    // A later check finding the same version does not bring it back…
    assert!(svc.check(false).await.dismissed);
    // …a newer one does.
    rig.publish("1.2.0", 100);
    assert!(!svc.check(false).await.dismissed);
}

#[tokio::test]
async fn the_available_notice_is_sent_once_per_version_and_never_for_a_manual_check() {
    let rig = Rig::new("notice");
    rig.publish("1.1.0", 100);
    let svc = rig.service_at("1.0.0");
    let mut rx = svc.subscribe();
    svc.check(false).await;
    let first = rx.borrow_and_update().clone();
    assert_eq!(first.notice, Some(voltget_update::service::UpdateNotice::Available));
    svc.check(false).await;
    assert_eq!(rx.borrow_and_update().notice, None, "not twice for one version");
    // Across a restart too.
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    let mut rx = svc.subscribe();
    svc.check(false).await;
    assert_eq!(rx.borrow_and_update().notice, None);
    rig.publish("1.2.0", 100);
    let manual = rig.service_at("1.0.0");
    let mut rx = manual.subscribe();
    manual.check(true).await;
    assert_eq!(rx.borrow_and_update().notice, None, "the user is already looking");
}

#[tokio::test]
async fn a_restart_revalidates_the_staged_package() {
    let rig = Rig::new("restart");
    rig.publish("1.1.0", 20_000);
    let svc = rig.service_at("1.0.0");
    assert_eq!(download_outcome(&rig, &svc).await.state, UpdateState::Ready);
    drop(svc);

    // Intact: Ready again, and no network needed for it.
    let offline = ScriptedTransport::new();
    let mut cfg = ServiceConfig::new(AppVersion::parse("1.0.0").unwrap(), &rig.dir);
    cfg.source = Some(Arc::new(GitHubReleases::new("voltget", "voltget").unwrap()));
    cfg.key = Some(rig.signer.key());
    let svc = UpdateService::new(cfg, Arc::new(offline.clone()));
    svc.restore().await;
    assert_eq!(svc.status().state, UpdateState::Ready);
    assert_eq!(offline.fetches.load(std::sync::atomic::Ordering::SeqCst), 0);
    drop(svc);

    // Tampered with while VoltGet was closed: discarded, offered again.
    let staged = rig.dir.join("updates").join("VoltGet-1.1.0-setup.exe");
    let mut bytes = std::fs::read(&staged).unwrap();
    bytes[5] ^= 1;
    std::fs::write(&staged, bytes).unwrap();
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    assert_eq!(svc.status().state, UpdateState::Available);
    assert!(rig.staged().is_empty());
}

#[tokio::test]
async fn a_restart_restarts_a_download_the_user_asked_for() {
    let rig = Rig::new("resume");
    let pkg = rig.publish("1.1.0", 30_000);
    rig.net.answer(&asset("1.1.0"), Answer::Slow(Duration::from_secs(60), Box::new(Answer::Body(pkg.clone()))));
    let svc = rig.service_at("1.0.0");
    svc.check(true).await;
    svc.download();
    // The first download is under way: it has asked for the slow answer.
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while rig.net.downloads.load(std::sync::atomic::Ordering::SeqCst) < 1 {
        assert!(std::time::Instant::now() < until, "the download never started");
        tokio::task::yield_now().await;
    }
    // VoltGet closes mid-download, leaving a partial file.
    std::fs::write(rig.dir.join("updates").join("VoltGet-1.1.0-setup.exe.part"), b"MZ half").unwrap();
    svc.shutdown().await;
    drop(svc);

    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    assert_eq!(settle(&svc, |s| s.state == UpdateState::Ready).await.state, UpdateState::Ready);
    assert_eq!(rig.staged(), ["VoltGet-1.1.0-setup.exe"]);
    assert_eq!(rig.net.downloads.load(std::sync::atomic::Ordering::SeqCst), 2, "the first run's, cut off, and this one");
}

#[tokio::test]
async fn recovery_never_overrides_what_the_user_already_did() {
    let rig = Rig::new("race");
    rig.publish("1.1.0", 20_000);
    let svc = rig.service_at("1.0.0");
    assert_eq!(download_outcome(&rig, &svc).await.state, UpdateState::Ready);
    drop(svc);
    // Next start: the user checks before the delayed recovery runs.
    let svc = rig.service_at("1.0.0");
    rig.publish("1.2.0", 30_000);
    assert_eq!(svc.check(true).await.state, UpdateState::Available);
    let downloads = rig.net.downloads.load(std::sync::atomic::Ordering::SeqCst);
    svc.restore().await;
    let s = svc.status();
    assert_eq!((s.state, s.release.map(|r| r.version)), (UpdateState::Available, Some("1.2.0".into())));
    assert_eq!(rig.net.downloads.load(std::sync::atomic::Ordering::SeqCst), downloads, "no second download");
}

#[tokio::test]
async fn a_restart_during_a_check_just_forgets_it() {
    let rig = Rig::new("checkcrash");
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    assert_eq!(svc.status().state, UpdateState::Idle);
}

#[tokio::test]
async fn after_the_installer_runs_the_new_version_knows_it_was_updated() {
    let rig = Rig::new("installed");
    rig.publish("1.1.0", 5000);
    let svc = rig.service_at("1.0.0");
    assert_eq!(download_outcome(&rig, &svc).await.state, UpdateState::Ready);
    let pkg = svc.prepare_install().unwrap();
    drop(pkg);
    drop(svc);

    // The installer replaced the app: this is 1.1.0 starting.
    let svc = rig.service_at("1.1.0");
    svc.restore().await;
    let s = svc.status();
    assert!(s.just_updated);
    assert!(s.release.is_none());
    assert!(rig.staged().is_empty(), "the installed package is cleaned up");
}

#[tokio::test]
async fn an_installer_that_did_not_take_is_offered_again() {
    let rig = Rig::new("notinstalled");
    rig.publish("1.1.0", 5000);
    let svc = rig.service_at("1.0.0");
    assert_eq!(download_outcome(&rig, &svc).await.state, UpdateState::Ready);
    drop(svc.prepare_install().unwrap());
    drop(svc);

    // Still 1.0.0: the installer was cancelled or failed.
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    let s = svc.status();
    assert_eq!((s.state, s.fault), (UpdateState::Ready, Some(FaultCode::InstallFailed)));
    assert!(!s.just_updated);
}

#[tokio::test]
async fn an_installer_that_cannot_start_leaves_the_update_ready() {
    let rig = Rig::new("nostart");
    rig.publish("1.1.0", 5000);
    let svc = rig.service_at("1.0.0");
    assert_eq!(download_outcome(&rig, &svc).await.state, UpdateState::Ready);
    drop(svc.prepare_install().unwrap());
    svc.install_failed("access denied");
    let s = svc.status();
    assert_eq!((s.state, s.fault), (UpdateState::Ready, Some(FaultCode::InstallFailed)));
    assert!(svc.prepare_install().is_ok(), "and can be tried again");
}

#[tokio::test]
async fn waiting_for_idle_is_only_for_a_ready_update() {
    let rig = Rig::new("idle");
    rig.publish("1.1.0", 5000);
    let svc = rig.service_at("1.0.0");
    svc.check(true).await;
    assert!(!svc.set_waiting_for_idle(true).waiting_for_idle);
    svc.download();
    settle(&svc, not_busy).await;
    assert!(svc.set_waiting_for_idle(true).waiting_for_idle);
    assert!(!svc.later().waiting_for_idle);
}

#[tokio::test]
async fn stale_staging_files_are_swept_on_start() {
    let rig = Rig::new("sweep");
    let dir = rig.dir.join("updates");
    std::fs::create_dir_all(&dir).unwrap();
    for n in ["VoltGet-0.5.0-setup.exe", "VoltGet-0.6.0-setup.exe.part", "keep-me.txt"] {
        std::fs::write(dir.join(n), b"MZ").unwrap();
    }
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    assert_eq!(rig.staged(), ["keep-me.txt"]);
}

#[tokio::test]
async fn a_corrupt_state_file_is_ignored_not_trusted() {
    let rig = Rig::new("corrupt");
    std::fs::create_dir_all(&rig.dir).unwrap();
    std::fs::write(rig.dir.join("updater.json"), b"{\"available\": {\"version\": \"9.9.9\", \"url\": \"file:///C:/x.exe\"").unwrap();
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    assert_eq!(svc.status().state, UpdateState::Idle);
    // A well-formed record whose URL no longer passes today's rules.
    std::fs::write(
        rig.dir.join("updater.json"),
        serde_json::json!({ "available": {
            "version": "9.9.9", "published": null, "notes": "", "url": "https://evil.example/x.exe", "signature": "c2ln", "size": 1, "sha256": "0".repeat(64), "serial": 1
        }})
        .to_string(),
    )
    .unwrap();
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    assert!(svc.status().release.is_none());
}

// ── the fallback ───────────────────────────────────────────────────────────

const SITE: &str = "https://get.example.com";
const SITE_MANIFEST: &str = "https://get.example.com/updates/stable/windows-x86_64.json";

fn mirrored(v: &str) -> String {
    format!("{SITE}/downloads/v{v}/{}", package_name(v))
}

impl Rig {
    fn config(&self, current: &str) -> ServiceConfig {
        let mut cfg = ServiceConfig::new(AppVersion::parse(current).unwrap(), &self.dir);
        cfg.source = Some(Arc::new(GitHubReleases::new("voltget", "voltget").unwrap()));
        cfg.mirror = Some(Arc::new(DistributionSite::new(SITE).unwrap()));
        cfg.key = Some(self.signer.key());
        cfg
    }

    fn start(&self, cfg: ServiceConfig) -> Arc<UpdateService> {
        UpdateService::new(cfg, Arc::new(self.net.clone()))
    }

    /// The same manifest and package in both places.
    fn publish_both(&self, v: &str, len: usize) -> Vec<u8> {
        let pkg = fake_installer(len);
        let sig = self.signer.sign_release(&pkg, v);
        let m = self.signer.manifest(&ManifestSpec { version: v, url: &asset(v), mirror_url: Some(&mirrored(v)), signature: &sig, package: &pkg, ..Default::default() });
        for (manifest, package) in [(MANIFEST, asset(v)), (SITE_MANIFEST, mirrored(v))] {
            self.net.answer(manifest, Answer::Body(m.clone()));
            self.net.answer(&package, Answer::Body(pkg.clone()));
        }
        pkg
    }

    fn requests(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering::SeqCst;
        (self.net.fetches.load(SeqCst), self.net.downloads.load(SeqCst))
    }
}

#[tokio::test]
async fn the_fallback_is_asked_only_when_the_source_is_unavailable() {
    for fault in [NetFault::Offline("x".into()), NetFault::Timeout, NetFault::Status(503), NetFault::Status(429), NetFault::Status(404)] {
        let rig = Rig::new("mirror");
        rig.publish_both("1.1.0", 5000);
        rig.net.answer(MANIFEST, Answer::Fail(fault.clone()));
        rig.net.answer(&asset("1.1.0"), Answer::Fail(fault.clone()));
        let svc = rig.start(rig.config("1.0.0"));
        assert_eq!(svc.check(true).await.state, UpdateState::Available, "{fault}");
        svc.download();
        assert_eq!(settle(&svc, not_busy).await.state, UpdateState::Ready, "{fault}");
        assert_eq!(rig.requests(), (2, 2));
    }
    // Reachable: the fallback is left alone.
    let rig = Rig::new("primary");
    rig.publish_both("1.1.0", 5000);
    let svc = rig.start(rig.config("1.0.0"));
    assert_eq!(download_outcome(&rig, &svc).await.state, UpdateState::Ready);
    assert_eq!(rig.requests(), (1, 1));
}

#[tokio::test]
async fn a_failure_of_trust_never_moves_on_to_the_fallback() {
    // The manifest was changed on the source; the fallback's is genuine.
    let rig = Rig::new("trust-manifest");
    rig.publish_both("1.1.0", 5000);
    let forged = TestSigner::generate().manifest(&ManifestSpec { url: &asset("1.1.0"), signature: "c2ln", ..Default::default() });
    rig.net.answer(MANIFEST, Answer::Body(forged));
    let svc = rig.start(rig.config("1.0.0"));
    let s = svc.check(true).await;
    assert_eq!((s.state, s.fault, s.security), (UpdateState::Failed, Some(FaultCode::SignatureInvalid), true));
    assert_eq!(rig.requests(), (1, 0));
    // The package was.
    let rig = Rig::new("trust-package");
    let mut pkg = rig.publish_both("1.1.0", 5000);
    pkg[77] ^= 1;
    rig.net.answer(&asset("1.1.0"), Answer::Body(pkg));
    let svc = rig.start(rig.config("1.0.0"));
    let s = download_outcome(&rig, &svc).await;
    assert_eq!((s.fault, s.security), (Some(FaultCode::SignatureInvalid), true));
    assert_eq!(rig.requests(), (1, 1));
    assert!(rig.staged().is_empty());
}

#[tokio::test]
async fn a_download_cut_off_at_both_addresses_goes_on_where_it_was_begun() {
    let rig = Rig::new("mirror-resume");
    let pkg = rig.publish_both("1.1.0", 40_000);
    let gone = || Answer::Fail(NetFault::Offline("gone".into()));
    rig.net.validator(&mirrored("1.1.0"), "\"m1\"");
    rig.net.answer(&asset("1.1.0"), gone());
    rig.net.answer(&mirrored("1.1.0"), Answer::Cut(pkg.clone(), 10_000, NetFault::Timeout));
    let svc = rig.start(rig.config("1.0.0"));
    assert_eq!(download_outcome(&rig, &svc).await.fault, Some(FaultCode::Timeout));
    // No connection at all: what arrived is not lost.
    rig.net.answer(&mirrored("1.1.0"), gone());
    svc.download();
    assert_eq!(settle(&svc, not_busy).await.fault, Some(FaultCode::Offline));
    // Back: the fallback is asked first, for the rest.
    rig.net.answer(&mirrored("1.1.0"), Answer::Body(pkg));
    svc.download();
    assert_eq!(settle(&svc, not_busy).await.state, UpdateState::Ready);
    assert_eq!(resumes(&rig), [None, None, Some(10_000), None, Some(10_000)]);
}

// ── what a manifest cannot do ──────────────────────────────────────────────

#[tokio::test]
async fn an_older_manifest_served_again_is_refused() {
    let rig = Rig::new("stale");
    rig.publish("1.1.0", 1000);
    let old = rig.signer.manifest(&ManifestSpec { version: "1.2.0", url: &asset("1.2.0"), signature: "c2ln", serial: Some(0), ..Default::default() });
    let svc = rig.service_at("1.0.0");
    assert_eq!(svc.check(true).await.state, UpdateState::Available);
    rig.net.answer(MANIFEST, Answer::Body(old));
    // Also after a restart.
    let svc = rig.service_at("1.0.0");
    let s = svc.check(true).await;
    assert_eq!((s.state, s.fault, s.security), (UpdateState::Failed, Some(FaultCode::StaleManifest), false));
}

#[tokio::test]
async fn a_package_that_is_not_the_described_one_is_refused() {
    let rig = Rig::new("sha");
    // Genuinely signed for this version, but another file of the same size.
    let other = fake_installer(3000);
    let mut described = other.clone();
    described[9] ^= 1;
    let sig = rig.signer.sign_release(&other, "1.1.0");
    rig.net.answer(MANIFEST, Answer::Body(rig.signer.manifest(&ManifestSpec { url: &asset("1.1.0"), signature: &sig, package: &described, ..Default::default() })));
    rig.net.answer(&asset("1.1.0"), Answer::Body(other));
    assert_rejected(&rig, FaultCode::HashMismatch).await;
}

#[tokio::test]
async fn another_platforms_manifest_or_package_is_never_offered() {
    let rig = Rig::new("platform");
    for target in [Target::LINUX_X64_DEB, Target::ANDROID_ARM64] {
        rig.net.answer(MANIFEST, Answer::Body(rig.signer.manifest(&ManifestSpec { target, url: &asset("1.1.0"), signature: "c2ln", ..Default::default() })));
        let s = rig.service_at("1.0.0").check(true).await;
        assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(FaultCode::NoWindowsAsset)));
    }
}

#[tokio::test]
async fn android_goes_by_the_version_code() {
    let target = Target::ANDROID_ARM64;
    let at = "https://github.com/voltget/voltget/releases/download/updates/android-aarch64.json";
    let url = "https://github.com/voltget/voltget/releases/download/v1/VoltGet.apk";
    for (version, code, offered) in [("1.0.0", 8, true), ("1.0.0", 7, false), ("1.1.0", 7, false), ("0.9.0", 9, false), ("1.1.0", 8, true)] {
        let rig = Rig::new("android");
        let pkg = b"PK\x03\x04 an app".to_vec();
        let sig = rig.signer.sign_with_comment(&pkg, &format!("version:{version}"));
        rig.net.answer(at, Answer::Body(rig.signer.manifest(&ManifestSpec { target, version, url, signature: &sig, package: &pkg, build_number: Some(code), ..Default::default() })));
        rig.net.answer(url, Answer::Body(pkg));
        let mut cfg = rig.config("1.0.0");
        (cfg.target, cfg.current_build) = (target, Some(7));
        let svc = rig.start(cfg);
        let want = if offered { UpdateState::Available } else { UpdateState::UpToDate };
        assert_eq!(svc.check(true).await.state, want, "{version} ({code})");
        if offered {
            svc.download();
            assert_eq!(settle(&svc, not_busy).await.state, UpdateState::Ready);
            drop(svc.prepare_install().unwrap());
            for (now, took) in [(7, false), (code, true)] {
                let mut cfg = rig.config(version);
                (cfg.target, cfg.current_build) = (target, Some(now));
                let svc = rig.start(cfg);
                let kept = std::fs::read(rig.dir.join("updater.json")).unwrap();
                svc.restore().await;
                assert_eq!(svc.status().just_updated, took, "{version} ({code}), running {now}");
                std::fs::write(rig.dir.join("updater.json"), kept).unwrap();
            }
        }
    }
}

// ── the user's choice ──────────────────────────────────────────────────────

#[tokio::test]
async fn each_choice_does_what_it_says_and_no_more() {
    for (mode, unattended, state, waiting) in [
        (UpdateMode::Notify, true, UpdateState::Available, false),
        (UpdateMode::Download, true, UpdateState::Ready, false),
        (UpdateMode::Automatic, true, UpdateState::Ready, true),
        (UpdateMode::Automatic, false, UpdateState::Ready, false),
    ] {
        let rig = Rig::new("mode");
        rig.publish("1.1.0", 5000);
        let mut cfg = rig.config("1.0.0");
        cfg.unattended_install = unattended;
        let svc = rig.start(cfg);
        assert_eq!(svc.status().mode, UpdateMode::Notify, "the default");
        svc.set_mode(mode);
        svc.check(false).await;
        let s = settle(&svc, not_busy).await;
        assert_eq!((s.state, s.waiting_for_idle), (state, waiting), "{mode:?}");
        // The user's own check never starts a download by itself.
        let rig2 = Rig::new("mode-manual");
        rig2.publish("1.1.0", 5000);
        let svc = rig2.start(rig2.config("1.0.0"));
        svc.set_mode(mode);
        assert_eq!(svc.check(true).await.state, UpdateState::Available, "{mode:?}");
        // Kept across a restart.
        assert_eq!(rig2.start(rig2.config("1.0.0")).status().mode, mode);
    }
    let rig = Rig::new("mode-off");
    let svc = rig.start(rig.config("1.0.0"));
    svc.set_mode(UpdateMode::Manual);
    assert!(svc.next_check_in().is_none() && !svc.status().auto_check);
}

#[tokio::test]
async fn nothing_is_fetched_unasked_where_it_costs_money() {
    let rig = Rig::new("metered");
    rig.publish("1.1.0", 5000);
    rig.net.metered.store(true, std::sync::atomic::Ordering::SeqCst);
    let svc = rig.service_at("1.0.0");
    svc.set_mode(UpdateMode::Automatic);
    let mut rx = svc.subscribe();
    svc.check(false).await;
    let s = rx.borrow_and_update().clone();
    assert_eq!((s.state, s.notice), (UpdateState::Available, Some(UpdateNotice::Available)), "said instead");
    // The user's own press goes through.
    svc.download();
    assert_eq!(settle(&svc, not_busy).await.state, UpdateState::Ready);
}

#[tokio::test]
async fn an_older_settings_file_keeps_its_choice() {
    for (old, mode) in [("{\"auto_check\": false}", UpdateMode::Manual), ("{\"auto_check\": true}", UpdateMode::Notify), ("{}", UpdateMode::Notify)] {
        let rig = Rig::new("mode-old");
        std::fs::create_dir_all(&rig.dir).unwrap();
        std::fs::write(rig.dir.join("updater.json"), old).unwrap();
        assert_eq!(rig.service_at("1.0.0").status().mode, mode);
    }
}

#[tokio::test]
async fn an_installer_that_failed_is_not_started_again_by_itself() {
    let rig = Rig::new("mode-loop");
    rig.publish("1.1.0", 5000);
    let svc = rig.service_at("1.0.0");
    svc.set_mode(UpdateMode::Automatic);
    svc.check(false).await;
    assert!(settle(&svc, not_busy).await.waiting_for_idle);
    drop(svc.prepare_install().unwrap());
    let svc = rig.service_at("1.0.0");
    svc.restore().await;
    let s = svc.status();
    assert_eq!((s.state, s.fault, s.waiting_for_idle), (UpdateState::Ready, Some(FaultCode::InstallFailed), false));
}

#[tokio::test]
async fn remind_me_later_reminds_later() {
    let rig = Rig::new("remind");
    rig.publish("1.1.0", 100);
    let svc = rig.service_at("1.0.0");
    svc.check(false).await;
    svc.later();
    let mut rx = svc.subscribe();
    svc.check(false).await;
    assert_eq!(rx.borrow_and_update().notice, None, "not yet");
    let file = rig.dir.join("updater.json");
    let mut j: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert!(j["remind_unix"].is_u64());
    j["remind_unix"] = 1.into();
    std::fs::write(&file, j.to_string()).unwrap();
    let svc = rig.service_at("1.0.0");
    let mut rx = svc.subscribe();
    svc.check(false).await;
    let s = rx.borrow_and_update().clone();
    assert_eq!((s.notice, s.dismissed), (Some(voltget_update::service::UpdateNotice::Available), false));
}
