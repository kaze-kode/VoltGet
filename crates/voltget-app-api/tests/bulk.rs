// SPDX-License-Identifier: AGPL-3.0-only
//! Pause All / Resume All, the destination preview, and category folders —
//! the Core commands behind the desktop's global actions and the Add
//! Download window.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, MediaKind, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(931),
        ipv6_if_index: 931,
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

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("voltget-bulk-test-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        Self { core: VoltGetCore::start(cfg).await.unwrap(), dir }
    }

    async fn state(&self, id: DownloadId) -> DownloadState {
        self.core.get_download(id).await.unwrap().summary.state
    }

    async fn wait(&self, id: DownloadId, want: DownloadState) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.state(id).await != want {
            assert!(Instant::now() < deadline, "never reached {want:?}; is {:?}", self.state(id).await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A directory owned by a test that builds its own Core rather than the
/// harness: removed when the test ends, passed or failed.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn slow(size: usize) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    b.throttle_bps = Some(64 * 1024);
    b
}

/// RC2 issue 04: the Core times a transfer while it runs (not only once a
/// run has ended), counts the bytes it moved in exactly that time, and keeps
/// the fastest it went.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_is_timed_counted_and_peaked_while_it_runs_and_after() {
    let h = Harness::start().await;
    let size: u64 = 384 * 1024;
    let origin = TestOrigin::start(slow(size as usize)).await.unwrap();
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    h.wait(id, DownloadState::Downloading).await;
    let deadline = Instant::now() + Duration::from_secs(20);
    let first = loop {
        let d = h.core.get_download(id).await.unwrap();
        if d.summary.state == DownloadState::Downloading && d.transfer_millis.is_some_and(|m| m >= 300) {
            break d;
        }
        assert!(Instant::now() < deadline, "the first run's time never showed: {:?}", d.transfer_millis);
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let started = first.run_started_unix_ms.expect("a run going on says when it began");
    assert!(first.transfer_bytes.is_some_and(|b| b <= size), "{:?}", first.transfer_bytes);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let later = h.core.get_download(id).await.unwrap();
    if later.summary.state == DownloadState::Downloading {
        assert_eq!(later.run_started_unix_ms, Some(started), "the same run");
        assert!(later.transfer_millis > first.transfer_millis, "{:?} then {:?}", first.transfer_millis, later.transfer_millis);
    }

    h.wait(id, DownloadState::Completed).await;
    let done = h.core.get_download(id).await.unwrap();
    assert_eq!(done.run_started_unix_ms, None, "nothing runs any more");
    let millis = done.transfer_millis.expect("the run was timed");
    let bytes = done.transfer_bytes.expect("an HTTP run counts what it moved");
    assert!(bytes > 0 && bytes <= size, "moved {bytes} of {size}");
    assert!(millis >= first.transfer_millis.unwrap());
    assert!(done.peak_bps.is_some_and(|p| p > 0), "{:?}", done.peak_bps);
    assert!(!done.throughput.is_empty(), "the run's throughput is kept for a window opened now");
    // Ended: the numbers no longer move.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let again = h.core.get_download(id).await.unwrap();
    assert_eq!((again.transfer_millis, again.transfer_bytes, again.peak_bps), (Some(millis), Some(bytes), done.peak_bps));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_all_pauses_what_runs_and_leaves_download_later_alone() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(8 * 1024 * 1024)).await.unwrap();
    let running = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let mut later = CreateDownloadRequest::new(origin.file_url(), "");
    later.start_immediately = false;
    let later = h.core.create_download(later).await.unwrap();
    h.wait(running, DownloadState::Downloading).await;

    assert_eq!(h.core.pause_all().await.unwrap(), 1);
    h.wait(running, DownloadState::Paused).await;
    assert_eq!(h.state(later).await, DownloadState::Queued, "added for later stays for later");

    assert_eq!(h.core.resume_all().await.unwrap(), 1);
    h.wait(running, DownloadState::Downloading).await;
    assert_eq!(h.state(later).await, DownloadState::Queued);
    h.core.pause_all().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_all_respects_a_stopped_queue() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(4 * 1024 * 1024)).await.unwrap();
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    h.wait(id, DownloadState::Downloading).await;
    h.core.pause_all().await.unwrap();
    h.wait(id, DownloadState::Paused).await;
    h.core.stop_queue(voltget_app_api::queues::QueueId::MAIN).await.unwrap();
    h.core.resume_all().await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let d = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(d.state, DownloadState::Queued, "wanted, but its queue is stopped");
    assert!(d.waiting.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_preview_is_what_creation_then_does() {
    let h = Harness::start().await;
    let downloads = h.dir.join("downloads");
    std::fs::write(downloads.join("report.pdf"), b"existing").unwrap();
    let mut req = CreateDownloadRequest::new("https://example.invalid/report.pdf".to_string(), "");
    req.start_immediately = false;

    let p = h.core.preview_destination(&req).await;
    assert_eq!(p.file_name, "report (1).pdf");
    assert!(p.renamed);
    assert_eq!(p.category, "documents");
    assert_eq!(PathBuf::from(&p.folder), downloads);
    // Nothing was created by looking.
    assert!(h.core.list_downloads().await.is_empty());

    let id = h.core.create_download(req.clone()).await.unwrap();
    let d = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(PathBuf::from(d.destination), downloads.join("report (1).pdf"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn category_folders_follow_the_organise_switch() {
    let h = Harness::start().await;
    let downloads = h.dir.join("downloads");
    assert_eq!(h.core.category_folder("video").await, downloads, "organising is off by default");
    h.core.set_category_folders(true).await.unwrap();
    assert_eq!(h.core.category_folder("video").await, downloads.join("Video"));
    assert_eq!(h.core.category_folder("other").await, downloads);
    let req = CreateDownloadRequest::new("https://example.invalid/clip.mkv".to_string(), "");
    assert_eq!(PathBuf::from(h.core.preview_destination(&req).await.folder), downloads.join("Video"));
}

fn batch(text: String) -> voltget_app_api::batch::BatchRequest {
    voltget_app_api::batch::BatchRequest { text, destination_dir: String::new(), queue: None, category: None, start: false, stream_lines: Vec::new(), patterns: false, browser: Vec::new(), policy: None }
}

/// Audit close-out: Batch creates a stream download for the lines the caller
/// recognised as manifests, and a plain file for every other line — the same
/// outcome Add Download gives for one manifest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_creates_the_manifest_lines_as_streams_and_the_rest_as_files() {
    let h = Harness::start().await;
    let text = "https://example.invalid/a.zip\nhttps://example.invalid/show/master.m3u8\nhttps://example.invalid/d/concert.mpd\n";
    // Lines 2 and 3, as the Batch window counts them.
    let req = voltget_app_api::batch::BatchRequest { stream_lines: vec![2, 3], ..batch(text.into()) };
    let r = h.core.create_batch(req).await.unwrap();
    assert_eq!(r.added(), 3);

    let mut media: Vec<(String, Option<MediaKind>)> = h.core.list_downloads().await.into_iter().map(|d| (d.url, d.media)).collect();
    media.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        media,
        vec![
            ("https://example.invalid/a.zip".to_string(), None),
            ("https://example.invalid/d/concert.mpd".to_string(), Some(MediaKind::Stream)),
            ("https://example.invalid/show/master.m3u8".to_string(), Some(MediaKind::Stream)),
        ]
    );
}

#[tokio::test]
async fn a_batch_is_written_once_and_survives_a_restart() {
    let dir = std::env::temp_dir().join(format!("voltget-bulk-batch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // Owned from here: the directory goes even if an assertion below fails.
    let _scratch = Scratch(dir.clone());
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    let cfg = || {
        let mut c = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        c.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        c
    };
    let core = VoltGetCore::start(cfg()).await.unwrap();
    // Every line has the same file name: the batch still gives each its own path.
    let text: String = (0..300).map(|i| format!("https://example.invalid/{i}/file.bin\n")).collect();
    let r = core.create_batch(batch(text)).await.unwrap();
    assert_eq!(r.added(), 300);
    let mut paths: Vec<String> = core.list_downloads().await.into_iter().map(|d| d.destination).collect();
    paths.sort();
    paths.dedup();
    assert_eq!(paths.len(), 300, "every download has its own destination");
    core.shutdown().await.unwrap();

    let again = VoltGetCore::start(cfg()).await.unwrap();
    assert_eq!(again.list_downloads().await.len(), 300, "the batch is on disk");
    again.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_batch_that_could_not_be_written_leaves_nothing_behind() {
    let h = Harness::start().await;
    let state = h.dir.join("state");
    tokio::fs::remove_dir_all(&state).await.unwrap();
    tokio::fs::write(&state, b"not a directory").await.unwrap();
    let r = h.core.create_batch(batch("https://example.invalid/a.zip\nhttps://example.invalid/b.zip\n".into())).await.unwrap();
    assert_eq!(r.added(), 0);
    assert!(r.items.iter().all(|i| matches!(i.outcome, voltget_app_api::batch::BatchOutcome::Failed { .. })));
    assert!(h.core.list_downloads().await.is_empty(), "nothing unsaved may exist");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn starting_a_download_by_hand_does_not_override_a_stopped_queue() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(256 * 1024)).await.unwrap();
    let main = voltget_app_api::queues::QueueId::MAIN;
    h.core.stop_queue(main).await.unwrap();

    let mut later = CreateDownloadRequest::new(origin.file_url(), "");
    later.start_immediately = false;
    let id = h.core.create_download(later).await.unwrap();
    // Download Later: in its queue, not wanted, not waiting for anything.
    let d = h.core.get_download(id).await.unwrap().summary;
    assert_eq!((d.state, d.waiting), (DownloadState::Queued, None));

    // Start by hand: wanted now, but its queue is stopped, so it waits and
    // says why. The stop is the queue's decision, not overruled per row.
    h.core.start_download(id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let d = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(d.state, DownloadState::Queued);
    assert_eq!(d.waiting, Some(voltget_app_api::queues::WaitReason::QueueStopped));
    assert_eq!(d.downloaded_bytes, 0, "nothing transferred while the queue is stopped");

    // Starting the queue releases it.
    h.core.start_queue(main).await.unwrap();
    h.wait(id, DownloadState::Completed).await;
}

/// Every configuration edit a tool window makes lands in the snapshot the
/// shell resynchronises from, and says so with one `configuration_changed`.
#[tokio::test]
async fn configuration_edits_reach_the_snapshot_and_announce_themselves() {
    use voltget_app_api::categories::CategoryInput;
    use voltget_app_api::schedule::{ScheduleAction, ScheduleRuleInput};
    use voltget_app_api::CoreEvent;

    let h = Harness::start().await;
    let mut events = h.core.subscribe_events();
    let changed = |events: &mut tokio::sync::broadcast::Receiver<CoreEvent>| {
        let mut n = 0;
        while let Ok(e) = events.try_recv() {
            if e == CoreEvent::ConfigurationChanged {
                n += 1;
            }
        }
        n
    };

    let q = h.core.create_queue("Night", 2).await.unwrap();
    h.core.rename_queue(q, "Overnight").await.unwrap();
    let rule = h
        .core
        .add_schedule_rule(ScheduleRuleInput { queue: q, action: ScheduleAction::StartQueue, days: [true; 7], minute: 60, enabled: true, date: None })
        .await
        .unwrap();
    h.core
        .update_schedule_rule(rule, ScheduleRuleInput { queue: q, action: ScheduleAction::StopQueue, days: [false, false, false, false, false, true, true], minute: 420, enabled: true, date: None })
        .await
        .unwrap();
    let books = h.core.add_category(CategoryInput { name: "Books".into(), extensions: vec!["epub".into()], folder: Some("Books".into()) }).await.unwrap();
    h.core.update_category(&books, CategoryInput { name: "Library".into(), extensions: vec!["epub".into(), "mobi2".into()], folder: Some("Reading/Library".into()) }).await.unwrap();
    assert_eq!(changed(&mut events), 6, "one announcement per edit");

    let snap = h.core.snapshot().await;
    assert_eq!(snap.queues.iter().find(|x| x.id == q).unwrap().name, "Overnight");
    let r = snap.schedule.iter().find(|x| x.rule.id == rule).unwrap();
    assert_eq!((r.rule.action, r.rule.minute, r.rule.days), (ScheduleAction::StopQueue, 420, [false, false, false, false, false, true, true]));
    let c = snap.categories.iter().find(|x| x.id == books).unwrap();
    assert_eq!((c.name.as_str(), c.folder.as_deref(), c.default_folder.as_deref()), ("Library", Some("Reading/Library"), Some("Library")));

    // A download filed under Library by choice; removing the category makes
    // it automatic again rather than leaving a choice nobody can see.
    let mut named = Behaviour::serving(Behaviour::pseudo_random(16 * 1024));
    named.content_disposition = Some("attachment; filename=\"clip.mkv\"".into());
    let origin = TestOrigin::start(named).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.start_immediately = false;
    req.category = Some(books.clone());
    let id = h.core.create_download(req).await.unwrap();
    h.core.remove_schedule_rule(rule).await.unwrap();
    h.core.remove_category(&books).await.unwrap();
    let snap = h.core.snapshot().await;
    assert!(snap.schedule.iter().all(|x| x.rule.id != rule));
    assert!(snap.categories.iter().all(|x| x.id != books));
    assert_eq!(h.core.get_download(id).await.unwrap().summary.category, "other");
    h.core.start_download(id).await.unwrap();
    h.wait(id, DownloadState::Completed).await;
    assert_eq!(h.core.get_download(id).await.unwrap().summary.category, "video", "automatic again, so the origin's name decides");
}

/// Cancel All is the Core's decision: it cancels what the engine is working
/// on and nothing else, and never more than the user confirmed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_all_cancels_only_active_downloads_the_user_confirmed() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(8 * 1024 * 1024)).await.unwrap();
    let small = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(4096))).await.unwrap();
    let main = voltget_app_api::queues::QueueId::MAIN;
    h.core.set_queue_max_active(main, 8).await.unwrap();

    // Finished: stays finished.
    let done = h.core.create_download(CreateDownloadRequest::new(small.file_url(), "")).await.unwrap();
    h.wait(done, DownloadState::Completed).await;
    let completed_details = h.core.get_download(done).await.unwrap();
    assert!(completed_details.transfer_millis.is_some(), "the Core timed the run");
    assert!(completed_details.completed_at_unix.is_some());

    // Two transferring.
    let a = h.core.create_download(CreateDownloadRequest::new(origin.url("/a.bin"), "")).await.unwrap();
    let b = h.core.create_download(CreateDownloadRequest::new(origin.url("/b.bin"), "")).await.unwrap();
    // Paused with data on disk: parked on purpose, not active.
    let paused = h.core.create_download(CreateDownloadRequest::new(origin.url("/p.bin"), "")).await.unwrap();
    for id in [a, b, paused] {
        h.wait(id, DownloadState::Downloading).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.core.pause(paused).await.unwrap();
    h.wait(paused, DownloadState::Paused).await;
    let paused_file = PathBuf::from(h.core.get_download(paused).await.unwrap().summary.destination);
    // Download Later: never started.
    let mut later = CreateDownloadRequest::new(origin.url("/later.bin"), "");
    later.start_immediately = false;
    let later = h.core.create_download(later).await.unwrap();
    // Wanted, but waiting in a stopped queue.
    let side = h.core.create_queue("Side", 2).await.unwrap();
    h.core.stop_queue(side).await.unwrap();
    let mut waiting = CreateDownloadRequest::new(origin.url("/w.bin"), "");
    waiting.queue = Some(side);
    let waiting = h.core.create_download(waiting).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut candidates = h.core.cancel_all_candidates().await;
    candidates.sort();
    assert_eq!(candidates, vec![a, b], "only what the engine is working on");

    // A download that starts after the user confirmed is not in the list and
    // must survive.
    let late = h.core.create_download(CreateDownloadRequest::new(origin.url("/late.bin"), "")).await.unwrap();
    h.wait(late, DownloadState::Downloading).await;

    // Stale or ineligible ids in the list are ignored; duplicates count once.
    let a_file = PathBuf::from(h.core.get_download(a).await.unwrap().summary.destination);
    let a_part = h.core.partial_file(a).await.unwrap();
    let paused_part = h.core.partial_file(paused).await.unwrap();
    let n = h.core.cancel_all(&[a, b, a, paused, later, done, waiting, DownloadId(9999)]).await.unwrap();
    assert_eq!(n, 2);
    h.wait(a, DownloadState::Cancelled).await;
    h.wait(b, DownloadState::Cancelled).await;
    assert!(!a_file.exists(), "cancel discards partial data");
    assert!(!a_part.exists(), "including its part file");

    assert_eq!(h.state(late).await, DownloadState::Downloading, "started after the confirmation");
    assert_eq!(h.state(paused).await, DownloadState::Paused);
    assert!(paused_part.exists(), "a paused download keeps its data");
    assert!(!paused_file.exists(), "in its part file: the final name only ever holds a finished file");
    assert_eq!(h.state(later).await, DownloadState::Queued);
    assert_eq!(h.core.get_download(later).await.unwrap().summary.waiting, None, "still for later");
    assert_eq!(h.state(waiting).await, DownloadState::Queued);
    assert_eq!(h.state(done).await, DownloadState::Completed);
    // Configuration is untouched.
    let snap = h.core.snapshot().await;
    assert!(snap.queues.iter().any(|q| q.id == side && !q.running));
    assert_eq!(snap.queues.iter().find(|q| q.id == main).unwrap().max_active, 8);

    // Nothing active left to cancel but `late`, which was never confirmed.
    assert_eq!(h.core.cancel_all(&[a, b]).await.unwrap(), 0);
    h.core.pause_all().await.unwrap();
}
