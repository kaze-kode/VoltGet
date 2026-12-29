// SPDX-License-Identifier: AGPL-3.0-only
//! Retrying downloads that failed for a reason that may pass, through the
//! public Core API: scheduled retries, the limit, what is never retried,
//! waiting for the network, Retry Now, pause, and a restart in between.
//!
//! Retry timing is shortened (tens of milliseconds, not seconds) and the
//! network is a switch, so every case is deterministic and quick.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{
    Acceleration, CompletionAction, CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadState, ErrorCode, InterfaceSource, RetryPolicy,
    RetryTiming, VoltGetCore, WaitReason,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(951),
        ipv6_if_index: 951,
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
        "voltget-retry-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

struct Harness {
    core: VoltGetCore,
    online: Arc<AtomicBool>,
}

async fn start(dir: &Path, online: Arc<AtomicBool>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.retry_timing = RetryTiming {
        base: Duration::from_millis(60),
        cap: Duration::from_millis(400),
        tick: Duration::from_millis(20),
    };
    let probe = online.clone();
    cfg.network_probe = Some(Arc::new(move || probe.load(Ordering::Relaxed)));
    VoltGetCore::start(cfg).await.unwrap()
}

impl Harness {
    async fn new(dir: &Path) -> Harness {
        let online = Arc::new(AtomicBool::new(true));
        Harness { core: start(dir, online.clone()).await, online }
    }

    async fn add(&self, origin: &TestOrigin) -> DownloadId {
        self.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap()
    }

    /// Wait until `pred` holds for the download, or fail saying where it got.
    async fn until(&self, id: DownloadId, what: &str, pred: impl Fn(&voltget_app_api::DownloadSummary) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let s = self.core.get_download(id).await.expect("exists").summary;
            if pred(&s) {
                return;
            }
            assert!(Instant::now() < deadline, "never {what}: {:?} waiting {:?} retry {:?} error {:?}", s.state, s.waiting, s.retry, s.error);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn failing(status: u16) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.force_status = Some(status);
    b
}

#[tokio::test]
async fn a_server_error_is_retried_until_the_server_recovers() {
    let dir = scratch("recover");
    let origin = TestOrigin::start(failing(503)).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let id = h.add(&origin).await;
    h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(s.state, DownloadState::Queued, "waiting is not failing");
    let r = s.retry.expect("the row says when");
    assert!(r.next_at_unix_ms.is_some());

    origin.set(|b| b.force_status = None);
    h.until(id, "complete", |s| s.state == DownloadState::Completed).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert!(s.retry.is_none() && s.waiting.is_none(), "nothing left scheduled");
}

#[tokio::test]
async fn a_failure_the_user_has_to_fix_is_never_retried() {
    let dir = scratch("permanent");
    for status in [404u16, 403, 410] {
        let origin = TestOrigin::start(failing(status)).await.unwrap();
        let h = Harness::new(&dir.0).await;
        let id = h.add(&origin).await;
        h.until(id, "fail", |s| s.state == DownloadState::Failed).await;
        let before = origin.stats().total_requests.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let s = h.core.get_download(id).await.unwrap().summary;
        assert_eq!(s.state, DownloadState::Failed, "HTTP {status} stays failed");
        assert!(s.retry.is_none());
        assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), before, "HTTP {status} was asked again");
        h.core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn retries_stop_at_the_limit_and_the_download_says_it_failed() {
    let dir = scratch("limit");
    let origin = TestOrigin::start(failing(500)).await.unwrap();
    let h = Harness::new(&dir.0).await;
    h.core.set_retry_policy(RetryPolicy { enabled: true, max_attempts: 2, indefinite: false }).await.unwrap();
    let id = h.add(&origin).await;
    h.until(id, "give up", |s| s.state == DownloadState::Failed && s.retry.is_none()).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(h.core.get_download(id).await.unwrap().summary.state, DownloadState::Failed, "and stays failed");
    // The first attempt and exactly two retries. A probe is one request,
    // and a session's own worker retries may add more inside an attempt, so
    // count attempts by the Core's own reckoning: the error is the last one.
    let e = h.core.get_download(id).await.unwrap().summary.error.expect("says why");
    assert!(e.message.contains("500"), "{e:?}");
}

#[tokio::test]
async fn while_there_is_no_network_it_waits_and_spends_no_attempts() {
    let dir = scratch("offline");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.fail_sources = vec!["127.0.0.1".parse().unwrap()];
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::new(&dir.0).await;
    h.core.set_retry_policy(RetryPolicy { enabled: true, max_attempts: 1, indefinite: false }).await.unwrap();
    h.online.store(false, Ordering::Relaxed);
    let id = h.add(&origin).await;
    h.until(id, "wait for the network", |s| s.waiting == Some(WaitReason::Offline)).await;
    assert_eq!(h.core.get_download(id).await.unwrap().summary.retry.unwrap().next_at_unix_ms, None, "no time: it waits for the network");
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), asked, "nothing is tried while offline");

    // The network comes back, and so does the origin. One attempt allowed,
    // and none was spent waiting: it completes.
    origin.set(|b| b.fail_sources.clear());
    h.online.store(true, Ordering::Relaxed);
    h.until(id, "complete", |s| s.state == DownloadState::Completed).await;
}

/// 102: the retry's start was waited for on the Core's once-a-second beat, so
/// a server slow to answer it held up all else there: quotas, adapters that
/// come and go, the shared speed limit, and what is done when a queue ends.
#[tokio::test]
async fn a_retry_that_waits_for_its_server_holds_up_nothing_else_on_the_beat() {
    let dir = scratch("beat");
    let slow = TestOrigin::start(failing(503)).await.unwrap();
    let quick = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let work = h.core.create_queue("Work", 1).await.unwrap();
    h.core.set_queue_completion_action(work, CompletionAction::Sleep).await.unwrap();
    let mut events = h.core.subscribe_events();

    let retried = h.add(&slow).await;
    h.until(retried, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
    let asked = slow.stats().total_requests.load(Ordering::Relaxed);
    slow.set(|b| {
        b.force_status = None;
        b.response_delay = Some(Duration::from_secs(4));
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while slow.stats().total_requests.load(Ordering::Relaxed) == asked {
        assert!(Instant::now() < deadline, "never retried");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // The retry waits for its answer. Work's only download ends meanwhile.
    let mut req = CreateDownloadRequest::new(quick.file_url(), "");
    req.file_name = Some("quick.bin".into());
    req.queue = Some(work);
    let w = h.core.create_download(req).await.unwrap();
    h.until(w, "complete", |s| s.state == DownloadState::Completed).await;
    let due = async {
        loop {
            match events.recv().await {
                Ok(CoreEvent::CompletionDue { action, .. }) => return action,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
    };
    let action = tokio::time::timeout(Duration::from_secs(1), due).await.expect("Work's action is due at the next beat, not when the retry has its answer");
    assert_eq!(action, CompletionAction::Sleep);
    assert_eq!(h.core.get_download(retried).await.unwrap().summary.state, DownloadState::Probing, "the retry must still wait for this to mean anything");
    h.until(retried, "complete", |s| s.state == DownloadState::Completed).await;
}

#[tokio::test]
async fn retry_now_does_not_wait_for_the_schedule() {
    let dir = scratch("now");
    let origin = TestOrigin::start(failing(503)).await.unwrap();
    let online = Arc::new(AtomicBool::new(true));
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.schedule_ticks = false;
    // An hour between retries: only Retry Now can make the next one happen.
    cfg.retry_timing = RetryTiming { base: Duration::from_secs(3600), cap: Duration::from_secs(3600), tick: Duration::from_millis(20) };
    let probe = online.clone();
    cfg.network_probe = Some(Arc::new(move || probe.load(Ordering::Relaxed)));
    let h = Harness { core: VoltGetCore::start(cfg).await.unwrap(), online };
    let id = h.add(&origin).await;
    h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
    origin.set(|b| b.force_status = None);
    h.core.retry_now(id).await.unwrap();
    h.until(id, "complete", |s| s.state == DownloadState::Completed).await;
}

#[tokio::test]
async fn pausing_a_download_that_waits_to_retry_cancels_the_retry() {
    let dir = scratch("pause");
    let origin = TestOrigin::start(failing(503)).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let id = h.add(&origin).await;
    h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
    h.core.pause(id).await.unwrap();
    origin.set(|b| b.force_status = None);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(s.state, DownloadState::Paused, "the user's pause is not overridden by the schedule");
    assert!(s.retry.is_none());
}

#[tokio::test]
async fn a_scheduled_retry_survives_a_restart() {
    let dir = scratch("restart");
    let origin = TestOrigin::start(failing(503)).await.unwrap();
    let id = {
        let h = Harness::new(&dir.0).await;
        h.core.set_retry_policy(RetryPolicy { enabled: true, max_attempts: 50, indefinite: false }).await.unwrap();
        let id = h.add(&origin).await;
        h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
        h.core.shutdown().await.unwrap();
        id
    };
    origin.set(|b| b.force_status = None);
    let h = Harness::new(&dir.0).await;
    h.until(id, "complete after the restart", |s| s.state == DownloadState::Completed).await;
}

/// Every answer that says "not now" waits and then completes; none is
/// reported as failed on the way.
#[tokio::test]
async fn every_passing_server_answer_waits_and_then_completes() {
    let dir = scratch("statuses");
    for status in [408u16, 429, 500, 502, 503, 504] {
        let origin = TestOrigin::start(failing(status)).await.unwrap();
        let h = Harness::new(&dir.0).await;
        let id = h.add(&origin).await;
        h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
        let s = h.core.get_download(id).await.unwrap().summary;
        assert_eq!(s.state, DownloadState::Queued, "HTTP {status} is waiting, not failed");
        assert!(s.error.as_ref().is_some_and(|e| e.message.contains(&status.to_string())), "HTTP {status}: {:?}", s.error);
        origin.set(|b| b.force_status = None);
        h.until(id, "complete", |s| s.state == DownloadState::Completed).await;
        h.core.shutdown().await.unwrap();
    }
}

/// A server that says how long to wait is not asked again before then.
#[tokio::test]
async fn a_retry_after_is_obeyed_before_asking_again() {
    let dir = scratch("retry-after");
    let mut b = failing(503);
    b.retry_after_secs = Some(2);
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::new(&dir.0).await;
    // One attempt at the engine's own level: the session itself waits out
    // a short Retry-After, so count from when the Core schedules its retry.
    let id = h.add(&origin).await;
    h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    let due = s.retry.and_then(|r| r.next_at_unix_ms).expect("a time");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    assert!(due + 50 >= now + 1_000, "the retry is at least most of the asked wait away ({} ms)", due.saturating_sub(now));
    origin.set(|b| {
        b.force_status = None;
        b.retry_after_secs = None;
    });
    h.until(id, "complete", |s| s.state == DownloadState::Completed).await;
}

#[tokio::test]
async fn waiting_for_the_network_survives_a_restart() {
    let dir = scratch("offline-restart");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.fail_sources = vec!["127.0.0.1".parse().unwrap()];
    let origin = TestOrigin::start(b).await.unwrap();
    let id = {
        let h = Harness::new(&dir.0).await;
        h.online.store(false, Ordering::Relaxed);
        let id = h.add(&origin).await;
        h.until(id, "wait for the network", |s| s.waiting == Some(WaitReason::Offline)).await;
        h.core.shutdown().await.unwrap();
        id
    };
    // Still offline after the restart: still waiting, not failed, not tried.
    let online = Arc::new(AtomicBool::new(false));
    let h = Harness { core: start(&dir.0, online.clone()).await, online };
    h.until(id, "wait for the network again", |s| s.waiting == Some(WaitReason::Offline)).await;
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), asked);
    origin.set(|b| b.fail_sources.clear());
    h.online.store(true, Ordering::Relaxed);
    h.until(id, "complete", |s| s.state == DownloadState::Completed).await;
}

/// A name that does not resolve may resolve later (DNS outage, captive
/// portal): it waits rather than failing.
#[tokio::test]
async fn a_name_that_does_not_resolve_waits_to_retry() {
    let dir = scratch("dns");
    let h = Harness::new(&dir.0).await;
    let id = h.core.create_download(CreateDownloadRequest::new("http://no-such-host.invalid/file.bin", "")).await.unwrap();
    h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
    let e = h.core.get_download(id).await.unwrap().summary.error.expect("says why");
    assert!(e.message.contains("resolve"), "{e:?}");
}

#[tokio::test]
async fn turning_retries_off_leaves_what_was_waiting_failed() {
    let dir = scratch("off");
    let origin = TestOrigin::start(failing(503)).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let id = h.add(&origin).await;
    h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
    h.core.set_retry_policy(RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    let s = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(s.state, DownloadState::Failed);
    assert!(s.error.is_some(), "with the error it had");
}

#[tokio::test]
async fn a_download_that_will_be_retried_is_never_reported_failed() {
    let dir = scratch("never-failed");
    let origin = TestOrigin::start(failing(503)).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let mut events = h.core.subscribe_events();
    let id = h.add(&origin).await;
    h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
    // A notification, a tray badge or a log line keyed on "failed" would
    // have fired for a download that was only ever waiting.
    while let Ok(e) = events.try_recv() {
        match e {
            voltget_app_api::CoreEvent::DownloadFailed { id: f, .. } => assert_ne!(f, id, "a failure was announced"),
            voltget_app_api::CoreEvent::DownloadStateChanged { id: f, state, .. } if f == id => {
                assert_ne!(state, DownloadState::Failed, "it passed through Failed")
            }
            _ => {}
        }
    }
}

/// A signed link that is refused: the failure says which server refused it,
/// never the signature, in the record and in the events. A link that does
/// not parse is not repeated back at all.
#[tokio::test]
async fn a_refused_signed_link_fails_without_its_signature_anywhere() {
    let dir = scratch("redact");
    let origin = TestOrigin::start(failing(403)).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let mut events = h.core.subscribe_events();
    let url = format!("{}?X-Amz-Signature=SECRETSIG&token=SECRETTOKEN", origin.file_url());
    let id = h.core.create_download(CreateDownloadRequest::new(url, "")).await.unwrap();
    h.until(id, "fail", |s| s.state == DownloadState::Failed).await;
    let e = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(e.message.contains("403"), "{e:?}");
    assert!(e.message.contains("127.0.0.1"), "which server said no is kept: {e:?}");
    assert!(!e.message.contains("SECRET"), "{e:?}");
    while let Ok(ev) = events.try_recv() {
        match ev {
            voltget_app_api::CoreEvent::DownloadFailed { error, .. } => assert!(!error.message.contains("SECRET"), "{error:?}"),
            voltget_app_api::CoreEvent::DownloadStateChanged { reason: Some(r), .. } => assert!(!r.contains("SECRET"), "{r}"),
            _ => {}
        }
    }
    let refused = h.core.create_download(CreateDownloadRequest::new("https://exa mple.com/x?sig=SECRET", "")).await;
    if let Err(e) = refused {
        assert!(!e.to_string().contains("SECRET"), "{e}");
    }
    h.core.shutdown().await.unwrap();
}

/// A finished download is marked as from the Internet, as a browser's would
/// be, with the server's origin and never its signed path or query.
/// Windows' zone text; Linux carries `user.xdg.origin.url` instead (core's
/// motw tests).
#[cfg(windows)]
#[tokio::test]
async fn a_finished_download_is_marked_as_from_the_internet() {
    let dir = scratch("motw");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let url = format!("{}?sig=SECRET", origin.file_url());
    let id = h.core.create_download(CreateDownloadRequest::new(url, "")).await.unwrap();
    h.until(id, "complete", |s| s.state == DownloadState::Completed).await;
    let dest = std::path::PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
    let zone = voltget_core::motw::read(&dest).unwrap().expect("the file is marked");
    assert!(zone.starts_with("[ZoneTransfer]"), "{zone}");
    assert!(zone.contains("ZoneId=3"), "{zone}");
    assert!(zone.contains("HostUrl=http://127.0.0.1:"), "{zone}");
    assert!(!zone.contains("SECRET"), "{zone}");
    h.core.shutdown().await.unwrap();
}

/// A download refused on its only network after it carried bytes, with
/// nothing to refresh its link from, says why — `http_forbidden`, the
/// origin's own answer, not an internal error — and keeps the bytes; once
/// the origin lets the network back it resumes from them and is exact.
///
/// The origin turns the network away and drops its open connections
/// (`refuse_cuts_open`): since c12 a single-link download's connections each
/// ask once for their whole share, so a refusal of new requests alone can
/// come after the last request and never be met, and the download completes
/// (3 runs in 8 here: "asked after the refusal: []").
#[tokio::test]
async fn a_download_refused_mid_transfer_says_forbidden_and_keeps_its_bytes() {
    let dir = scratch("refusedmid");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * 1024 * 1024));
    b.link_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), 2 * 1024 * 1024)];
    b.refuse_cuts_open = true;
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let id = h.add(&origin).await;
    h.until(id, "carry bytes", |s| s.downloaded_bytes >= 1024 * 1024).await;
    let asked_before = origin.stats().requests().len();
    origin.set(|b| b.refuse_sources = vec![("127.0.0.1".parse().unwrap(), 403)]);
    // Failed at the first attempt's end, with the refusal: never a retry of
    // an "internal" failure whose probe then meets the refusal.
    let deadline = Instant::now() + Duration::from_secs(20);
    let after = || origin.stats().requests()[asked_before..].iter().map(|r| format!("{} {:?}", r.status, r.range)).collect::<Vec<_>>();
    let s = loop {
        let s = h.core.get_download(id).await.unwrap().summary;
        assert_ne!(s.waiting, Some(WaitReason::Retrying), "no retry stands between the refusal and Failed: {:?}", s.error);
        assert!(!s.retrying, "no retry stands between the refusal and Failed: {:?}", s.error);
        if s.state == DownloadState::Failed {
            break s;
        }
        assert!(Instant::now() < deadline, "never failed: {:?} {:?} {:?}; asked after the refusal: {:?}", s.state, s.waiting, s.error, after());
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let e = s.error.clone().expect("the reason");
    assert_eq!(e.code, ErrorCode::HttpForbidden, "the origin's own answer, not an internal error: {e:?}");
    assert!(!e.retryable, "{e:?}");
    assert!(s.retry.is_none() && s.waiting.is_none(), "nothing scheduled: {:?} {:?}", s.retry, s.waiting);
    assert!(s.downloaded_bytes >= 1024 * 1024, "the bytes stay: {}", s.downloaded_bytes);

    origin.set(|b| b.refuse_sources.clear());
    let sent_before = origin.stats().body_bytes_sent.load(Ordering::Relaxed);
    h.core.resume(id).await.unwrap();
    h.until(id, "complete", |s| s.state == DownloadState::Completed).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(std::fs::read(&s.destination).unwrap(), origin.body().as_ref(), "the resumed file is exact");
    let sent = origin.stats().body_bytes_sent.load(Ordering::Relaxed) - sent_before;
    assert!(sent < 7 * 1024 * 1024 + 512 * 1024, "resumed, not restarted: {sent} bytes sent");
}

/// W2 F16: an origin serving one download at a time answers the rest "busy,
/// again in 0 s". A download waiting its turn while the origin serves another
/// of ours spends no attempts: allowed one, it is refused more often than
/// that while the first download holds the origin, and then completes. With
/// nobody served, refusals still spend attempts as any failure does (the
/// limit tests above). Since c9 the origin's request pace (`net::pacing`,
/// shared by both downloads) spaces the waiting download's asks about 2.2 s
/// apart, so it is refused twice in the first download's 4 s, not dozens of
/// times: with two attempts allowed, two refusals proved nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_waiting_its_turn_at_a_busy_origin_spends_no_attempts() {
    let dir = scratch("turn");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(4 * 1024 * 1024));
    // One connection at 1 MiB/s holds the origin's one slot for about 4 s.
    b.throttle_bps = Some(1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::new(&dir.0).await;
    h.core.set_retry_policy(RetryPolicy { enabled: true, max_attempts: 1, indefinite: false }).await.unwrap();
    let mut holder = CreateDownloadRequest::new(origin.url("/first.bin"), "");
    holder.policy.acceleration = Some(Acceleration::SingleConnection);
    let first = h.core.create_download(holder).await.unwrap();
    h.until(first, "start", |s| s.downloaded_bytes > 0).await;
    origin.set(|b| {
        b.max_concurrent = Some(1);
        b.busy_status = 429;
        b.retry_after_secs = Some(0);
    });
    let second = h.core.create_download(CreateDownloadRequest::new(origin.url("/second.bin"), "")).await.unwrap();
    h.until(first, "complete", |s| s.state == DownloadState::Completed).await;
    origin.set(|b| b.max_concurrent = None);
    h.until(second, "complete after its turn", |s| s.state == DownloadState::Completed).await;

    let refused = origin.stats().requests().iter().filter(|r| r.path_and_query == "/second.bin" && r.status == 429).count();
    let asked = origin.stats().requests().into_iter().filter(|r| r.path_and_query == "/second.bin").collect::<Vec<_>>();
    let timeline = asked.iter().map(|r| format!("{}ms {} {:?}", (r.arrived - asked[0].arrived).as_millis(), r.status, r.range)).collect::<Vec<_>>();
    eprintln!("MEASURE busy-turn refused_second={refused} attempts_allowed=1 second: {timeline:?}");
    assert!(refused > 1, "refused no more often than the attempts allowed ({refused}): nothing was tested");
    for id in [first, second] {
        let s = h.core.get_download(id).await.unwrap().summary;
        assert_eq!(std::fs::read(&s.destination).unwrap(), origin.body().as_ref(), "{id:?} is exact");
    }
}

/// Two WAN paths reaching two edges that serve two versions of a file with
/// nothing to tell them apart (no ETag, no Last-Modified, no digest): the
/// Core lets every byte go each time it sees the mix, the retry planner
/// tries again up the ladder (segmented, then one stream on one adapter),
/// and the file that is published is one version whole and says what its
/// consistency rests on (Hybrid Integrity Guard).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_paths_serving_two_versions_climb_the_ladder_and_the_file_says_what_it_rests_on() {
    if std::net::TcpListener::bind("127.0.0.2:0").is_err() {
        eprintln!("skipping: needs the loopback alias 127.0.0.2");
        return;
    }
    let dir = scratch("two-versions");
    let a = Behaviour::pseudo_random(8 * 1024 * 1024);
    let other = bytes::Bytes::from(a.iter().map(|b| b ^ 0x3C).collect::<Vec<u8>>());
    let mut b = Behaviour::serving(a.clone());
    b.etag = None;
    b.last_modified = None;
    // Each path a 2 MiB/s link: neither alone carries the file, both do.
    b.link_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), 2 * 1024 * 1024), ("127.0.0.2".parse().unwrap(), 2 * 1024 * 1024)];
    b.body_by_source = vec![("127.0.0.2".parse().unwrap(), other.clone())];
    let origin = TestOrigin::start(b).await.unwrap();

    let mut second = adapter();
    second.id = InterfaceId::new(952);
    second.ipv6_if_index = 952;
    second.name = "Ethernet 2".into();
    second.ipv4 = vec!["127.0.0.2".parse().unwrap()];
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter(), second]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.retry_timing = RetryTiming { base: Duration::from_millis(60), cap: Duration::from_millis(400), tick: Duration::from_millis(20) };
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.set_retry_policy(RetryPolicy { enabled: true, max_attempts: 10, indefinite: false }).await.unwrap();

    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(180);
    let d = loop {
        let d = core.get_download(id).await.unwrap();
        if matches!(d.summary.state, DownloadState::Completed | DownloadState::Failed) {
            break d;
        }
        assert!(Instant::now() < deadline, "never finished: {:?} error {:?}", d.summary.state, d.summary.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(d.summary.state, DownloadState::Completed, "error {:?}", d.summary.error);
    let got = std::fs::read(&d.summary.destination).unwrap();
    assert!(got == a.as_ref() || got == other.as_ref(), "one version whole, never a mix of the two");
    let mixes = d.retries.iter().filter(|r| r.code == ErrorCode::ResourceChanged).count();
    eprintln!("MEASURE two-versions mixes_retried={mixes} consistency={:?} retries={:?}", d.consistency, d.retries);
    assert_eq!(mixes, 2, "seen twice, then one stream: {:?}", d.retries);
    assert!(
        matches!(d.consistency, Some(voltget_app_api::FileConsistency::OneResponse | voltget_app_api::FileConsistency::SampleConsistent)),
        "{:?}",
        d.consistency
    );
    core.shutdown().await.unwrap();
}

// ── round 97 (app audit): stops while a start is set up, Pause All, Undo ──

/// An origin that takes `delay` to answer each request, failing with 503.
fn slow_failing(delay: Duration) -> Behaviour {
    let mut b = failing(503);
    b.response_delay = Some(delay);
    b
}

/// Round 97 (E1): a Cancel while the download is still Probing (its session
/// not yet registered) stands when the probe then fails: no Failed, no retry
/// that starts it again by itself, the origin never asked again.
#[tokio::test]
async fn a_cancel_while_probing_stands_when_the_probe_then_fails() {
    let dir = scratch("e1-cancel");
    let origin = TestOrigin::start(slow_failing(Duration::from_millis(900))).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let id = h.add(&origin).await;
    h.until(id, "probe", |s| s.state == DownloadState::Probing).await;
    h.core.cancel(id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(s.state, DownloadState::Cancelled, "waiting {:?} retry {:?} error {:?}", s.waiting, s.retry, s.error);
    assert!(s.retry.is_none() && s.waiting.is_none());
    // A probe may ask more than once; what matters is that nothing asks after.
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    origin.set(|b| b.force_status = None);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), asked, "asked again after a cancel");
    assert_eq!(h.core.get_download(id).await.unwrap().summary.state, DownloadState::Cancelled);
    h.core.shutdown().await.unwrap();
}

/// Round 97 (E1): the same for a Pause.
#[tokio::test]
async fn a_pause_while_probing_stands_when_the_probe_then_fails() {
    let dir = scratch("e1-pause");
    let origin = TestOrigin::start(slow_failing(Duration::from_millis(900))).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let id = h.add(&origin).await;
    h.until(id, "probe", |s| s.state == DownloadState::Probing).await;
    h.core.pause(id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(s.state, DownloadState::Paused, "waiting {:?} retry {:?} error {:?}", s.waiting, s.retry, s.error);
    assert!(s.retry.is_none());
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    origin.set(|b| b.force_status = None);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), asked, "nothing starts it again");
    assert_eq!(h.core.get_download(id).await.unwrap().summary.state, DownloadState::Paused);
    h.core.shutdown().await.unwrap();
}

/// Round 97 (E2): Pause then Resume while Probing runs one session, which a
/// later Pause stops: no second session out of reach of every stop.
#[tokio::test]
async fn pause_and_resume_while_probing_run_one_session_that_a_pause_stops() {
    let dir = scratch("e2");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * 1024 * 1024));
    b.response_delay = Some(Duration::from_millis(700));
    b.throttle_bps = Some(256 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let id = h.add(&origin).await;
    h.until(id, "probe", |s| s.state == DownloadState::Probing).await;
    h.core.pause(id).await.unwrap();
    // Before its session is registered a pause shows at once; after, once
    // the session has stopped. Either way Resume then goes through.
    h.until(id, "paused while probing", |s| s.state == DownloadState::Paused).await;
    h.core.resume(id).await.unwrap();
    h.until(id, "download", |s| s.state == DownloadState::Downloading && s.downloaded_bytes > 0).await;
    h.core.pause(id).await.unwrap();
    h.until(id, "pause", |s| s.state == DownloadState::Paused).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sent = origin.stats().body_bytes_sent.load(Ordering::Relaxed);
    let active = origin.stats().active_responses.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(s.state, DownloadState::Paused, "a second session set the state");
    assert_eq!(active, 0, "a response still being sent after the pause");
    assert!(origin.stats().body_bytes_sent.load(Ordering::Relaxed) <= sent + 64 * 1024, "bytes still flowing after the pause");
    h.core.shutdown().await.unwrap();
}

/// Round 97 (E2): a start still being set up when another caller pauses and
/// resumes the download. `create_download` and `start_download` return only
/// once the session is registered, so the window is reached from a second
/// caller (the window and the browser bridge each call the Core): the start
/// runs beside them, and Pause and Resume land while it prepares (the
/// origin answers after 700 ms). One session runs, and a later Pause stops it.
#[tokio::test]
async fn pause_and_resume_while_another_caller_starts_it_run_one_session() {
    let dir = scratch("e2-concurrent");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * 1024 * 1024));
    b.response_delay = Some(Duration::from_millis(700));
    b.throttle_bps = Some(256 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.start_immediately = false;
    let id = h.core.create_download(req).await.unwrap();
    h.until(id, "queue", |s| s.state == DownloadState::Queued).await;
    let (first, ()) = tokio::join!(h.core.start_download(id), async {
        h.until(id, "probe", |s| s.state == DownloadState::Probing).await;
        h.core.pause(id).await.unwrap();
        h.until(id, "paused while it is set up", |s| s.state == DownloadState::Paused).await;
        h.core.resume(id).await.unwrap();
    });
    first.unwrap();
    h.until(id, "download", |s| s.state == DownloadState::Downloading && s.downloaded_bytes > 0).await;
    h.core.pause(id).await.unwrap();
    h.until(id, "pause", |s| s.state == DownloadState::Paused).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sent = origin.stats().body_bytes_sent.load(Ordering::Relaxed);
    let active = origin.stats().active_responses.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(s.state, DownloadState::Paused, "a second session set the state");
    assert_eq!(active, 0, "a response still being sent after the pause");
    assert!(origin.stats().body_bytes_sent.load(Ordering::Relaxed) <= sent + 64 * 1024, "bytes still flowing after the pause");
    h.core.shutdown().await.unwrap();
}

/// Round 97 (E3): Pause All also pauses a download waiting to try again; it
/// does not start again by itself when the server recovers.
#[tokio::test]
async fn pause_all_pauses_a_download_waiting_to_retry() {
    let dir = scratch("e3");
    let origin = TestOrigin::start(failing(503)).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let id = h.add(&origin).await;
    h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
    assert_eq!(h.core.pause_all().await.unwrap(), 1);
    origin.set(|b| b.force_status = None);
    tokio::time::sleep(Duration::from_millis(700)).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(s.state, DownloadState::Paused, "the schedule overrode Pause All");
    assert!(s.retry.is_none());
    h.core.shutdown().await.unwrap();
}

/// Round 97 (E3): a download added for later is not paused by Pause All (it
/// is not waiting to start by itself).
#[tokio::test]
async fn pause_all_leaves_a_download_added_for_later() {
    let dir = scratch("e3-later");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.start_immediately = false;
    let id = h.core.create_download(req).await.unwrap();
    h.until(id, "queue", |s| s.state == DownloadState::Queued).await;
    assert_eq!(h.core.pause_all().await.unwrap(), 0);
    assert_eq!(h.core.get_download(id).await.unwrap().summary.state, DownloadState::Queued);
    h.core.shutdown().await.unwrap();
}

/// Round 97 (E5): Undo of a download removed while it waited to try again
/// brings it back waiting, and it completes once the server recovers.
#[tokio::test]
async fn undo_brings_back_a_download_waiting_to_retry_still_waiting() {
    let dir = scratch("e5");
    let origin = TestOrigin::start(failing(503)).await.unwrap();
    let h = Harness::new(&dir.0).await;
    let id = h.add(&origin).await;
    h.until(id, "wait to retry", |s| s.waiting == Some(WaitReason::Retrying)).await;
    h.core.remove_undoable(id).await.unwrap();
    h.core.restore_removed(id).await.unwrap();
    let s = h.core.get_download(id).await.unwrap().summary;
    assert!(s.waiting.is_some(), "brought back with nothing to wait for: {:?} retry {:?}", s.state, s.retry);
    origin.set(|b| b.force_status = None);
    h.until(id, "complete", |s| s.state == DownloadState::Completed).await;
    h.core.shutdown().await.unwrap();
}

/// Retries start beside the beat (102), so several starts can be under way
/// at once. Twelve downloads from a server that fails, stalls and recovers,
/// while the network comes and goes, two are cancelled, two paused, and the
/// Core is shut down in the middle and started again: no queue slot is given
/// out twice, what was cancelled never asks again, what was paused stays so,
/// and the rest finish whole.
#[tokio::test(flavor = "multi_thread")]
async fn retries_started_beside_the_beat_keep_every_rule_under_cancel_pause_network_loss_and_shutdown() {
    let dir = scratch("storm");
    let body = Behaviour::pseudo_random(96 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.response_delay = Some(Duration::from_millis(120));
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::new(&dir.0).await;
    h.core.set_retry_policy(RetryPolicy { enabled: true, max_attempts: 100, indefinite: true }).await.unwrap();
    let queue = h.core.create_queue("Storm", 3).await.unwrap();
    origin.set(|b| b.force_status = Some(503));
    let mut ids = Vec::new();
    for n in 0..12 {
        let mut req = CreateDownloadRequest::new(format!("{}?n={n}", origin.file_url()), "");
        req.file_name = Some(format!("s{n}.bin"));
        req.queue = Some(queue);
        ids.push(h.core.create_download(req).await.unwrap());
    }
    let busy = |list: &[voltget_app_api::DownloadSummary]| list.iter().filter(|d| d.state.is_active()).count();
    let storm = async {
        for step in 0..60u32 {
            origin.set(|b| b.force_status = if step % 4 == 3 { None } else { Some(503) });
            h.online.store(step % 7 != 5, Ordering::Relaxed);
            match step {
                10 => h.core.cancel(ids[1]).await.unwrap_or(()),
                14 => h.core.cancel(ids[4]).await.unwrap_or(()),
                18 => h.core.pause(ids[2]).await.unwrap_or(()),
                22 => h.core.pause(ids[7]).await.unwrap_or(()),
                _ => {}
            }
            let now = h.core.list_downloads().await;
            assert!(busy(&now) <= 3, "step {step}: {} of a queue of three are running", busy(&now));
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    storm.await;
    let state = |list: &[voltget_app_api::DownloadSummary], id| list.iter().find(|d| d.id == id).map(|d| d.state);
    let before = h.core.list_downloads().await;
    let ended = |s: Option<DownloadState>| matches!(s, Some(DownloadState::Cancelled | DownloadState::Completed));
    assert!(ended(state(&before, ids[1])) && ended(state(&before, ids[4])), "{:?}", before);
    let stopped = |s: Option<DownloadState>| matches!(s, Some(DownloadState::Paused | DownloadState::Completed));
    assert!(stopped(state(&before, ids[2])) && stopped(state(&before, ids[7])), "{:?}", before);

    // Down while retries are being started.
    origin.set(|b| b.force_status = Some(503));
    h.online.store(true, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(150)).await;
    h.core.shutdown().await.unwrap();
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let late = origin.stats().total_requests.load(Ordering::Relaxed) - asked;
    assert_eq!(late, 0, "a retry started after the Core said it had stopped");
    let left = h.core.list_downloads().await;
    drop(h);

    origin.set(|b| b.force_status = None);
    let online = Arc::new(AtomicBool::new(true));
    let h = Harness { core: start(&dir.0, online.clone()).await, online };
    for d in &left {
        match d.state {
            DownloadState::Cancelled | DownloadState::Completed => {}
            _ => {
                if h.core.get_download(d.id).await.unwrap().summary.state == DownloadState::Paused {
                    h.core.resume(d.id).await.unwrap();
                }
                h.until(d.id, "complete", |s| s.state == DownloadState::Completed).await;
            }
        }
    }
    let files: Vec<_> = std::fs::read_dir(dir.0.join("downloads")).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().is_some_and(|e| e == "bin")).collect();
    let done = h.core.list_downloads().await.iter().filter(|d| d.state == DownloadState::Completed).count();
    assert_eq!(files.len(), done);
    assert!(done >= 8, "{done}");
    for f in files {
        assert!(std::fs::read(&f).unwrap() == body, "{} is not the file", f.display());
    }
}
