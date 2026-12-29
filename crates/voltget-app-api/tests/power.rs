// SPDX-License-Identifier: AGPL-3.0-only
//! Queues, the scheduler, categories, batch add, speed limits and network
//! settings through the public Core API, with real downloads from a local
//! origin.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use chrono::{FixedOffset, TimeZone};
use voltget_app_api::batch::{BatchOutcome, BatchRequest, InvalidReason};
use voltget_app_api::categories::CategoryInput;
use voltget_app_api::schedule::{ScheduleAction, ScheduleRuleInput};
use voltget_app_api::{
    CompletionAction, CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore,
    ProxyInput, ProxyKind, QueueId, WaitReason,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(903),
        ipv6_if_index: 903,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for power-feature tests".into(),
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

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
    keep: bool,
}

impl Harness {
    async fn start() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-power-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Self::at(dir).await
    }

    async fn at(dir: PathBuf) -> Self {
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.session.checkpoint_interval = Duration::from_millis(100);
        cfg.schedule_ticks = false;
        tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
        Self {
            core: VoltGetCore::start(cfg).await.unwrap(),
            dir,
            keep: false,
        }
    }

    /// Shut down and start a new Core over the same state.
    async fn restart(mut self) -> Self {
        self.core.shutdown().await.unwrap();
        self.keep = true;
        let dir = self.dir.clone();
        drop(self);
        Self::at(dir).await
    }

    fn downloads(&self) -> PathBuf {
        self.dir.join("downloads")
    }

    async fn add(&self, origin: &TestOrigin, name: &str, queue: Option<QueueId>, start: bool) -> DownloadId {
        let mut req = CreateDownloadRequest::new(format!("{}?{name}", origin.file_url()), "");
        req.file_name = Some(name.into());
        req.queue = queue;
        req.start_immediately = start;
        self.core.create_download(req).await.unwrap()
    }

    async fn state(&self, id: DownloadId) -> voltget_app_api::DownloadSummary {
        self.core.get_download(id).await.unwrap().summary
    }

    async fn wait(&self, id: DownloadId, within: Duration, what: &str, pred: impl Fn(&voltget_app_api::DownloadSummary) -> bool) {
        let deadline = Instant::now() + within;
        loop {
            let s = self.state(id).await;
            if pred(&s) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: still {:?} (waiting {:?}), {} bytes", s.state, s.waiting, s.downloaded_bytes);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn transferring(&self) -> Vec<DownloadId> {
        self.core
            .list_downloads()
            .await
            .into_iter()
            .filter(|d| d.state.is_active())
            .map(|d| d.id)
            .collect()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if !self.keep {
            voltget_testserver::scratch::remove_dir(&self.dir);
        }
    }
}

/// A slow origin: each download takes seconds, so concurrency is observable.
/// Slow responses of 32 KiB at most, so a download is many short requests.
/// `bps` paces each response on its own, and a response ends with its last
/// piece, whose time is never waited for: of two 16 KiB pieces only the first
/// is, so one connection gets up to twice `bps`, less what the Windows timer
/// rounds up (at its 15.6 ms tick about a fifth, at 1 ms nothing). A test
/// that needs a download to last a known time uses [`lasting`].
fn slow(len: u64, bps: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len as usize));
    b.max_range_len = Some(32 * 1024);
    b.throttle_bps = Some(bps);
    b
}

/// [`slow`], at `bps` in all: the origin's one capacity carries what a
/// response owes over to the next, so the file takes `len / bps` seconds
/// whatever the timer does.
fn lasting(len: u64, bps: u64) -> Behaviour {
    let mut b = slow(len, bps);
    b.throttle_bps = None;
    b.origin_capacity_bps = Some(bps);
    b
}

fn fast(len: u64) -> Behaviour {
    Behaviour::serving(Behaviour::pseudo_random(len as usize))
}

// ── queues ─────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_runs_at_most_its_limit_in_order_and_a_freed_slot_starts_the_next() {
    let origin = TestOrigin::start(slow(8 * MIB, 256 * KIB)).await.unwrap();
    let h = Harness::start().await;
    h.core.set_queue_max_active(QueueId::MAIN, 2).await.unwrap();
    let ids: Vec<DownloadId> = futures_ids(&h, &origin, 4).await;

    h.wait(ids[1], Duration::from_secs(10), "second starts", |s| s.state.is_active()).await;
    let waiting = h.state(ids[3]).await;
    assert_eq!(waiting.state, DownloadState::Queued);
    assert_eq!(waiting.waiting, Some(WaitReason::QueueFull));
    let running = h.transferring().await;
    assert_eq!(running.len(), 2, "{running:?}");
    assert!(running.contains(&ids[0]) && running.contains(&ids[1]));

    // The fourth moves ahead of the third, then a slot frees.
    h.core.move_download(ids[3], 0).await.unwrap();
    h.core.cancel(ids[0]).await.unwrap();
    h.wait(ids[3], Duration::from_secs(10), "reordered download starts next", |s| s.state.is_active()).await;
    assert_eq!(h.state(ids[2]).await.state, DownloadState::Queued, "the third still waits");
    assert!(h.transferring().await.len() <= 2);

    // Raising the limit lets the third start without anything finishing.
    h.core.set_queue_max_active(QueueId::MAIN, 3).await.unwrap();
    h.wait(ids[2], Duration::from_secs(10), "third starts after the limit rises", |s| s.state.is_active()).await;
    for id in &ids {
        let _ = h.core.cancel(*id).await;
    }
}

async fn futures_ids(h: &Harness, origin: &TestOrigin, n: usize) -> Vec<DownloadId> {
    let mut ids = Vec::new();
    for i in 0..n {
        ids.push(h.add(origin, &format!("q{i}.bin"), None, true).await);
    }
    ids
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stopping_a_queue_sends_its_downloads_back_to_wait_and_starting_it_finishes_them() {
    let origin = TestOrigin::start(slow(2 * MIB, 512 * KIB)).await.unwrap();
    let h = Harness::start().await;
    let night = h.core.create_queue("Night", 1).await.unwrap();
    let a = h.add(&origin, "a.bin", Some(night), true).await;
    let b = h.add(&origin, "b.bin", Some(night), true).await;
    let main = h.add(&origin, "main.bin", None, true).await;
    h.wait(a, Duration::from_secs(10), "a transfers", |s| s.downloaded_bytes > 0).await;
    assert_eq!(h.state(b).await.waiting, Some(WaitReason::QueueFull));

    h.core.stop_queue(night).await.unwrap();
    h.wait(a, Duration::from_secs(10), "a back to waiting", |s| s.state == DownloadState::Queued).await;
    let a_now = h.state(a).await;
    assert_eq!(a_now.waiting, Some(WaitReason::QueueStopped));
    assert!(a_now.downloaded_bytes > 0, "progress is kept");
    assert_eq!(h.state(b).await.waiting, Some(WaitReason::QueueStopped));
    assert!(h.state(main).await.state.is_active() || h.state(main).await.state == DownloadState::Completed, "other queues are untouched");

    // A download paused by the user stays paused when its queue starts.
    h.core.pause(b).await.unwrap();
    assert_eq!(h.state(b).await.state, DownloadState::Paused);
    h.core.start_queue(night).await.unwrap();
    h.wait(a, Duration::from_secs(20), "a completes", |s| s.state == DownloadState::Completed).await;
    // Starting the queue wants its paused downloads again, so b follows a.
    h.wait(b, Duration::from_secs(20), "b completes", |s| s.state == DownloadState::Completed).await;
    for id in [a, b] {
        let path = h.state(id).await.destination;
        assert_eq!(std::fs::read(path).unwrap(), origin.body().as_ref());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_waiting_download_the_user_pauses_is_not_started_by_a_free_slot() {
    let origin = TestOrigin::start(slow(2 * MIB, 512 * KIB)).await.unwrap();
    let h = Harness::start().await;
    h.core.set_queue_max_active(QueueId::MAIN, 1).await.unwrap();
    let first = h.add(&origin, "first.bin", None, true).await;
    let second = h.add(&origin, "second.bin", None, true).await;
    assert_eq!(h.state(second).await.state, DownloadState::Queued);
    h.core.pause(second).await.unwrap();
    h.wait(first, Duration::from_secs(20), "first completes", |s| s.state == DownloadState::Completed).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(h.state(second).await.state, DownloadState::Paused);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_queue_moves_its_downloads_and_rules_safely() {
    let origin = TestOrigin::start(fast(64 * KIB)).await.unwrap();
    let h = Harness::start().await;
    let q = h.core.create_queue("Later", 2).await.unwrap();
    let id = h.add(&origin, "later.bin", Some(q), false).await;
    h.core
        .add_schedule_rule(ScheduleRuleInput { queue: q, action: ScheduleAction::StartQueue, days: [true; 7], minute: 60, enabled: true, date: None })
        .await
        .unwrap();
    assert!(h.core.delete_queue(QueueId::MAIN).await.is_err());
    assert!(h.core.create_queue("  ", 1).await.is_err());
    assert!(h.core.create_queue("later", 1).await.is_err(), "names are unique regardless of case");
    h.core.delete_queue(q).await.unwrap();
    let snap = h.core.snapshot().await;
    assert_eq!(snap.queues.len(), 1);
    assert_eq!(snap.queues[0].order, vec![id]);
    assert!(snap.schedule.is_empty(), "rules for a deleted queue go with it");
    assert_eq!(h.state(id).await.queue_id, QueueId::MAIN);
    assert!(h.core.set_download_queue(id, q).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queues_and_waiting_downloads_survive_a_restart() {
    let origin = TestOrigin::start(slow(3 * MIB, 512 * KIB)).await.unwrap();
    let h = Harness::start().await;
    let night = h.core.create_queue("Night", 1).await.unwrap();
    h.core.set_queue_limit(night, Some(512 * KIB)).await.unwrap();
    let running = h.add(&origin, "running.bin", Some(night), true).await;
    let waiting = h.add(&origin, "waiting.bin", Some(night), true).await;
    let stopped_q = h.core.create_queue("Stopped", 2).await.unwrap();
    let parked = h.add(&origin, "parked.bin", Some(stopped_q), true).await;
    h.core.stop_queue(stopped_q).await.unwrap();
    h.wait(running, Duration::from_secs(10), "running transfers", |s| s.downloaded_bytes > 0).await;

    let h = h.restart().await;
    let snap = h.core.snapshot().await;
    let names: Vec<(&str, bool, Option<u64>)> = snap.queues.iter().map(|q| (q.name.as_str(), q.running, q.limit_bps)).collect();
    assert_eq!(names, vec![("Main", true, None), ("Night", true, Some(512 * KIB)), ("Stopped", false, None)]);
    // Interrupted mid-transfer: back as paused, as always. Its slot is free,
    // so the download that was waiting starts by itself.
    assert_eq!(h.state(running).await.state, DownloadState::Paused);
    h.wait(waiting, Duration::from_secs(10), "waiting download starts after restart", |s| s.state.is_active() || s.state == DownloadState::Completed).await;
    let parked_now = h.state(parked).await;
    assert_eq!((parked_now.state, parked_now.waiting), (DownloadState::Queued, Some(WaitReason::QueueStopped)));
    for id in [running, waiting, parked] {
        let _ = h.core.cancel(id).await;
    }
}

// ── starting, stopping and shutting down ───────────────────────────────────

/// An origin that takes its time answering, so a download can be caught while
/// it is still probing.
fn slow_to_answer(len: u64, delay: Duration) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len as usize));
    b.response_delay = Some(delay);
    b
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pausing_and_cancelling_while_a_download_is_still_probing_are_honoured() {
    let origin = TestOrigin::start(slow_to_answer(512 * KIB, Duration::from_millis(1500))).await.unwrap();
    let h = Harness::start().await;

    let paused = h.add(&origin, "probe-pause.bin", None, true).await;
    h.wait(paused, Duration::from_secs(5), "probing starts", |s| s.state == DownloadState::Probing).await;
    h.core.pause(paused).await.unwrap();
    h.wait(paused, Duration::from_secs(20), "pause is honoured", |s| s.state == DownloadState::Paused).await;
    // It stays paused: the probe finishing must not start it again.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(h.state(paused).await.state, DownloadState::Paused);

    let cancelled = h.add(&origin, "probe-cancel.bin", None, true).await;
    h.wait(cancelled, Duration::from_secs(5), "probing starts", |s| s.state == DownloadState::Probing).await;
    h.core.cancel(cancelled).await.unwrap();
    h.wait(cancelled, Duration::from_secs(20), "cancel is honoured", |s| s.state == DownloadState::Cancelled).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(h.state(cancelled).await.state, DownloadState::Cancelled);
    assert!(h.transferring().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_still_starting_when_the_app_closes_does_not_start_transferring() {
    // The origin takes two seconds to answer, so the shutdown lands while the
    // dispatcher's launch is still inside the probe — the moment where a
    // download used to slip past a shutdown and keep transferring.
    let origin = TestOrigin::start(slow_to_answer(4 * MIB, Duration::from_secs(2))).await.unwrap();
    let h = Harness::start().await;
    h.core.set_queue_max_active(QueueId::MAIN, 8).await.unwrap();
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(h.add(&origin, &format!("shut{i}.bin"), None, false).await);
    }

    // Start them and close the app while those starts are in flight.
    let starting = async {
        for id in &ids {
            let _ = h.core.start_download(*id).await;
        }
    };
    let closing = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        h.core.shutdown().await.unwrap();
    };
    tokio::join!(starting, closing);

    // Give the probes time to come back: none of them may turn into a transfer.
    tokio::time::sleep(Duration::from_secs(3)).await;
    for id in &ids {
        let s = h.state(*id).await;
        assert!(
            !s.state.is_active(),
            "download {id} was still {:?} after the app closed",
            s.state
        );
    }

    // Nothing was left half-started on disk either: every job is in a state a
    // fresh Core can act on. (What a restart then does with them is
    // `queues_and_waiting_downloads_survive_a_restart`.)
    for id in &ids {
        let s = h.state(*id).await;
        assert!(
            matches!(s.state, DownloadState::Paused | DownloadState::Queued),
            "download {id} was left as {:?}",
            s.state
        );
    }
}

// ── scheduler ──────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scheduled_actions_start_and_stop_a_queue_and_missed_ones_catch_up_once() {
    let origin = TestOrigin::start(slow(4 * MIB, 256 * KIB)).await.unwrap();
    let h = Harness::start().await;
    let tz = FixedOffset::east_opt(2 * 3600).unwrap();
    let t = |h_: u32, m: u32| tz.with_ymd_and_hms(2026, 9, 18, h_, m, 0).unwrap().timestamp();
    let night = h.core.create_queue("Night", 1).await.unwrap();
    h.core.stop_queue(night).await.unwrap();
    let id = h.add(&origin, "night.bin", Some(night), true).await;
    assert_eq!(h.state(id).await.waiting, Some(WaitReason::QueueStopped));
    for (action, minute) in [(ScheduleAction::StartQueue, 60), (ScheduleAction::StopQueue, 120)] {
        h.core
            .add_schedule_rule(ScheduleRuleInput { queue: night, action, days: [true; 7], minute, enabled: true, date: None })
            .await
            .unwrap();
    }
    let bad = ScheduleRuleInput { queue: QueueId(99), action: ScheduleAction::StartQueue, days: [true; 7], minute: 5, enabled: true, date: None };
    assert!(h.core.add_schedule_rule(bad).await.is_err());

    h.core.apply_schedule_at(t(0, 59), &tz).await;
    assert_eq!(h.state(id).await.state, DownloadState::Queued);
    h.core.apply_schedule_at(t(1, 0), &tz).await;
    h.wait(id, Duration::from_secs(10), "01:00 start", |s| s.downloaded_bytes > 0).await;
    h.core.apply_schedule_at(t(2, 0), &tz).await;
    h.wait(id, Duration::from_secs(10), "02:00 stop", |s| s.state == DownloadState::Queued).await;
    // Stopped, and the schedule starts it again: the row says so, and when.
    h.wait(id, Duration::from_secs(10), "say it is scheduled", |s| s.waiting == Some(WaitReason::Scheduled)).await;
    assert!(h.state(id).await.waiting_until_unix_ms.is_some());

    // Closed through 01:00 and 02:00 tomorrow; opened at 03:00: only the
    // latest (the stop) applies, and applying the same time again does nothing.
    let h = h.restart().await;
    h.core.start_queue(night).await.unwrap();
    h.core.apply_schedule_at(t(3, 0) + 24 * 3600, &tz).await;
    h.wait(id, Duration::from_secs(10), "missed stop applied", |s| s.state == DownloadState::Queued).await;
    assert!(!h.core.snapshot().await.queues.iter().find(|q| q.id == night).unwrap().running);
    h.core.start_queue(night).await.unwrap();
    h.core.apply_schedule_at(t(3, 0) + 24 * 3600, &tz).await;
    assert!(h.core.snapshot().await.queues.iter().find(|q| q.id == night).unwrap().running, "an event is never applied twice");
    let _ = h.core.cancel(id).await;
}

/// Two queues of four must not become eight transfers: the global limit
/// holds the rest, and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_global_limit_caps_every_queue_together() {
    let origin = TestOrigin::start(slow(2 * MIB, 128 * KIB)).await.unwrap();
    let h = Harness::start().await;
    assert_eq!(h.core.settings().await.max_active_downloads.0, Some(8), "the default");
    for bad in [Some(0), Some(65)] {
        assert!(h.core.set_max_active_downloads(bad).await.is_err());
    }
    h.core.set_max_active_downloads(Some(2)).await.unwrap();
    let night = h.core.create_queue("Night", 4).await.unwrap();
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(h.add(&origin, &format!("main{i}.bin"), None, true).await);
    }
    for i in 0..2 {
        ids.push(h.add(&origin, &format!("night{i}.bin"), Some(night), true).await);
    }
    tokio::time::sleep(Duration::from_millis(600)).await;
    let running = h.transferring().await;
    assert_eq!(running.len(), 2, "{running:?}");
    // (Which ones: the planner's turn-taking, in queues.rs's own tests;
    // here each Add dispatches as it arrives.)
    for id in ids.iter().filter(|id| !running.contains(id)) {
        assert_eq!(h.state(*id).await.waiting, Some(WaitReason::GlobalLimit));
    }
    // Raising it lets more start at once; kept across a restart.
    h.core.set_max_active_downloads(Some(4)).await.unwrap();
    let h2 = h.restart().await;
    assert_eq!(h2.core.settings().await.max_active_downloads.0, Some(4));
    h2.core.set_max_active_downloads(None).await.unwrap();
    for id in &ids {
        let _ = h2.core.cancel(*id).await;
    }
}

/// Pause pauses a queue's downloads and leaves the queue open; Resume
/// brings them back under the queue's limit. A one-time rule fires once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scheduled_pause_and_one_time_resume() {
    let origin = TestOrigin::start(slow(4 * MIB, 256 * KIB)).await.unwrap();
    let h = Harness::start().await;
    let tz = FixedOffset::east_opt(0).unwrap();
    let t = |d: u32, h_: u32, m: u32| tz.with_ymd_and_hms(2026, 11, d, h_, m, 0).unwrap().timestamp();
    let night = h.core.create_queue("Night", 2).await.unwrap();
    let a = h.add(&origin, "a.bin", Some(night), true).await;
    let b = h.add(&origin, "b.bin", Some(night), true).await;
    let c = h.add(&origin, "c.bin", Some(night), true).await;
    h.wait(a, Duration::from_secs(10), "a runs", |s| s.downloaded_bytes > 0).await;
    let pause = ScheduleRuleInput { queue: night, action: ScheduleAction::PauseQueue, days: [true; 7], minute: 60, enabled: true, date: None };
    h.core.add_schedule_rule(pause).await.unwrap();
    let once = ScheduleRuleInput {
        queue: night,
        action: ScheduleAction::ResumeQueue,
        days: [false; 7],
        minute: 7 * 60,
        enabled: true,
        date: Some(chrono::NaiveDate::from_ymd_opt(2026, 11, 3).unwrap()),
    };
    let once_id = h.core.add_schedule_rule(once).await.unwrap();
    h.core.apply_schedule_at(t(2, 0, 30), &tz).await;
    h.core.apply_schedule_at(t(2, 1, 0), &tz).await;
    for id in [a, b, c] {
        h.wait(id, Duration::from_secs(10), "paused by the schedule", |s| s.state == DownloadState::Paused).await;
    }
    // The queue stays open: nothing of the paused runs, a new one starts.
    assert!(h.core.snapshot().await.queues.iter().find(|q| q.id == night).unwrap().running);
    let d = h.add(&origin, "d.bin", Some(night), true).await;
    h.wait(d, Duration::from_secs(10), "a new download starts", |s| s.downloaded_bytes > 0).await;
    h.core.pause(d).await.unwrap();
    h.wait(d, Duration::from_secs(10), "d paused", |s| s.state == DownloadState::Paused).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(h.transferring().await.is_empty());
    // Not yet: the one-time resume is on the 3rd.
    h.core.apply_schedule_at(t(2, 7, 1), &tz).await;
    assert_eq!(h.state(a).await.state, DownloadState::Paused);
    h.core.apply_schedule_at(t(3, 7, 1), &tz).await;
    h.wait(a, Duration::from_secs(10), "resumed", |s| s.state.is_active()).await;
    assert_eq!(h.transferring().await.len(), 2, "the queue's own limit still applies");
    let view = h.core.snapshot().await.schedule.into_iter().find(|r| r.rule.id == once_id).unwrap();
    assert!(!view.rule.enabled && view.next_run_unix.is_none(), "fired once, kept, switched off");
    for id in [a, b, c, d] {
        let _ = h.core.cancel(id).await;
    }
}

/// "When all downloads finish": validated when armed, fired once when
/// everything is done, then disarmed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_completion_action_fires_once_when_everything_has_finished() {
    let origin = TestOrigin::start(slow(512 * KIB, 512 * KIB)).await.unwrap();
    let h = Harness::start().await;
    let program = |path: &str, args: Vec<&str>| CompletionAction::LaunchProgram { path: path.into(), args: args.into_iter().map(String::from).collect() };
    let this_exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    for bad in [
        program("notepad.exe", vec![]),
        program(r"C:\Windows\System32\no-such-program.exe", vec![]),
        program(r"C:\Windows\System32\cmd.bat", vec![]),
        program(&this_exe, vec!["x"; 33]),
        program(&this_exe, vec!["a\0b"]),
    ] {
        assert!(h.core.set_completion_action(bad).await.is_err());
    }
    h.core.set_completion_action(program(&this_exe, vec!["--done", "two words"])).await.unwrap();
    assert!(matches!(h.core.snapshot().await.completion_action, CompletionAction::LaunchProgram { .. }));

    // Armed with nothing finished since: nothing happens.
    h.core.set_completion_action(CompletionAction::Shutdown).await.unwrap();
    let mut events = h.core.subscribe_events();
    h.core.check_all_finished().await;
    assert_eq!(h.core.completion_action(), CompletionAction::Shutdown);

    let one = h.add(&origin, "one.bin", None, true).await;
    let two = h.add(&origin, "two.bin", None, true).await;
    h.wait(one, Duration::from_secs(20), "one finishes", |s| s.state == DownloadState::Completed).await;
    h.core.check_all_finished().await;
    h.wait(two, Duration::from_secs(20), "two finishes", |s| s.state == DownloadState::Completed).await;
    h.core.check_all_finished().await;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut fired = Vec::new();
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(CoreEvent::AllFinished { action })) => fired.push(action),
            Ok(Ok(_)) => {}
            _ => {
                if !fired.is_empty() {
                    break;
                }
            }
        }
    }
    assert_eq!(fired, vec![CompletionAction::Shutdown], "once, and only after both");
    assert_eq!(h.core.completion_action(), CompletionAction::None, "disarmed");
    h.core.check_all_finished().await;
    assert!(!matches!(events.try_recv(), Ok(CoreEvent::AllFinished { .. })));

    // Never carried across a restart.
    h.core.set_completion_action(CompletionAction::Hibernate).await.unwrap();
    let h = h.restart().await;
    assert_eq!(h.core.completion_action(), CompletionAction::None);
}

/// ENG-069: an action armed for one queue fires when that queue has drained,
/// not before and not for another queue; one armed for one download fires
/// when that download has finished. Each once, never across a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_or_download_action_fires_when_that_queue_or_download_has_finished() {
    use voltget_app_api::CompletionScope;
    let quick = TestOrigin::start(fast(64 * KIB)).await.unwrap();
    let paced = TestOrigin::start(slow(512 * KIB, 256 * KIB)).await.unwrap();
    let long = TestOrigin::start(slow(2 * MIB, 128 * KIB)).await.unwrap();
    let h = Harness::start().await;
    let a = h.core.create_queue("Work", 2).await.unwrap();
    let b = h.core.create_queue("Night", 1).await.unwrap();
    assert!(h.core.set_queue_completion_action(QueueId(999), CompletionAction::Sleep).await.is_err(), "no such queue");
    h.core.set_queue_completion_action(a, CompletionAction::Sleep).await.unwrap();
    h.core.set_queue_completion_action(b, CompletionAction::Hibernate).await.unwrap();
    let mut events = h.core.subscribe_events();

    // Armed before it starts: a small download can finish at once.
    let a1 = h.add(&quick, "a1.bin", Some(a), false).await;
    h.core.set_download_completion_action(a1, CompletionAction::Exit).await.unwrap();
    let a2 = h.add(&paced, "a2.bin", Some(a), true).await;
    let b1 = h.add(&long, "b1.bin", Some(b), true).await;
    h.core.start_download(a1).await.unwrap();
    let due = |events: &mut tokio::sync::broadcast::Receiver<CoreEvent>| {
        let mut out = Vec::new();
        loop {
            match events.try_recv() {
                Ok(CoreEvent::CompletionDue { scope, action }) => out.push((scope, action)),
                Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => return out,
            }
        }
    };
    // Due once the download and its scan have settled: wait for it.
    async fn first_due(
        h: &Harness,
        events: &mut tokio::sync::broadcast::Receiver<CoreEvent>,
        due: impl Fn(&mut tokio::sync::broadcast::Receiver<CoreEvent>) -> Vec<(voltget_app_api::CompletionScope, CompletionAction)>,
    ) -> Vec<(voltget_app_api::CompletionScope, CompletionAction)> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            h.core.check_scoped_finished().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let got = due(events);
            if !got.is_empty() || Instant::now() >= deadline {
                return got;
            }
        }
    }

    h.wait(a1, Duration::from_secs(20), "a1 finishes", |s| s.state == DownloadState::Completed).await;
    let first = first_due(&h, &mut events, due).await;
    assert_eq!(first, vec![(CompletionScope::Download { id: a1 }, CompletionAction::Exit)], "the download's own action; its queue is still busy");
    assert!(h.core.set_download_completion_action(a1, CompletionAction::Sleep).await.is_err(), "a finished download cannot be armed");

    h.wait(a2, Duration::from_secs(20), "a2 finishes", |s| s.state == DownloadState::Completed).await;
    assert_eq!(first_due(&h, &mut events, due).await, vec![(CompletionScope::Queue { queue: a }, CompletionAction::Sleep)], "Work drained; Night is still running");
    assert_ne!(h.state(b1).await.state, DownloadState::Completed, "b1 is still running");
    assert_eq!(h.core.scoped_completion_actions(), vec![(CompletionScope::Queue { queue: b }, CompletionAction::Hibernate)]);
    assert_eq!(h.core.completion_action(), CompletionAction::None, "the global action is its own");

    // Fired once: checking again gives nothing.
    h.core.check_scoped_finished().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(due(&mut events).is_empty());

    // A queue that is deleted takes its action with it; nothing fires.
    h.core.cancel(b1).await.unwrap();
    h.core.delete_queue(b).await.unwrap();
    h.core.check_scoped_finished().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(due(&mut events).is_empty());
    assert!(h.core.scoped_completion_actions().is_empty());

    // Never carried across a restart.
    h.core.set_queue_completion_action(a, CompletionAction::Shutdown).await.unwrap();
    let h = h.restart().await;
    assert!(h.core.scoped_completion_actions().is_empty());
}

/// ENG-069 through the Core's own tick (nothing here calls
/// `check_scoped_finished`): Work's action fires once, only after its last
/// download; a queue whose only download is paused, one whose only download
/// cannot connect, and a deleted queue never fire.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_tick_fires_a_queue_action_only_when_that_queue_drains() {
    use voltget_app_api::CompletionScope;
    let quick = TestOrigin::start(fast(64 * KIB)).await.unwrap();
    // 8 s: still running two ticks after w1, which is seen some 2 s in (the
    // refused connection of x1 takes Windows that long on loopback, and the
    // add waits for it). As `slow` it took 4.1 s once the timer ran at 1 ms.
    let paced = TestOrigin::start(lasting(2 * MIB, 256 * KIB)).await.unwrap();
    let held = TestOrigin::start(slow(4 * MIB, 128 * KIB)).await.unwrap();
    let h = Harness::start().await;
    // One connection each, so a download runs at its origin's pace.
    h.core.set_acceleration(voltget_app_api::Acceleration::SingleConnection).await.unwrap();
    let work = h.core.create_queue("Work", 2).await.unwrap();
    let paused = h.core.create_queue("Paused", 1).await.unwrap();
    let broken = h.core.create_queue("Broken", 1).await.unwrap();
    let deleted = h.core.create_queue("Deleted", 1).await.unwrap();
    for (q, a) in [(work, CompletionAction::Sleep), (paused, CompletionAction::Hibernate), (broken, CompletionAction::Shutdown), (deleted, CompletionAction::Exit)] {
        h.core.set_queue_completion_action(q, a).await.unwrap();
    }
    let mut events = h.core.subscribe_events();
    let mut fired: Vec<(CompletionScope, CompletionAction, Instant)> = Vec::new();
    let drain = |events: &mut tokio::sync::broadcast::Receiver<CoreEvent>, fired: &mut Vec<_>| loop {
        match events.try_recv() {
            Ok(CoreEvent::CompletionDue { scope, action }) => fired.push((scope, action, Instant::now())),
            Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(_) => return,
        }
    };

    let w1 = h.add(&quick, "w1.bin", Some(work), true).await;
    let w2 = h.add(&paced, "w2.bin", Some(work), true).await;
    let p1 = h.add(&held, "p1.bin", Some(paused), true).await;
    let mut req = CreateDownloadRequest::new("http://127.0.0.1:1/nothing-listens.bin", "");
    req.file_name = Some("x1.bin".into());
    req.queue = Some(broken);
    let x1 = h.core.create_download(req).await.unwrap();
    let d1 = h.add(&held, "d1.bin", Some(deleted), true).await;
    h.core.pause(p1).await.unwrap();

    // w1 done, w2 still running: two ticks pass and Work does not fire.
    h.wait(w1, Duration::from_secs(20), "w1 finishes", |s| s.state == DownloadState::Completed).await;
    tokio::time::sleep(Duration::from_millis(2200)).await;
    drain(&mut events, &mut fired);
    assert_ne!(h.state(w2).await.state, DownloadState::Completed, "w2 must still be running for this to mean anything");
    assert!(fired.is_empty(), "fired before Work drained: {:?}", fired.iter().map(|f| (&f.0, &f.1)).collect::<Vec<_>>());

    // The queue Deleted goes, with its download still running.
    h.core.cancel(d1).await.unwrap();
    h.core.delete_queue(deleted).await.unwrap();

    h.wait(w2, Duration::from_secs(20), "w2 finishes", |s| s.state == DownloadState::Completed).await;
    let done = Instant::now();
    // Watched as it happens, within a tick or two of the last download;
    // then four more ticks.
    while done.elapsed() < Duration::from_secs(6) {
        drain(&mut events, &mut fired);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drain(&mut events, &mut fired);
    let got: Vec<_> = fired.iter().map(|(s, a, _)| (*s, a.clone())).collect();
    assert_eq!(got, vec![(CompletionScope::Queue { queue: work }, CompletionAction::Sleep)], "Work once, and nothing else");
    let after = fired[0].2.duration_since(done);
    assert!(after <= Duration::from_millis(2500), "fired {after:?} after the last download");
    assert_eq!(h.state(p1).await.state, DownloadState::Paused);
    assert_ne!(h.state(x1).await.state, DownloadState::Completed);
    // Still armed: Paused and Broken (their downloads never finished).
    let mut left = h.core.scoped_completion_actions();
    left.sort_by_key(|(s, _)| format!("{s:?}"));
    let mut want = vec![(CompletionScope::Queue { queue: paused }, CompletionAction::Hibernate), (CompletionScope::Queue { queue: broken }, CompletionAction::Shutdown)];
    want.sort_by_key(|(s, _)| format!("{s:?}"));
    assert_eq!(left, want);
}

// ── categories and folders ─────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn category_folders_apply_only_when_no_folder_was_chosen() {
    let origin = TestOrigin::start(fast(32 * KIB)).await.unwrap();
    let h = Harness::start().await;
    h.core.set_category_folders(true).await.unwrap();

    let mut req = CreateDownloadRequest::new(format!("{}?1", origin.file_url()), "");
    req.file_name = Some("Quarterly report.pdf".into());
    let doc = h.core.create_download(req).await.unwrap();
    let explicit_dir = h.downloads().join("chosen");
    let mut req = CreateDownloadRequest::new(format!("{}?2", origin.file_url()), explicit_dir.to_string_lossy());
    req.file_name = Some("installer.exe".into());
    let chosen = h.core.create_download(req).await.unwrap();
    let mut req = CreateDownloadRequest::new(format!("{}?3", origin.file_url()), "");
    req.file_name = Some("download".into());
    req.mime_hint = Some("video/mp4".into());
    let by_mime = h.core.create_download(req).await.unwrap();

    for id in [doc, chosen, by_mime] {
        h.wait(id, Duration::from_secs(10), "completes", |s| s.state == DownloadState::Completed).await;
    }
    let d = h.state(doc).await;
    assert_eq!((d.category.as_str(), PathBuf::from(&d.destination)), ("documents", h.downloads().join("Documents").join("Quarterly report.pdf")));
    let c = h.state(chosen).await;
    assert_eq!((c.category.as_str(), PathBuf::from(&c.destination)), ("applications", explicit_dir.join("installer.exe")));
    let v = h.state(by_mime).await;
    assert_eq!((v.category.as_str(), PathBuf::from(&v.destination)), ("video", h.downloads().join("Video").join("download")));

    // User categories are validated at the boundary.
    assert!(h.core.add_category(CategoryInput { name: "Evil".into(), extensions: vec!["x".into()], folder: Some("..\\..\\Windows".into()) }).await.is_err());
    let books = h.core.add_category(CategoryInput { name: "Books".into(), extensions: vec!["epub".into()], folder: Some("Library/Books".into()) }).await.unwrap();
    let mut req = CreateDownloadRequest::new(format!("{}?4", origin.file_url()), "");
    req.file_name = Some("novel.epub".into());
    let book = h.core.create_download(req).await.unwrap();
    h.wait(book, Duration::from_secs(10), "book completes", |s| s.state == DownloadState::Completed).await;
    let b = h.state(book).await;
    assert_eq!(b.category, books);
    assert_eq!(PathBuf::from(b.destination), h.downloads().join("Library").join("Books").join("novel.epub"));
    h.core.remove_category(&books).await.unwrap();
    assert_eq!(h.state(book).await.category, "documents", "re-detected when its category goes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_are_validated_at_the_boundary() {
    let h = Harness::start().await;
    assert!(h.core.set_download_dir(Some("relative\\folder".into())).await.is_err());
    assert!(h.core.set_download_dir(Some("C:\\x\u{0}y".into())).await.is_err());
    let other = h.dir.join("elsewhere");
    h.core.set_download_dir(Some(other.to_string_lossy().into_owned())).await.unwrap();
    assert_eq!(PathBuf::from(h.core.snapshot().await.default_download_dir), other);
    assert!(other.is_dir());

    for bad in [Some(0), Some(65)] {
        assert!(h.core.set_connection_ceiling(bad).await.is_err());
    }
    h.core.set_connection_ceiling(Some(8)).await.unwrap();

    for bad in [Some(0), Some(1), Some(u64::MAX)] {
        assert!(h.core.set_global_limit(bad).await.is_err(), "{bad:?}");
        assert!(h.core.set_queue_limit(QueueId::MAIN, bad).await.is_err(), "{bad:?}");
    }
    assert!(h.core.set_queue_limit(QueueId(42), None).await.is_err());
}

// ── batch ──────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_adds_what_it_can_and_explains_the_rest() {
    let origin = TestOrigin::start(fast(16 * KIB)).await.unwrap();
    let h = Harness::start().await;
    let existing = h.add(&origin, "existing.bin", None, false).await;
    let q = h.core.create_queue("Batch", 3).await.unwrap();
    let base = origin.file_url();
    let text = format!(
        "{base}?a\n\n{base}?b#frag\n{base}?a\njavascript:alert(1)\nfile:///C:/secret.txt\nhttp://user:pw@example.com/x\n{base}?existing.bin\nnot a url\n"
    );
    let result = h
        .core
        .create_batch(BatchRequest { text, destination_dir: String::new(), queue: Some(q), category: None, start: false, stream_lines: Vec::new(), patterns: false, browser: Vec::new(), policy: None })
        .await
        .unwrap();
    let outcomes: Vec<(u32, &BatchOutcome)> = result.items.iter().map(|i| (i.line, &i.outcome)).collect();
    // A login in a URL is accepted as a single Add accepts it (FP-13): moved
    // into the sealed login store, never kept in the URL or reported back.
    assert_eq!(result.added(), 3, "{outcomes:?}");
    assert!(matches!(outcomes[2], (4, BatchOutcome::DuplicateLine { line: 1 })));
    assert!(matches!(outcomes[3], (5, BatchOutcome::Invalid { reason: InvalidReason::UnsupportedScheme })));
    assert!(matches!(outcomes[4], (6, BatchOutcome::Invalid { reason: InvalidReason::UnsupportedScheme })));
    assert!(matches!(outcomes[5], (7, BatchOutcome::Added { .. })));
    assert!(matches!(outcomes[6], (8, BatchOutcome::AlreadyAdded { id }) if *id == existing));
    assert!(matches!(outcomes[7], (9, BatchOutcome::Invalid { reason: InvalidReason::NotAUrl })));
    let with_login = result.items.iter().find(|i| i.line == 7).unwrap();
    assert!(!with_login.url.contains("pw"), "{}", with_login.url);
    if let BatchOutcome::Added { id } = with_login.outcome {
        assert_eq!(h.state(id).await.url, "http://example.com/x", "the stored URL carries no login");
    }
    for item in &result.items {
        if let BatchOutcome::Added { id } = item.outcome {
            let s = h.state(id).await;
            assert_eq!((s.queue_id, s.state, s.waiting), (q, DownloadState::Queued, None), "added to the queue, not started");
            assert!(!s.url.contains('#'));
        }
    }
    assert!(h
        .core
        .create_batch(BatchRequest { text: "https://a.example/x".into(), destination_dir: "relative".into(), queue: None, category: None, start: false, stream_lines: Vec::new(), patterns: false, browser: Vec::new(), policy: None })
        .await
        .is_err());
    assert!(h
        .core
        .create_batch(BatchRequest { text: "https://a.example/x".into(), destination_dir: String::new(), queue: Some(QueueId(77)), category: None, start: false, stream_lines: Vec::new(), patterns: false, browser: Vec::new(), policy: None })
        .await
        .is_err());
}

/// FP-13: a single Add is held to the same placement rules as a batch, and
/// FTP and MMS addresses are accepted by a batch as by a single Add.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_add_and_batch_share_their_rules() {
    let h = Harness::start().await;
    let refused = |mut req: CreateDownloadRequest| {
        req.start_immediately = false;
        req
    };
    let mut req = CreateDownloadRequest::new("https://a.example/x.bin", "relative\\folder");
    assert!(h.core.create_download(refused(req.clone())).await.is_err(), "a relative folder");
    req.destination_dir = String::new();
    req.queue = Some(QueueId(77));
    assert!(h.core.create_download(refused(req.clone())).await.is_err(), "an unknown queue");
    req.queue = None;
    req.category = Some("no-such-category".into());
    assert!(h.core.create_download(refused(req.clone())).await.is_err(), "an unknown category");

    let text = "ftp://mirror.example/a.iso\nmms://media.example/b.wmv\nhttps://u:pw@c.example/c.zip\n";
    let result = h
        .core
        .create_batch(BatchRequest { text: text.into(), destination_dir: String::new(), queue: None, category: None, start: false, stream_lines: Vec::new(), patterns: false, browser: Vec::new(), policy: None })
        .await
        .unwrap();
    // The MMS line is accepted as a single Add would be — and, like a single
    // Add, refused with its reason when FFmpeg is not set up (this Core has
    // no media helpers).
    assert_eq!(result.added(), 2, "{:?}", result.items);
    let mms = result.items.iter().find(|i| i.line == 2).unwrap();
    assert!(matches!(&mms.outcome, BatchOutcome::Failed { message } if message.contains("FFmpeg")), "{:?}", mms.outcome);
    // And the duplicate rule is one rule: Add asks the Core, which answers as
    // a batch would — host case, default port, fragment and login ignored.
    let ftp = result.items.iter().find_map(|i| match i.outcome { BatchOutcome::Added { id } if i.line == 1 => Some(id), _ => None }).unwrap();
    assert_eq!(h.core.find_existing("FTP://MIRROR.example:21/a.iso#x").await, Some(ftp));
    let web = result.items.iter().find_map(|i| match i.outcome { BatchOutcome::Added { id } if i.line == 3 => Some(id), _ => None }).unwrap();
    assert_eq!(h.core.find_existing("https://other:login@c.example/c.zip").await, Some(web));
    assert_eq!(h.core.find_existing("https://c.example/other.zip").await, None);
}

/// FP-14 and FP-0 through the Core: Download Again repeats the request, and
/// Remove Completed forgets finished downloads while their files stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_again_repeats_the_request_and_remove_completed_keeps_files() {
    let origin = TestOrigin::start(fast(64 * KIB)).await.unwrap();
    let h = Harness::start().await;
    let q = h.core.create_queue("Night", 2).await.unwrap();
    let mut req = CreateDownloadRequest::new(format!("{}?again", origin.file_url()), "");
    req.file_name = Some("again.bin".into());
    req.queue = Some(q);
    req.category = Some("documents".into());
    req.priority = voltget_app_api::Priority::High;
    req.policy.limit_bps = Some(1_000_000);
    req.referer = Some("https://ref.example/page".into());
    let first = h.core.create_download(req).await.unwrap();
    h.wait(first, Duration::from_secs(30), "the first finishes", |s| s.state == DownloadState::Completed).await;
    let first_path = std::path::PathBuf::from(h.state(first).await.destination);

    let again = h.core.download_again(first).await.unwrap();
    h.wait(again, Duration::from_secs(30), "the second finishes", |s| s.state == DownloadState::Completed).await;
    let a = h.state(first).await;
    let b = h.state(again).await;
    assert_eq!((b.queue_id, b.category.as_str(), b.priority, b.limit_bps), (q, "documents", voltget_app_api::Priority::High, Some(1_000_000)));
    assert_eq!(std::path::Path::new(&b.destination).parent(), std::path::Path::new(&a.destination).parent());
    assert_ne!(b.destination, a.destination, "a new name beside the first, never over it");
    assert!(first_path.is_file(), "the first file is untouched");

    let removed = h.core.remove_completed().await.unwrap();
    assert_eq!(removed, 2);
    assert!(h.core.list_downloads().await.is_empty());
    assert!(first_path.is_file(), "Remove Completed keeps the files");
    assert!(std::path::Path::new(&b.destination).is_file());
}

// ── limits through the API ─────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_limit_paces_its_downloads_and_removing_it_releases_them() {
    let origin = TestOrigin::start(fast(16 * MIB)).await.unwrap();
    let h = Harness::start().await;
    let q = h.core.create_queue("Limited", 4).await.unwrap();
    h.core.set_queue_limit(q, Some(512 * KIB)).await.unwrap();
    let a = h.add(&origin, "la.bin", Some(q), true).await;
    let b = h.add(&origin, "lb.bin", Some(q), true).await;
    h.wait(a, Duration::from_secs(10), "a transfers", |s| s.downloaded_bytes > 0).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let start = h.state(a).await.downloaded_bytes + h.state(b).await.downloaded_bytes;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let end = h.state(a).await.downloaded_bytes + h.state(b).await.downloaded_bytes;
    let rate = (end - start) / 2;
    assert!(rate <= 700 * KIB, "two downloads in a 512 KiB/s queue moved {rate} B/s");
    assert!(rate >= 300 * KIB, "the limited downloads barely moved: {rate} B/s");

    h.core.set_queue_limit(q, None).await.unwrap();
    for id in [a, b] {
        h.wait(id, Duration::from_secs(15), "completes once the limit is removed", |s| s.state == DownloadState::Completed).await;
        assert_eq!(std::fs::read(h.state(id).await.destination).unwrap(), origin.body().as_ref());
    }
}

// ── proxy settings ─────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proxy_credentials_are_sealed_and_never_shown() {
    let h = Harness::start().await;
    let mut events = h.core.subscribe_events();
    for bad in [
        ProxyInput { kind: ProxyKind::Http, host: "http://proxy.example".into(), port: 8080, username: None, password: None, windows_sign_in: false, plain_http_via_get: false },
        ProxyInput { kind: ProxyKind::Http, host: "proxy.example".into(), port: 0, username: None, password: None, windows_sign_in: false, plain_http_via_get: false },
        ProxyInput { kind: ProxyKind::Socks5, host: "proxy example".into(), port: 1080, username: None, password: None, windows_sign_in: false, plain_http_via_get: false },
        ProxyInput { kind: ProxyKind::Http, host: "proxy.example".into(), port: 8080, username: Some("a:b".into()), password: None, windows_sign_in: false, plain_http_via_get: false },
    ] {
        assert!(h.core.set_proxy(Some(bad)).await.is_err());
    }
    let secret = "correct-horse-battery-staple";
    h.core
        .set_proxy(Some(ProxyInput { kind: ProxyKind::Http, host: "Proxy.Example".into(), port: 3128, username: Some("alice".into()), password: Some(secret.into()), windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    assert!(matches!(events.recv().await, Ok(CoreEvent::ConfigurationChanged)));
    let shown = serde_json::to_string(&h.core.snapshot().await).unwrap();
    assert!(!shown.contains(secret));
    let p = h.core.snapshot().await.settings.proxy.unwrap();
    assert_eq!((p.host.as_str(), p.port, p.username.as_deref(), p.has_password), ("proxy.example", 3128, Some("alice"), true));

    let h = h.restart().await;
    let store = std::fs::read_to_string(h.dir.join("state").join("voltget-jobs.json")).unwrap();
    assert!(!store.contains(secret), "the password is sealed on disk");
    assert!(h.core.snapshot().await.settings.proxy.unwrap().has_password);
    // Same account, no new password: kept. Different account: dropped.
    h.core
        .set_proxy(Some(ProxyInput { kind: ProxyKind::Http, host: "proxy.example".into(), port: 3128, username: Some("alice".into()), password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    assert!(h.core.snapshot().await.settings.proxy.unwrap().has_password);
    h.core
        .set_proxy(Some(ProxyInput { kind: ProxyKind::Http, host: "other.example".into(), port: 3128, username: Some("alice".into()), password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    assert!(!h.core.snapshot().await.settings.proxy.unwrap().has_password);
    h.core.set_proxy(None).await.unwrap();
    assert!(h.core.snapshot().await.settings.proxy.is_none());
}

/// Run-2 lead 1: a link the browser sent into Add Batch is a page's choice,
/// so it may not reach this computer, while the same address typed into the
/// batch by the user is theirs and downloads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batchs_browser_link_is_asked_for_as_a_pages_link() {
    use voltget_app_api::batch::BatchBrowserLink;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let typed_origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let h = Harness::start().await;
    let batch = |text: String, browser: Vec<BatchBrowserLink>| BatchRequest { text, destination_dir: String::new(), queue: None, category: None, start: true, stream_lines: Vec::new(), patterns: false, browser, policy: None };
    let added = |r: &voltget_app_api::batch::BatchResult| r.items.iter().find_map(|i| match i.outcome { BatchOutcome::Added { id } => Some(id), _ => None }).unwrap();

    let link = BatchBrowserLink { url: origin.file_url(), referrer: Some("https://site.example/p".into()), cookie: None, user_agent: Some("Browser/1".into()), browser: Some("Chrome".into()), private: false };
    let result = h.core.create_batch(batch(origin.file_url(), vec![link])).await.unwrap();
    let from_page = added(&result);
    h.wait(from_page, Duration::from_secs(30), "the refusal", |s| s.state == DownloadState::Failed).await;
    assert!(origin.stats().requests().is_empty(), "a page's link reached this computer");

    let result = h.core.create_batch(batch(typed_origin.file_url(), Vec::new())).await.unwrap();
    let typed = added(&result);
    h.wait(typed, Duration::from_secs(30), "completion", |s| s.state == DownloadState::Completed).await;
    assert!(!typed_origin.stats().requests().is_empty());
}

/// F04: the limits chosen for a batch or a pattern are every item's, as they
/// are a single add's: on a phone, "not on mobile data" above all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batchs_limits_are_every_items_of_a_pattern() {
    let h = Harness::start().await;
    let mut policy = voltget_app_api::DownloadPolicy { limit_bps: Some(300_000), ..Default::default() };
    policy.interfaces.exclude_metered = true;
    let request = BatchRequest { text: "https://a.example/f[1-3].bin".into(), destination_dir: String::new(), queue: None, category: None, start: false, stream_lines: Vec::new(), patterns: true, browser: Vec::new(), policy: Some(policy) };
    // As the phone sends it, and as a caller from before the field does.
    let sent: BatchRequest = serde_json::from_value(serde_json::to_value(&request).unwrap()).unwrap();
    let before: BatchRequest = serde_json::from_str(r#"{"text":"https://a.example/plain.bin","start":false}"#).unwrap();
    assert_eq!(before.policy, None);
    let result = h.core.create_batch(sent).await.unwrap();
    assert_eq!(result.added(), 3);
    h.core.create_batch(before).await.unwrap();
    h.core.shutdown().await.unwrap();
    let store: serde_json::Value = serde_json::from_slice(&std::fs::read(h.dir.join("state").join("voltget-jobs.json")).unwrap()).unwrap();
    for job in store["jobs"].as_array().unwrap() {
        let r = &job["request"];
        let pattern = !r["url"].as_str().unwrap().contains("plain");
        assert_eq!(r["policy"]["limit_bps"].as_u64(), pattern.then_some(300_000), "{r}");
        assert_eq!(r["policy"]["interfaces"]["exclude_metered"], pattern, "{r}");
    }
}
