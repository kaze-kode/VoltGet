// SPDX-License-Identifier: AGPL-3.0-only
//! Smart Queue Policy: every download that waits says why, and what it
//! waits for, through the public Core API.
//!
//! Precedence (what a row shows when several apply): the user's decision
//! (a held download) first; then a login; the network; a used-up quota; a
//! stopped queue — "scheduled" when the schedule will start it; a retry's
//! time; and last the queue's and VoltGet's own limits. Each is a wait in
//! Queued, never Failed.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Timelike;
use voltget_app_api::schedule::{ScheduleAction, ScheduleRuleInput};
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadHold, DownloadId, DownloadState, DownloadSummary, InterfaceSource,
    VoltGetCore, WaitReason,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(971),
        ipv6_if_index: 971,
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
    let d = std::env::temp_dir().join(format!("voltget-smartq-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    VoltGetCore::start(cfg).await.unwrap()
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, pred: impl Fn(&DownloadSummary) -> bool) -> DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if pred(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {:?}", s.state, s.waiting);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_stopped_queue_the_schedule_will_start_says_when() {
    let dir = scratch("scheduled");
    let core = start(&dir.0).await;
    let night = core.create_queue("Night", 2).await.unwrap();
    core.stop_queue(night).await.unwrap();
    let mut req = CreateDownloadRequest::new("http://127.0.0.1:9/never.bin", "");
    req.queue = Some(night);
    let id = core.create_download(req).await.unwrap();
    let s = until(&core, id, "wait for its queue", |s| s.waiting == Some(WaitReason::QueueStopped)).await;
    assert_eq!(s.waiting_until_unix_ms, None, "nothing will start it");

    // A start at a set time, two hours from now: the row says when.
    let at = chrono::Local::now() + chrono::Duration::hours(2);
    let minute = (at.hour() * 60 + at.minute()) as u16;
    core.add_schedule_rule(ScheduleRuleInput { queue: night, action: ScheduleAction::StartQueue, days: [true; 7], minute, enabled: true, date: None })
        .await
        .unwrap();
    // The dispatcher reconsiders on any change; poke it by asking for a start.
    core.start_download(id).await.unwrap();
    let s = until(&core, id, "say the schedule starts it", |s| s.waiting == Some(WaitReason::Scheduled)).await;
    assert_eq!(s.state, DownloadState::Queued);
    let until_s = s.waiting_until_unix_ms.expect("when") / 1000;
    let want = at.timestamp() - i64::from(at.second());
    assert!((until_s as i64 - want).abs() <= 60, "starts at {until_s}, rule at {want}");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_held_download_waits_for_the_user() {
    let dir = scratch("held");
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new("http://example.invalid/file.bin", "");
    req.hold = Some(DownloadHold::InsecureConnection);
    let id = core.create_download(req).await.unwrap();
    let s = core.get_download(id).await.unwrap().summary;
    assert_eq!(s.state, DownloadState::Queued);
    assert_eq!(s.waiting, Some(WaitReason::User), "held for a decision only the user can make");
    core.shutdown().await.unwrap();
}
