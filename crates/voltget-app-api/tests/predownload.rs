// SPDX-License-Identifier: AGPL-3.0-only
//! RC2 issue 12: downloading while Add Download is open.
//!
//! With the setting on, the dialog's download runs at once, hidden, into the
//! staging folder; Download Now goes on from it (or publishes it, when every
//! byte is in) without fetching any byte again; Cancel, Download Later and
//! the setting turned off stop it and delete what it staged. With the
//! setting off (the default) nothing of the file is fetched before Download
//! Now. Every finished file is compared with the origin's byte for byte.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use voltget_app_api::journal::{EventKind, JournalQuery};
use voltget_app_api::{CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: usize = 1024 * 1024;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(935),
        ipv6_if_index: 935,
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

fn scratch() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!("voltget-predownload-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    dir
}

async fn core_in(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    VoltGetCore::start(cfg).await.unwrap()
}

impl Harness {
    async fn start(on: bool) -> Self {
        let dir = scratch();
        let core = core_in(&dir).await;
        if on {
            core.set_predownload(true).await.unwrap();
        }
        Self { core, dir }
    }

    /// The dialog: probe, then begin with what the probe found.
    async fn begin(&self, url: &str) -> voltget_app_api::ApiResult<DownloadId> {
        let info = self.core.probe_url(url).await?;
        let mut req = CreateDownloadRequest::new(url.to_string(), "");
        req.size_hint = info.size;
        req.mime_hint = info.content_type;
        self.core.begin_predownload(req).await
    }

    async fn until(&self, id: DownloadId, what: &str, f: impl Fn(&voltget_app_api::PreDownloadStatus) -> bool) -> voltget_app_api::PreDownloadStatus {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let s = self.core.predownload_status(id).await.unwrap_or_else(|| panic!("{what}: no longer a pre-download"));
            if f(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "{what}: never; last {s:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn settle(&self, id: DownloadId) -> voltget_app_api::DownloadSummary {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let s = self.core.get_download(id).await.unwrap().summary;
            if matches!(s.state, DownloadState::Completed | DownloadState::Failed) {
                return s;
            }
            assert!(Instant::now() < deadline, "never settled; is {:?}", s.state);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn downloads_dir_empty(&self) -> bool {
        std::fs::read_dir(self.dir.join("downloads")).unwrap().next().is_none()
    }

    /// Every staged payload and resume folder in the data folder.
    fn staged(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for sub in ["staging", "downloads"] {
            if let Ok(rd) = std::fs::read_dir(self.dir.join("state").join(sub)) {
                out.extend(rd.flatten().map(|e| e.path()));
            }
        }
        out
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn served(origin: &TestOrigin) -> u64 {
    origin.stats().body_bytes_sent.load(Ordering::Relaxed)
}

/// A 16 MiB file served at 8 MiB/s: about two seconds of transfer.
async fn paced(size: usize) -> TestOrigin {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    b.throttle_bps = Some(8 * MIB as u64);
    b.origin_capacity_bps = Some(8 * MIB as u64);
    TestOrigin::start(b).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn off_by_default_nothing_of_the_file_is_fetched_before_download_now() {
    let h = Harness::start(false).await;
    assert!(!h.core.predownload_enabled().await, "off unless the user turns it on");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(8 * MIB))).await.unwrap();
    assert!(h.begin(&origin.file_url()).await.is_err(), "refused while off");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(served(&origin), 1, "the probe's byte only: no prefetch either");
    assert_eq!(h.core.prefetched_bytes(), 0);
    assert!(h.downloads_dir_empty());
    h.core.release_probe(&origin.file_url());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_now_after_1_25_and_75_percent_goes_on_without_fetching_a_byte_again() {
    for pct in [1u64, 25, 75] {
        let h = Harness::start(true).await;
        let size = 16 * MIB;
        let origin = paced(size).await;
        let mut events = h.core.subscribe_events();
        let id = h.begin(&origin.file_url()).await.unwrap();
        let at = h.until(id, "partly in", |s| s.downloaded_bytes * 100 >= size as u64 * pct).await;
        assert!(!at.transfer_done);
        assert!(h.core.list_downloads().await.is_empty(), "{pct}%: hidden before Download Now");
        assert!(h.downloads_dir_empty(), "{pct}%: nothing at the destination before Download Now");
        let before = h.core.predownload_status(id).await.unwrap().downloaded_bytes;
        while let Ok(e) = events.try_recv() {
            let about = match &e {
                CoreEvent::DownloadCreated(s) => Some(s.id),
                CoreEvent::DownloadProgress(p) => Some(p.id),
                CoreEvent::DownloadStateChanged { id, .. } => Some(*id),
                _ => None,
            };
            assert_ne!(about, Some(id), "{pct}%: no event about a hidden pre-download: {e:?}");
        }
        let committed = Instant::now();
        assert_eq!(h.core.commit_predownload(id, CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap(), id);
        assert_eq!(h.core.list_downloads().await.len(), 1, "{pct}%: listed once Download Now");
        let after = h.core.get_download(id).await.unwrap().summary.downloaded_bytes;
        assert!(after >= before, "{pct}%: Download Now keeps every staged byte ({before} -> {after})");
        let s = h.settle(id).await;
        assert_eq!(s.state, DownloadState::Completed, "{pct}%: {:?}", s.error);
        assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref(), "{pct}%: byte for byte");
        let total = served(&origin);
        // What each range past the start asked for before itself (B-42): one
        // fixed length a download.
        let ranges = origin.stats().requests().iter().filter(|r| r.range.as_deref().is_some_and(|v| !v.starts_with("bytes=0-"))).count() as u64;
        let compared = ranges * voltget_core::session::opening_bytes(size as u64);
        // The probe's byte and the file once; the engine's own straggler cuts
        // may fetch a little twice, as in any download, never the staged part.
        assert!(total <= compared + size as u64 + 1 + size as u64 / 50, "{pct}%: {total} body bytes served for a {size}-byte file");
        eprintln!("pct={pct} served={total} size={size} commit_to_done_ms={}", committed.elapsed().as_millis());
        assert!(h.staged().iter().all(|p| !p.to_string_lossy().ends_with(".part")), "{pct}%: no staged payload left");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_now_after_the_whole_file_is_in_publishes_it_without_asking_again() {
    let h = Harness::start(true).await;
    let size = 8 * MIB;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(size))).await.unwrap();
    let id = h.begin(&origin.file_url()).await.unwrap();
    let s = h.until(id, "all in", |s| s.transfer_done).await;
    assert_eq!(s.downloaded_bytes, size as u64);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(h.downloads_dir_empty(), "held before taking a name");
    // Every byte in and checked, held at the gate before it takes a name:
    // finishing (RC2 issue 11), so Verifying, never Completed.
    assert_eq!(h.core.predownload_status(id).await.unwrap().state, DownloadState::Verifying, "held at the gate, not completed");
    let (served_before, requests_before) = (served(&origin), origin.stats().requests().len());
    let t = Instant::now();
    let commit_unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    h.core.commit_predownload(id, CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let done = h.settle(id).await;
    let publish_ms = t.elapsed().as_millis();
    assert_eq!(done.state, DownloadState::Completed);
    assert!(std::fs::read(&done.destination).unwrap() == origin.body().as_ref());
    assert_eq!(served(&origin), served_before, "nothing fetched again");
    assert_eq!(origin.stats().requests().len(), requests_before, "not even a request");
    assert!(publish_ms < 3000, "published in {publish_ms} ms");
    eprintln!("finalize_after_download_now_ms={publish_ms}");

    // Its run began in the Add window, unseen; Download Now came with every
    // byte in, so the first state anyone saw was Verifying. It still started
    // (review D2): the record has the run's start, before Download Now, and
    // the journal says Started before its verification.
    let d = h.core.get_download(id).await.unwrap();
    // The wait at the gate (at least the 300 ms above) is not finishing: it
    // finished from Download Now on (review D3).
    let finish = d.finishing_millis.expect("its finishing was timed");
    assert!(finish <= publish_ms as u64 + 50, "finishing {finish} ms, Download Now to done {publish_ms} ms");
    let start = d.started_at_unix.expect("the record's start");
    assert!(start <= commit_unix, "started {start}, before Download Now at {commit_unix}");
    let deadline = Instant::now() + Duration::from_secs(10);
    let kinds = loop {
        let events = h.core.journal(JournalQuery { download: Some(id.0), ..Default::default() }).await;
        let kinds: Vec<EventKind> = events.iter().rev().map(|e| e.kind).collect();
        if kinds.contains(&EventKind::Completed) || Instant::now() > deadline {
            break kinds;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let at = |k: EventKind| kinds.iter().position(|x| *x == k);
    let started = at(EventKind::Started).unwrap_or_else(|| panic!("Started in the journal: {kinds:?}"));
    let verifying = at(EventKind::VerificationStarted).unwrap_or_else(|| panic!("VerificationStarted: {kinds:?}"));
    assert!(started < verifying && verifying < at(EventKind::Completed).expect("Completed"), "{kinds:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_now_publishes_under_the_name_and_folder_chosen_at_the_end() {
    let h = Harness::start(true).await;
    let origin = paced(4 * MIB).await;
    let id = h.begin(&origin.file_url()).await.unwrap();
    h.until(id, "started", |s| s.downloaded_bytes > 0).await;
    let other = h.dir.join("downloads").join("chosen");
    let mut placed = CreateDownloadRequest::new(origin.file_url(), other.to_string_lossy().into_owned());
    placed.file_name = Some("renamed.bin".into());
    h.core.commit_predownload(id, placed).await.unwrap();
    let s = h.settle(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(Path::new(&s.destination), other.join("renamed.bin"));
    assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_download_is_refused_and_the_pre_download_kept() {
    let h = Harness::start(true).await;
    let origin = paced(4 * MIB).await;
    let id = h.begin(&origin.file_url()).await.unwrap();
    let mut other = CreateDownloadRequest::new(origin.url("/elsewhere.bin"), "");
    other.file_name = Some("x.bin".into());
    assert!(h.core.commit_predownload(id, other).await.is_err());
    let mut with_cookie = CreateDownloadRequest::new(origin.file_url(), "");
    with_cookie.cookie = Some("sid=other".into());
    assert!(h.core.commit_predownload(id, with_cookie).await.is_err(), "another login is another download");
    assert!(h.core.predownload_status(id).await.is_some());
    h.core.discard_predownload(id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_during_and_after_the_transfer_stops_it_and_deletes_everything_it_staged() {
    for after_done in [false, true] {
        let h = Harness::start(true).await;
        let size = 16 * MIB;
        let origin = if after_done { TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(size))).await.unwrap() } else { paced(size).await };
        let id = h.begin(&origin.file_url()).await.unwrap();
        if after_done {
            h.until(id, "all in", |s| s.transfer_done).await;
        } else {
            h.until(id, "a quarter in", |s| s.downloaded_bytes * 4 >= size as u64).await;
        }
        let t = Instant::now();
        let cleanup = h.core.discard_predownload(id).await.unwrap();
        let stop_ms = t.elapsed().as_millis();
        assert!(cleanup.left_behind.is_empty(), "after_done {after_done}: {:?}", cleanup.left_behind);
        assert!(!cleanup.aborted);
        assert!(cleanup.discarded_bytes > 0);
        assert!(stop_ms < 2000, "stopped in {stop_ms} ms");
        assert!(h.core.get_download(id).await.is_none(), "the record is gone");
        assert!(h.core.predownloads().await.is_empty());
        assert!(h.staged().is_empty(), "after_done {after_done}: staged data left: {:?}", h.staged());
        assert!(h.downloads_dir_empty());
        let s1 = served(&origin);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(served(&origin), s1, "after_done {after_done}: no transfer goes on after Cancel");
        eprintln!("after_done={after_done} cancel_ms={stop_ms} discarded={}", cleanup.discarded_bytes);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_later_keeps_the_task_and_no_byte_of_the_file() {
    for after_done in [false, true] {
        let h = Harness::start(true).await;
        let size = 8 * MIB;
        let origin = if after_done { TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(size))).await.unwrap() } else { paced(size).await };
        let id = h.begin(&origin.file_url()).await.unwrap();
        if after_done {
            h.until(id, "all in", |s| s.transfer_done).await;
        } else {
            h.until(id, "some in", |s| s.downloaded_bytes > MIB as u64).await;
        }
        // What the dialog does for Download Later: discard, then save the task.
        assert!(h.core.discard_predownload(id).await.unwrap().left_behind.is_empty());
        let mut later = CreateDownloadRequest::new(origin.file_url(), "");
        later.start_immediately = false;
        let task = h.core.create_download(later).await.unwrap();
        let s = h.core.get_download(task).await.unwrap().summary;
        assert_eq!(s.state, DownloadState::Queued);
        assert_eq!(s.downloaded_bytes, 0, "no file content kept");
        assert!(h.staged().iter().all(|p| !p.to_string_lossy().ends_with(".part")));
        assert!(h.downloads_dir_empty());
        let s1 = served(&origin);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(served(&origin), s1, "no background transfer after Download Later");
        // A later Start downloads it normally.
        h.core.start_download(task).await.unwrap();
        let done = h.settle(task).await;
        assert_eq!(done.state, DownloadState::Completed);
        assert!(std::fs::read(&done.destination).unwrap() == origin.body().as_ref());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turning_the_setting_off_stops_every_pre_download_and_deletes_what_they_staged() {
    let h = Harness::start(true).await;
    let a = paced(16 * MIB).await;
    let b = paced(16 * MIB).await;
    let ia = h.begin(&a.file_url()).await.unwrap();
    let ib = h.begin(&b.file_url()).await.unwrap();
    h.until(ia, "a started", |s| s.downloaded_bytes > 0).await;
    h.until(ib, "b started", |s| s.downloaded_bytes > 0).await;
    h.core.set_predownload(false).await.unwrap();
    assert!(h.core.predownloads().await.is_empty());
    assert!(h.staged().is_empty(), "{:?}", h.staged());
    let (sa, sb) = (served(&a), served(&b));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!((served(&a), served(&b)), (sa, sb));
    assert!(h.begin(&a.file_url()).await.is_err(), "off again: refused");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_changed_on_the_server_is_never_spliced() {
    let h = Harness::start(true).await;
    let size = 16 * MIB;
    let v1 = Behaviour::pseudo_random(size);
    let mut b = Behaviour::serving(v1.clone());
    b.throttle_bps = Some(8 * MIB as u64);
    let origin = TestOrigin::start(b).await.unwrap();
    let id = h.begin(&origin.file_url()).await.unwrap();
    h.until(id, "a quarter in", |s| s.downloaded_bytes * 4 >= size as u64).await;
    let v2: Vec<u8> = v1.iter().map(|x| x ^ 0x3c).collect();
    origin.set(|b| {
        b.body = v2.clone().into();
        b.etag = Some("\"v2\"".into());
        b.last_modified = Some("Wed, 04 Nov 2026 10:00:00 GMT".into());
    });
    h.core.commit_predownload(id, CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = h.settle(id).await;
    if s.state == DownloadState::Completed {
        let got = std::fs::read(&s.destination).unwrap();
        assert!(got == v1.as_ref() || got == v2, "one version, whole, never two joined");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_without_ranges_is_pre_downloaded_on_one_stream_and_goes_on_from_it() {
    let h = Harness::start(true).await;
    let size = 8 * MIB;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    b.support_ranges = false;
    b.advertise_accept_ranges = false;
    b.throttle_bps = Some(8 * MIB as u64);
    let origin = TestOrigin::start(b).await.unwrap();
    let id = h.begin(&origin.file_url()).await.unwrap();
    h.until(id, "half in", |s| s.downloaded_bytes * 2 >= size as u64).await;
    h.core.commit_predownload(id, CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = h.settle(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref());
    // The probe may read some of a stream that cannot be ranged; the stream
    // itself is not restarted at Download Now.
    let total = served(&origin);
    eprintln!("no_range served={total} size={size}");
    assert!(total < 2 * size as u64, "{total}: the file was not fetched twice");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn not_enough_room_refuses_to_start() {
    let h = Harness::start(true).await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(MIB))).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.size_hint = Some(u64::MAX / 4);
    let e = h.core.begin_predownload(req).await.unwrap_err();
    assert!(e.to_string().contains("free space"), "{e}");
    assert!(h.core.predownloads().await.is_empty());
    assert!(h.staged().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn several_dialogs_pre_download_apart_and_a_fifth_waits() {
    let h = Harness::start(true).await;
    let origin = paced(4 * MIB).await;
    let mut ids = Vec::new();
    for _ in 0..voltget_app_api::MAX_PREDOWNLOADS {
        ids.push(h.begin(&origin.file_url()).await.unwrap());
    }
    assert!(h.begin(&origin.file_url()).await.is_err(), "one more than the limit waits for Download Now");
    let mut destinations = std::collections::HashSet::new();
    for id in &ids {
        h.core.commit_predownload(*id, CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    }
    for id in &ids {
        let s = h.settle(*id).await;
        assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
        assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref());
        assert!(destinations.insert(s.destination.clone()), "two dialogs, one name: {}", s.destination);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_crash_nothing_of_a_pre_download_is_kept_or_listed() {
    let dir = scratch();
    let origin = paced(32 * MIB).await;
    {
        let core = core_in(&dir).await;
        core.set_predownload(true).await.unwrap();
        let info = core.probe_url(&origin.file_url()).await.unwrap();
        let mut req = CreateDownloadRequest::new(origin.file_url(), "");
        req.size_hint = info.size;
        let id = core.begin_predownload(req).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while core.predownload_status(id).await.unwrap().downloaded_bytes < 2 * MIB as u64 {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // No Cancel, no clean-up: the app stops as it would when killed
        // (the job store never had the record).
        core.shutdown().await.unwrap();
    }
    let staged_before: Vec<_> = std::fs::read_dir(dir.join("state").join("staging")).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    let core = core_in(&dir).await;
    assert!(core.list_downloads().await.is_empty(), "no record survives");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left: Vec<_> = std::fs::read_dir(dir.join("state").join("staging")).map(|r| r.flatten().map(|e| e.path()).collect::<Vec<_>>()).unwrap_or_default();
        let meta: Vec<_> = std::fs::read_dir(dir.join("state").join("downloads")).map(|r| r.flatten().map(|e| e.path()).collect::<Vec<_>>()).unwrap_or_default();
        if left.is_empty() && meta.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "the start-up sweep left {left:?} {meta:?} (before restart: {staged_before:?})");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    core.shutdown().await.unwrap();
    voltget_testserver::scratch::remove_dir(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_connection_during_the_pre_download_goes_on_from_its_bytes_at_download_now() {
    let h = Harness::start(true).await;
    let size = 8 * MIB;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    b.throttle_bps = Some(8 * MIB as u64);
    b.reset_every = Some((2, MIB as u64));
    let origin = TestOrigin::start(b).await.unwrap();
    let id = h.begin(&origin.file_url()).await.unwrap();
    h.until(id, "some in", |s| s.downloaded_bytes >= 2 * MIB as u64).await;
    h.core.commit_predownload(id, CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = h.settle(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref(), "byte for byte after resets");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cookie_gated_file_uses_the_dialogs_cookie_and_a_refused_one_publishes_nothing() {
    let h = Harness::start(true).await;
    let size = 4 * MIB;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    b.require_cookie = Some("sid=ok".into());
    b.throttle_bps = Some(4 * MIB as u64);
    let origin = TestOrigin::start(b).await.unwrap();
    let ctx = voltget_app_api::ProbeContext { referrer: None, cookie: Some("sid=ok".into()), user_agent: None };
    let info = h.core.probe_url_in(&origin.file_url(), &ctx).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.cookie = Some("sid=ok".into());
    req.size_hint = info.size;
    let id = h.core.begin_predownload(req.clone()).await.unwrap();
    h.until(id, "some in", |s| s.downloaded_bytes > 0).await;
    // The site's login expires mid-way.
    origin.set(|b| b.require_cookie = Some("sid=renewed".into()));
    let s = h.until(id, "stops", |s| s.state == DownloadState::Failed || s.transfer_done).await;
    assert!(h.downloads_dir_empty(), "nothing published before Download Now: {s:?}");
    assert!(h.core.discard_predownload(id).await.unwrap().left_behind.is_empty());
    assert!(h.staged().is_empty());
}

/// Round 93 (owner requirement 4): a new install has it on; a choice the
/// user made, off included, is never changed by the default, and survives a
/// restart (an update keeps the stored state).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_install_has_it_on_and_an_explicit_off_survives_restarts() {
    let dir = scratch();
    let core = core_in(&dir).await;
    assert!(!core.predownload_enabled().await, "the engine's own default stays off");
    assert!(core.predownload_first_run_default().await.unwrap(), "first launch: on");
    assert!(core.predownload_enabled().await);
    assert!(!core.settings().await.predownload_chosen, "a default, not the user's choice");
    assert!(!core.predownload_first_run_default().await.unwrap(), "only once");

    // The user turns it off; a later first-run default (a reinstall over
    // the same data, a reset language) does not turn it back on.
    core.set_predownload(false).await.unwrap();
    assert!(core.settings().await.predownload_chosen);
    assert!(!core.predownload_first_run_default().await.unwrap());
    assert!(!core.predownload_enabled().await);
    core.shutdown().await.unwrap();
    drop(core);

    let again = core_in(&dir).await;
    assert!(!again.predownload_enabled().await, "off after the restart");
    assert!(again.settings().await.predownload_chosen, "and still the user's choice");
    assert!(!again.predownload_first_run_default().await.unwrap());
    assert!(!again.predownload_enabled().await);
    again.shutdown().await.unwrap();

    // An install from before this round (stored off, no marker) that is
    // updated: the Core starts as stored, and nothing but the shell's first
    // launch applies the default.
    let dir2 = scratch();
    let old = core_in(&dir2).await;
    old.shutdown().await.unwrap();
    drop(old);
    let updated = core_in(&dir2).await;
    assert!(!updated.predownload_enabled().await, "an update starts as the stored settings say");
    updated.shutdown().await.unwrap();
}

/// Audit run 5: RC2 stored a user's "off" for downloading while Add
/// Download is open without the `predownload_chosen` marker (it did not
/// exist yet). The shell applies the new-install default whenever its own
/// preferences hold no valid language (missing, unreadable, over 64 KiB, a
/// locale since dropped), so such an update turned it on behind the user's
/// back: whole files fetched before they confirm. A store that was already
/// there is an earlier install's: its value stands.
#[tokio::test]
async fn an_earlier_installs_stored_off_is_never_turned_on_by_the_new_install_default() {
    let dir = scratch();
    let rc2 = core_in(&dir).await;
    rc2.shutdown().await.unwrap();
    drop(rc2);
    let store = dir.join("state").join("voltget-jobs.json");
    let text = std::fs::read_to_string(&store).expect("precondition: the earlier install left its store");
    assert!(!text.contains("predownload_chosen"), "precondition: stored as RC2 did, no marker");

    let updated = core_in(&dir).await;
    assert!(!updated.predownload_first_run_default().await.unwrap(), "an earlier install's stored off is not a first launch");
    assert!(!updated.predownload_enabled().await);
    updated.shutdown().await.unwrap();

    // A first start with no store at all is a new install: on.
    let fresh = scratch();
    let new = core_in(&fresh).await;
    assert!(new.predownload_first_run_default().await.unwrap());
    new.shutdown().await.unwrap();
}
