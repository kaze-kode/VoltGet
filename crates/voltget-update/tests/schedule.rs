// SPDX-License-Identifier: AGPL-3.0-only
//! Automatic checks over days of simulated time: when they happen, that
//! nothing polls, and that a busy updater does not spin.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use voltget_update::testing::{fake_installer, package_name, Answer, ManifestSpec, ScriptedTransport, TestSigner};
use voltget_update::{AppVersion, GitHubReleases, NetFault, ServiceConfig, UpdateService, UpdateState};

const MANIFEST: &str = "https://github.com/voltget/voltget/releases/download/updates/windows-x86_64.json";
const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(24 * 3600);

struct Rig {
    dir: std::path::PathBuf,
    net: ScriptedTransport,
    svc: Arc<UpdateService>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn rig(name: &str, current: &str) -> Rig {
    let dir = std::env::temp_dir().join(format!("voltget-update-sched-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let net = ScriptedTransport::new();
    let signer = TestSigner::generate();
    let pkg = fake_installer(1000);
    let sig = signer.sign_release(&pkg, "1.0.0");
    let url = format!("https://github.com/voltget/voltget/releases/download/v1.0.0/{}", package_name("1.0.0"));
    net.answer(MANIFEST, Answer::Body(signer.manifest(&ManifestSpec { version: "1.0.0", url: &url, signature: &sig, package: &pkg, ..Default::default() })));
    net.answer(&url, Answer::Body(pkg));
    let mut cfg = ServiceConfig::new(AppVersion::parse(current).unwrap(), &dir);
    cfg.source = Some(Arc::new(GitHubReleases::new("voltget", "voltget").unwrap()));
    cfg.key = Some(signer.key());
    let svc = UpdateService::new(cfg, Arc::new(net.clone()));
    Rig { dir, net, svc }
}

fn checks(r: &Rig) -> usize {
    r.net.fetches.load(Ordering::SeqCst)
}

/// Let simulated time pass, with the schedule running.
async fn pass(d: Duration) {
    tokio::time::sleep(d).await;
}

#[tokio::test(start_paused = true)]
async fn the_first_check_waits_for_start_up_then_one_a_day() {
    let r = rig("daily", "1.0.0");
    tokio::spawn(r.svc.clone().run_schedule(Duration::from_secs(60), HOUR));
    pass(Duration::from_secs(59)).await;
    assert_eq!(checks(&r), 0, "start-up is left alone");
    pass(Duration::from_secs(2)).await;
    assert_eq!(checks(&r), 1);
    assert_eq!(r.svc.status().state, UpdateState::UpToDate);
    pass(DAY - HOUR).await;
    assert_eq!(checks(&r), 1, "not again within the day");
    pass(2 * HOUR).await;
    assert_eq!(checks(&r), 2);
    pass(7 * DAY).await;
    assert_eq!(checks(&r), 9, "one a day for a week, no more");
}

#[tokio::test(start_paused = true)]
async fn a_failed_automatic_check_backs_off_for_hours() {
    let r = rig("backoff", "1.0.0");
    r.net.answer(MANIFEST, Answer::Fail(NetFault::Offline("down".into())));
    tokio::spawn(r.svc.clone().run_schedule(Duration::ZERO, HOUR));
    pass(Duration::from_secs(1)).await;
    assert_eq!(checks(&r), 1);
    pass(5 * HOUR).await;
    assert_eq!(checks(&r), 1, "no hammering a server that is down");
    pass(2 * HOUR).await;
    assert_eq!(checks(&r), 2);
    assert_eq!(r.svc.status().state, UpdateState::Idle, "a background failure is not shown");
}

#[tokio::test(start_paused = true)]
async fn turned_off_means_no_checks_and_turning_on_wakes_it() {
    let r = rig("off", "1.0.0");
    r.svc.set_auto_check(false);
    tokio::spawn(r.svc.clone().run_schedule(Duration::ZERO, HOUR));
    pass(30 * DAY).await;
    assert_eq!(checks(&r), 0);
    r.svc.set_auto_check(true);
    pass(Duration::from_secs(1)).await;
    assert_eq!(checks(&r), 1, "enabling is acted on without waiting out an old delay");
}

#[tokio::test(start_paused = true)]
async fn a_ready_update_does_not_make_the_schedule_spin() {
    let r = rig("busy", "0.9.0");
    assert_eq!(r.svc.check(true).await.state, UpdateState::Available);
    r.svc.download();
    let mut rx = r.svc.subscribe();
    while rx.borrow_and_update().state != UpdateState::Ready {
        rx.changed().await.unwrap();
    }
    let before = checks(&r);
    // The next automatic check falls due while the update waits to be
    // installed. The service declines it; the schedule must not retry in
    // a tight loop.
    tokio::spawn(r.svc.clone().run_schedule(Duration::ZERO, HOUR));
    pass(3 * DAY).await;
    assert_eq!(checks(&r), before, "a Ready update is not re-checked");
    assert_eq!(r.svc.status().state, UpdateState::Ready);
}

#[tokio::test(start_paused = true)]
async fn every_start_checks_once_even_within_the_day() {
    let r = rig("start", "1.0.0");
    r.svc.check(true).await;
    tokio::spawn(r.svc.clone().run_schedule(Duration::from_secs(60), HOUR));
    pass(Duration::from_secs(61)).await;
    assert_eq!(checks(&r), 2);
    pass(DAY - HOUR).await;
    assert_eq!(checks(&r), 2);
}
