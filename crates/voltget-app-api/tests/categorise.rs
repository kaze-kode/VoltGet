// SPDX-License-Identifier: AGPL-3.0-only
//! Automatic categories are decided from what the origin says, not only from
//! the URL; a category the user chose is never overruled; the folder follows
//! the final category; nothing already on disk is ever moved.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, DownloadSummary, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(932),
        ipv6_if_index: 932,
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
        let dir = std::env::temp_dir().join(format!(
            "voltget-categorise-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        let core = VoltGetCore::start(cfg).await.unwrap();
        core.set_category_folders(true).await.unwrap();
        Self { core, dir }
    }

    fn downloads(&self) -> PathBuf {
        self.dir.join("downloads")
    }

    async fn summary(&self, id: DownloadId) -> DownloadSummary {
        self.core.get_download(id).await.unwrap().summary
    }

    async fn wait(&self, id: DownloadId, want: DownloadState) -> DownloadSummary {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let s = self.summary(id).await;
            if s.state == want {
                return s;
            }
            assert!(Instant::now() < deadline, "never reached {want:?}; is {:?} ({:?})", s.state, s.error);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn named(file: &str, size: usize) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    b.content_disposition = Some(format!("attachment; filename=\"{file}\""));
    b
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_url_without_an_extension_takes_the_category_the_origin_names() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(named("video.mkv", 64 * 1024)).await.unwrap();
    // `/file`: nothing in the URL says what this is.
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.start_immediately = false;
    let id = h.core.create_download(req).await.unwrap();
    assert_eq!(h.summary(id).await.category, "other", "before the origin answers, the URL is all there is");

    h.core.start_download(id).await.unwrap();
    let s = h.wait(id, DownloadState::Completed).await;
    assert_eq!(s.category, "video");
    assert_eq!(PathBuf::from(&s.destination), h.downloads().join("Video").join("video.mkv"));
    assert!(h.downloads().join("Video").join("video.mkv").is_file());
    assert!(!h.downloads().join("file").exists(), "nothing was written at the URL's guess");
}

/// Probes the origin was asked: the first byte alone (`bytes=0-0`), or since
/// c12 the file from its first byte (`bytes=0-`, a preparation's own, whose
/// answer is the download's first request).
fn probes(origin: &TestOrigin) -> usize {
    origin.stats().requests().iter().filter(|r| matches!(r.range.as_deref(), Some("bytes=0-0" | "bytes=0-"))).count()
}

/// Preflight, reuse only: moving to the category the origin names prepares
/// the download again in that folder from what its first preparation found
/// out. It used to probe the origin a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_moved_to_the_origins_category_probes_its_source_once() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(named("video.mkv", 64 * 1024)).await.unwrap();
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = h.wait(id, DownloadState::Completed).await;
    assert_eq!(PathBuf::from(&s.destination), h.downloads().join("Video").join("video.mkv"), "it did move");
    assert_eq!(probes(&origin), 1, "one probe for the whole download");
}

/// Preflight, reuse only: a download whose origin names a file another queued
/// job is already to be saved as is prepared again onto its own unique name,
/// from what its first preparation found out: one probe.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_renamed_off_another_jobs_name_probes_its_source_once() {
    let h = Harness::start().await;
    let dir = h.downloads().join("Shared");
    std::fs::create_dir_all(&dir).unwrap();
    let elsewhere = TestOrigin::start(named("video.mkv", 32 * 1024)).await.unwrap();
    let mut queued = CreateDownloadRequest::new(elsewhere.file_url(), dir.to_string_lossy());
    queued.file_name = Some("video.mkv".into());
    queued.category = Some("video".into());
    queued.start_immediately = false;
    let queued = h.core.create_download(queued).await.unwrap();
    assert_eq!(PathBuf::from(h.summary(queued).await.destination), dir.join("video.mkv"));

    let origin = TestOrigin::start(named("video.mkv", 64 * 1024)).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), dir.to_string_lossy());
    req.category = Some("video".into());
    let id = h.core.create_download(req).await.unwrap();
    let s = h.wait(id, DownloadState::Completed).await;
    assert_ne!(PathBuf::from(&s.destination), dir.join("video.mkv"), "never the queued job's file");
    assert!(PathBuf::from(&s.destination).is_file());
    assert_eq!(probes(&origin), 1, "one probe for the whole download");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_misleading_extension_is_corrected_by_the_origins_name() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(named("report.pdf", 32 * 1024)).await.unwrap();
    let id = h.core.create_download(CreateDownloadRequest::new(origin.url("/download/data.bin"), "")).await.unwrap();
    let s = h.wait(id, DownloadState::Completed).await;
    assert_eq!(s.category, "documents");
    assert_eq!(PathBuf::from(&s.destination), h.downloads().join("Documents").join("report.pdf"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_category_the_user_chose_is_never_overruled() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(named("report.pdf", 32 * 1024)).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.category = Some("archives".into());
    let id = h.core.create_download(req).await.unwrap();
    let s = h.wait(id, DownloadState::Completed).await;
    assert_eq!(s.category, "archives", "the user's choice stands");
    // The origin still names the file; the folder is the chosen category's.
    assert_eq!(PathBuf::from(&s.destination), h.downloads().join("Archives").join("report.pdf"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recategorising_a_waiting_download_moves_where_it_will_be_saved() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(named("clip.mkv", 32 * 1024)).await.unwrap();
    let mut later = CreateDownloadRequest::new(origin.file_url(), "");
    later.start_immediately = false;
    let id = h.core.create_download(later).await.unwrap();
    // Chosen from Category › while it waits: a choice, so the origin's
    // `.mkv` does not take it back to Video.
    h.core.set_download_category(id, "archives").await.unwrap();
    h.core.start_download(id).await.unwrap();
    let s = h.wait(id, DownloadState::Completed).await;
    assert_eq!(s.category, "archives");
    assert_eq!(PathBuf::from(&s.destination).parent(), Some(h.downloads().join("Archives").as_path()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_category_folders_off_everything_stays_in_the_download_folder() {
    let h = Harness::start().await;
    h.core.set_category_folders(false).await.unwrap();
    let origin = TestOrigin::start(named("video.mkv", 32 * 1024)).await.unwrap();
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = h.wait(id, DownloadState::Completed).await;
    assert_eq!(s.category, "video", "the label is still right");
    assert_eq!(PathBuf::from(&s.destination), h.downloads().join("video.mkv"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_the_user_named_is_kept_whatever_the_category() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(named("video.mkv", 32 * 1024)).await.unwrap();
    let mine = h.dir.join("mine");
    std::fs::create_dir_all(&mine).unwrap();
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), mine.to_string_lossy())).await.unwrap();
    let s = h.wait(id, DownloadState::Completed).await;
    assert_eq!(s.category, "video");
    assert_eq!(PathBuf::from(&s.destination), mine.join("video.mkv"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_with_data_on_disk_is_never_moved() {
    let h = Harness::start().await;
    let mut b = named("clip.mkv", 4 * 1024 * 1024);
    b.throttle_bps = Some(256 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    h.wait(id, DownloadState::Downloading).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.summary(id).await.downloaded_bytes == 0 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.core.pause(id).await.unwrap();
    let paused = h.wait(id, DownloadState::Paused).await;
    // Recategorised with part of the file already written: it stays put.
    h.core.set_download_category(id, "documents").await.unwrap();
    h.core.resume(id).await.unwrap();
    h.wait(id, DownloadState::Downloading).await;
    let s = h.summary(id).await;
    assert_eq!(s.destination, paused.destination, "a partial file is resumed where it is");
    h.core.cancel(id).await.unwrap();
}

#[tokio::test]
async fn category_folders_do_not_depend_on_any_language() {
    let h = Harness::start().await;
    // The Core has no UI language; folder names are stored data, and the
    // shell is told each category's automatic folder rather than guessing it.
    assert_eq!(h.core.category_folder("video").await, h.downloads().join("Video"));
    let snap = h.core.snapshot().await;
    let video = snap.categories.iter().find(|c| c.id == "video").unwrap();
    assert_eq!(video.default_folder.as_deref(), Some("Video"));
    let other = snap.categories.iter().find(|c| c.id == "other").unwrap();
    assert_eq!(other.default_folder, None, "Other saves in the download folder itself");
}
