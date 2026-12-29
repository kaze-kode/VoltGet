// SPDX-License-Identifier: AGPL-3.0-only
//! GUI-048: Remove from the list, then Undo.
//!
//! `remove_undoable` takes a download out of the list but keeps its record
//! and every byte it has for `UNDO_REMOVE_FOR`; `restore_removed` brings it
//! back as it was — the same id, its queue and place, its data — and one that
//! was transferring carries on from where it was, fetching nothing twice.
//! Once the time has passed, or VoltGet closes, what an ordinary remove
//! discards is discarded and Undo is refused. Removing with the file deleted
//! is never undoable (`remove(id, true)` is unchanged).

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore, UNDO_REMOVE_FOR};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(948),
        ipv6_if_index: 948,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for undo tests".into(),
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

fn slow(len: u64, bps: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len as usize));
    b.max_range_len = Some(64 * 1024);
    b.throttle_bps = Some(bps);
    b
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("voltget-undo-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        Self { core: Self::open(&dir).await, dir }
    }

    async fn open(dir: &std::path::Path) -> VoltGetCore {
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.session.checkpoint_interval = Duration::from_millis(100);
        cfg.schedule_ticks = false;
        tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
        VoltGetCore::start(cfg).await.unwrap()
    }

    async fn add(&self, url: String, name: &str, start: bool) -> DownloadId {
        let mut req = CreateDownloadRequest::new(url, "");
        req.file_name = Some(name.into());
        req.start_immediately = start;
        self.core.create_download(req).await.unwrap()
    }

    async fn state(&self, id: DownloadId) -> voltget_app_api::DownloadSummary {
        self.core.get_download(id).await.expect("the download exists").summary
    }

    async fn wait_for(&self, id: DownloadId, within: Duration, what: &str, pred: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
        let deadline = Instant::now() + within;
        loop {
            let s = self.state(id).await;
            if pred(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "{what}: state {:?}, {} bytes", s.state, s.downloaded_bytes);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Files under the state folder whose name says they belong to `id`'s
    /// unfinished data (`staging\<id>.part`, `downloads\<id>\`).
    fn partial_data_of(&self, id: DownloadId) -> Vec<PathBuf> {
        let state = self.dir.join("state");
        let mut found = Vec::new();
        for p in [state.join("staging").join(format!("{}.part", id.0)), state.join("downloads").join(id.0.to_string())] {
            if p.exists() {
                found.push(p);
            }
        }
        found
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

/// An unfinished download, paused part-way: removed, its row goes and its
/// bytes stay; Undo brings back the same download, still paused, in its
/// queue, and resuming it fetches only what was missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undo_brings_back_a_paused_download_with_its_bytes_and_fetches_nothing_twice() {
    let origin = TestOrigin::start(slow(4 * MIB, 2 * MIB)).await.unwrap();
    let h = Harness::start().await;
    let id = h.add(origin.file_url(), "paused.bin", true).await;
    h.wait_for(id, Duration::from_secs(30), "some bytes", |s| s.downloaded_bytes >= 512 * KIB).await;
    h.core.pause(id).await.unwrap();
    let before = h.wait_for(id, Duration::from_secs(10), "paused", |s| s.state == DownloadState::Paused).await;
    let mut events = h.core.subscribe_events();

    h.core.remove_undoable(id).await.unwrap();
    assert!(h.core.get_download(id).await.is_none(), "still in the list");
    assert!(h.core.list_downloads().await.iter().all(|d| d.id != id));
    assert!(!h.partial_data_of(id).is_empty(), "its data was discarded at once");
    assert_eq!(h.core.removed_undoable(), vec![id]);
    let removed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(CoreEvent::DownloadRemoved { id: r }) = events.recv().await {
                return r;
            }
        }
    })
    .await
    .expect("the shells are told it went");
    assert_eq!(removed, id);

    h.core.restore_removed(id).await.unwrap();
    let back = h.state(id).await;
    assert_eq!(back.state, DownloadState::Paused, "brought back as it was, not started");
    assert_eq!(back.downloaded_bytes, before.downloaded_bytes);
    assert_eq!(back.destination, before.destination);
    assert!(h.core.removed_undoable().is_empty());
    // A second Undo has nothing to undo.
    assert!(h.core.restore_removed(id).await.is_err());

    let served_before = origin.stats().bytes_served.load(Ordering::Relaxed);
    h.core.resume(id).await.unwrap();
    let done = h.wait_for(id, Duration::from_secs(60), "completion", |s| s.state.is_terminal()).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));
    let fetched = origin.stats().bytes_served.load(Ordering::Relaxed) - served_before;
    // What was kept was not fetched again (a resume check reads two 64 KiB
    // windows, ENG-062).
    assert!(fetched <= 4 * MIB - before.downloaded_bytes + 256 * KIB, "fetched {fetched} after Undo; {} were kept", before.downloaded_bytes);
}

/// A download removed while it transfers: Undo brings it back and it
/// carries on, as if it had never been removed; the file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undo_brings_back_a_running_download_and_it_carries_on() {
    let origin = TestOrigin::start(slow(3 * MIB, 2 * MIB)).await.unwrap();
    let h = Harness::start().await;
    let id = h.add(origin.file_url(), "running.bin", true).await;
    h.wait_for(id, Duration::from_secs(30), "some bytes", |s| s.downloaded_bytes >= 256 * KIB).await;
    h.core.remove_undoable(id).await.unwrap();
    assert!(h.core.get_download(id).await.is_none());
    h.core.restore_removed(id).await.unwrap();
    let done = h.wait_for(id, Duration::from_secs(60), "completion", |s| s.state.is_terminal()).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));
}

/// A finished download: removing it from the list never touches its file,
/// and Undo brings back the finished download, file and all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undo_brings_back_a_finished_download_and_its_file_was_never_touched() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * KIB as usize))).await.unwrap();
    let h = Harness::start().await;
    let id = h.add(origin.file_url(), "done.bin", true).await;
    let done = h.wait_for(id, Duration::from_secs(30), "completion", |s| s.state == DownloadState::Completed).await;
    let digest = sha256(&std::fs::read(&done.destination).unwrap());
    h.core.remove_undoable(id).await.unwrap();
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), digest, "removing from the list changed the file");
    h.core.restore_removed(id).await.unwrap();
    let back = h.state(id).await;
    assert_eq!(back.state, DownloadState::Completed);
    assert_eq!(back.destination, done.destination);
    assert_eq!(sha256(&std::fs::read(&back.destination).unwrap()), digest);
}

/// Undo has a time limit: past it, the removal is final, the kept data is
/// discarded and Undo is refused. The finished file of a finished download
/// is never part of what is discarded.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn past_its_time_a_removal_is_final_and_undo_is_refused() {
    let origin = TestOrigin::start(slow(4 * MIB, 2 * MIB)).await.unwrap();
    let h = Harness::start().await;
    let id = h.add(origin.file_url(), "expires.bin", true).await;
    h.wait_for(id, Duration::from_secs(30), "some bytes", |s| s.downloaded_bytes >= 256 * KIB).await;
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(10), "paused", |s| s.state == DownloadState::Paused).await;
    h.core.remove_undoable(id).await.unwrap();
    assert!(!h.partial_data_of(id).is_empty());
    tokio::time::sleep(UNDO_REMOVE_FOR + Duration::from_millis(800)).await;
    assert!(h.core.restore_removed(id).await.is_err(), "brought back after its time");
    assert!(h.core.get_download(id).await.is_none());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !h.partial_data_of(id).is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h.partial_data_of(id), Vec::<PathBuf>::new(), "its data outlived the removal");
}

/// VoltGet closing makes pending removals final: their data is discarded,
/// and after a restart there is nothing to undo and no record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_makes_a_pending_removal_final() {
    let origin = TestOrigin::start(slow(4 * MIB, 2 * MIB)).await.unwrap();
    let h = Harness::start().await;
    let id = h.add(origin.file_url(), "closing.bin", true).await;
    h.wait_for(id, Duration::from_secs(30), "some bytes", |s| s.downloaded_bytes >= 256 * KIB).await;
    h.core.remove_undoable(id).await.unwrap();
    h.core.shutdown().await.unwrap();
    assert_eq!(h.partial_data_of(id), Vec::<PathBuf>::new(), "shutdown kept a removed download's data");
    let reopened = Harness::open(&h.dir).await;
    assert!(reopened.get_download(id).await.is_none());
    assert!(reopened.restore_removed(id).await.is_err());
    reopened.shutdown().await.unwrap();
}

/// A download added since that took the removed one's file name: Undo is
/// refused rather than make two downloads of one file, and the removal can
/// still be undone if that changes before its time passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undo_is_refused_while_another_download_has_its_file_name() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * KIB as usize))).await.unwrap();
    let h = Harness::start().await;
    let first = h.add(origin.file_url(), "same.bin", false).await;
    let destination = h.state(first).await.destination;
    h.core.remove_undoable(first).await.unwrap();
    let second = h.add(origin.file_url(), "same.bin", false).await;
    assert_eq!(h.state(second).await.destination, destination, "the name was free again");
    assert!(h.core.restore_removed(first).await.is_err());
    assert_eq!(h.core.removed_undoable(), vec![first], "still undoable");
    h.core.remove(second, false).await.unwrap();
    h.core.restore_removed(first).await.unwrap();
    assert_eq!(h.state(first).await.destination, destination);
}

/// Removing with the file deleted is not undoable: nothing is kept for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_with_the_file_deleted_is_never_undoable() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * KIB as usize))).await.unwrap();
    let h = Harness::start().await;
    let id = h.add(origin.file_url(), "deleted.bin", true).await;
    let done = h.wait_for(id, Duration::from_secs(30), "completion", |s| s.state == DownloadState::Completed).await;
    h.core.remove(id, true).await.unwrap();
    assert!(!std::path::Path::new(&done.destination).exists());
    assert!(h.core.removed_undoable().is_empty());
    assert!(h.core.restore_removed(id).await.is_err());
}
