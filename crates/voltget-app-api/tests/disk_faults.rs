// SPDX-License-Identifier: AGPL-3.0-only
//! Another program holding VoltGet's files, and the destination drive going
//! away (Phase N, N5 disk rows N-DISK-04 to N-DISK-07).
//!
//! Driven through the public Core API against the in-process test origin,
//! like `core_api.rs`. The faults made with Windows sharing modes and `subst`
//! drives are Windows only; a full disk and a folder that cannot exist are the
//! same question everywhere.

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::advice::Situation;
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadErrorKind, DownloadId, DownloadState, ErrorCode, InterfaceSource, RetryPolicy, RetryTiming,
    VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

/// What an origin can hand over for a response nobody reads: the sockets'
/// buffers. Windows' are small; Linux grows them on loopback (2.5 MiB
/// measured; up to 4 MiB to send and 6 MiB to receive as it comes).
const IN_FLIGHT: u64 = if cfg!(target_os = "linux") { 10 * 1024 * 1024 } else { 2 * 1024 * 1024 };

#[cfg(windows)]
const FILE_SHARE_READ: u32 = 0x1;
#[cfg(windows)]
const FILE_SHARE_WRITE: u32 = 0x2;
#[cfg(windows)]
const ERROR_SHARING_VIOLATION: i32 = 32;
#[cfg(windows)]
/// The one body byte a resume's revalidation probe (`bytes=0-0`) reads.
const REVALIDATION_PROBE: u64 = 1;
#[cfg(windows)]
/// What a resume proven by a strong validator reads of what it kept, to
/// check the part still holds the file's bytes (ENG-062): two 64 KiB windows.
const RESUME_CHECK: u64 = voltget_core::source::RESUME_SAMPLES as u64 * voltget_core::source::SAMPLE_WINDOW;

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(901),
        ipv6_if_index: 901,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for disk fault tests".into(),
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
    /// A Core that does not retry by itself, so a failure stays where the
    /// test can read it.
    async fn start(downloads: Option<PathBuf>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-disk-faults-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let downloads = downloads.unwrap_or_else(|| dir.join("downloads"));
        let mut cfg = CoreConfig::new(dir.join("state"), downloads.clone());
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.session.checkpoint_interval = Duration::from_millis(100);
        std::fs::create_dir_all(&downloads).unwrap();
        let core = VoltGetCore::start(cfg).await.expect("core starts");
        core.set_retry_policy(RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
        Self { core, dir }
    }

    /// A Core that retries as the app does, on a fast clock: whether a
    /// failure is retried is what the test reads.
    async fn retrying() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("voltget-disk-retry-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.retry_timing = RetryTiming { base: Duration::from_millis(100), cap: Duration::from_millis(400), tick: Duration::from_millis(20) };
        let core = VoltGetCore::start(cfg).await.expect("core starts");
        Self { core, dir }
    }

    async fn wait_for(&self, id: DownloadId, within: Duration, pred: impl Fn(&voltget_app_api::DownloadDetails) -> bool) {
        let deadline = Instant::now() + within;
        loop {
            let d = self.core.get_download(id).await.expect("download exists");
            if pred(&d) {
                return;
            }
            assert!(Instant::now() <= deadline, "condition not met within {within:?}; state {:?}, {} bytes, error {:?}", d.summary.state, d.summary.downloaded_bytes, d.summary.error);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_terminal(&self, id: DownloadId, within: Duration) -> DownloadState {
        self.wait_for(id, within, |d| d.summary.state.is_terminal()).await;
        self.core.get_download(id).await.unwrap().summary.state
    }

    async fn destination(&self, id: DownloadId) -> PathBuf {
        PathBuf::from(self.core.get_download(id).await.unwrap().summary.destination)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn sha256_of(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn sha256_file(path: &Path) -> String {
    sha256_of(&std::fs::read(path).expect("read the file"))
}

fn slow_origin(len: usize, bps: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len));
    b.max_range_len = Some(64 * 1024);
    b.throttle_bps = Some(bps);
    b
}

async fn start(h: &Harness, origin: &TestOrigin, dir: &str, name: &str) -> DownloadId {
    let mut req = CreateDownloadRequest::new(origin.file_url(), dir);
    req.file_name = Some(name.into());
    h.core.create_download(req).await.unwrap()
}

#[cfg(windows)]
/// Every file in `dir` whose name starts with `stem`, sorted.
fn named_like(dir: &Path, stem: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(stem))
        .collect();
    v.sort();
    v
}

// ── N-DISK-04: a lock on the part file ──────────────────────────────────────

/// While VoltGet writes the part file, another program cannot take it for
/// itself: an open with no sharing is refused by Windows, and the download
/// carries on to a byte-exact file.
#[cfg(windows)]
#[tokio::test]
async fn an_exclusive_open_of_the_part_file_during_the_transfer_is_refused_and_the_file_is_intact() {
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let origin = TestOrigin::start(slow_origin(body.len(), 512 * 1024)).await.unwrap();
    let h = Harness::start(None).await;
    let id = start(&h, &origin, "", "locked-during.bin").await;
    h.wait_for(id, Duration::from_secs(30), |d| d.summary.downloaded_bytes > 128 * 1024).await;
    let part = h.core.partial_file(id).await.expect("a part file while downloading");

    for write in [false, true] {
        let e = std::fs::OpenOptions::new().read(true).write(write).share_mode(0).open(&part).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(ERROR_SHARING_VIOLATION), "write {write}: {e}");
    }

    assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed);
    assert_eq!(sha256_file(&h.destination(id).await), sha256_of(&body));
}

/// A part file another program holds with no sharing when the download is
/// resumed: the resume fails without touching a byte, as a failure that may
/// pass, and once the file is let go the download resumes from where it was
/// and finishes byte-exact.
#[cfg(windows)]
#[tokio::test]
async fn a_part_file_locked_at_resume_fails_clearly_and_resumes_exactly_once_released() {
    let body = Behaviour::pseudo_random(3 * 1024 * 1024);
    let origin = TestOrigin::start(slow_origin(body.len(), 600 * 1024)).await.unwrap();
    let h = Harness::start(None).await;
    let id = start(&h, &origin, "", "locked-at-resume.bin").await;
    h.wait_for(id, Duration::from_secs(30), |d| d.summary.downloaded_bytes > 512 * 1024).await;
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(15), |d| d.summary.state == DownloadState::Paused).await;
    let part = h.core.partial_file(id).await.expect("a part file while paused");
    let before = sha256_file(&part);

    let lock = std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&part).expect("nobody holds a paused download's part file");
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Failed);
    let err = h.core.get_download(id).await.unwrap().summary.error.expect("a failure says why");
    let advice = h.core.advice(id).await.unwrap();
    eprintln!("N-DISK-04 resume under lock: kind {:?} code {:?} retryable {} advice {:?} message {:?}", err.kind, err.code, err.retryable, advice, err.message);
    assert!(err.retryable, "another program letting go of the file is worth another attempt");
    drop(lock);
    assert_eq!(sha256_file(&part), before, "the failed resume changed the part file");

    origin.set(|b| b.throttle_bps = None);
    let served_before = origin.stats().bytes_served.load(Ordering::Relaxed);
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed);
    let d = h.core.get_download(id).await.unwrap();
    assert!(d.resumed_bytes > 0, "the resume started over");
    let served = origin.stats().bytes_served.load(Ordering::Relaxed) - served_before;
    eprintln!("N-DISK-04 resume: resumed {} bytes, origin served {served} after the resume, {} were missing", d.resumed_bytes, body.len() as u64 - d.resumed_bytes);
    // Beyond what was missing: the probe's byte and the resume's check of
    // what it kept, never a restored range as such.
    assert!(served <= body.len() as u64 - d.resumed_bytes + REVALIDATION_PROBE + RESUME_CHECK, "a restored range was fetched again");
    assert_eq!(sha256_file(&h.destination(id).await), sha256_of(&body));
}

// ── N-DISK-05: a sharing denial when the file is published ──────────────────

/// A scanner-like holder of the part file (read and write sharing, no delete
/// sharing: the strictest open Windows grants beside VoltGet's own) across
/// the moment the file is given its name. Nothing is overwritten, no second
/// copy appears, the part is kept until the file is published, and once the
/// holder lets go the download is one byte-exact file and its part name goes,
/// with nobody asking: it would keep the file's space after its deletion.
#[cfg(windows)]
#[tokio::test]
async fn a_part_file_held_without_delete_sharing_at_publish_is_never_duplicated() {
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(slow_origin(body.len(), 512 * 1024)).await.unwrap();
    let h = Harness::start(None).await;
    let id = start(&h, &origin, "", "held-at-publish.bin").await;
    h.wait_for(id, Duration::from_secs(30), |d| d.summary.downloaded_bytes > 64 * 1024).await;
    let part = h.core.partial_file(id).await.unwrap();
    let dest = h.destination(id).await;
    let holder = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&part).expect("a reader may share the part file");

    let state = h.wait_terminal(id, Duration::from_secs(60)).await;
    let d = h.core.get_download(id).await.unwrap();
    let advice = h.core.advice(id).await.unwrap();
    eprintln!(
        "N-DISK-05 held at publish: state {state:?} error {:?} advice {:?} dest exists {} part exists {} names {:?}",
        d.summary.error, advice, dest.exists(), part.exists(), named_like(dest.parent().unwrap(), "held-at-publish")
    );
    drop(holder);
    if state != DownloadState::Completed {
        assert!(part.exists(), "the part file was lost before the file was published");
        h.core.resume(id).await.unwrap();
        assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed);
    }
    let landed = h.destination(id).await;
    assert_eq!(named_like(dest.parent().unwrap(), "held-at-publish"), vec!["held-at-publish.bin".to_string()], "one file, under its own name");
    assert_eq!(landed, dest);
    assert_eq!(sha256_file(&landed), sha256_of(&body));
    let until = Instant::now() + Duration::from_secs(10);
    while part.exists() {
        assert!(Instant::now() < until, "the part name stays after the holder let go");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(sha256_file(&landed), sha256_of(&body), "only the part name went");
}

/// The same, and VoltGet ends before the holder lets go: the next start
/// removes the part name, and the finished download stays in the list.
#[cfg(windows)]
#[tokio::test]
async fn a_part_name_still_held_when_the_app_ends_goes_at_the_next_start() {
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(slow_origin(body.len(), 512 * 1024)).await.unwrap();
    let h = Harness::start(None).await;
    let id = start(&h, &origin, "", "held-past-the-end.bin").await;
    h.wait_for(id, Duration::from_secs(30), |d| d.summary.downloaded_bytes > 64 * 1024).await;
    let part = h.core.partial_file(id).await.unwrap();
    let holder = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE).open(&part).expect("a reader may share the part file");
    assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed);
    let landed = h.destination(id).await;
    h.core.shutdown().await.unwrap();
    assert!(part.exists(), "the holder keeps the part name: nothing is tested without it");
    drop(holder);

    let mut cfg = CoreConfig::new(h.dir.join("state"), h.dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    let again = VoltGetCore::start(cfg).await.expect("core starts again");
    let until = Instant::now() + Duration::from_secs(10);
    while part.exists() {
        assert!(Instant::now() < until, "the part name stays after the next start");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(again.get_download(id).await.unwrap().summary.state, DownloadState::Completed);
    assert_eq!(sha256_file(&landed), sha256_of(&body), "only the part name went");
    again.shutdown().await.unwrap();
}

/// A file at the destination name that another program holds open with
/// read sharing only, across the publish: it is never replaced, and the
/// download finishes beside it under a numbered name.
#[cfg(windows)]
#[tokio::test]
async fn a_held_file_at_the_destination_name_is_never_replaced() {
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(slow_origin(body.len(), 512 * 1024)).await.unwrap();
    let h = Harness::start(None).await;
    let id = start(&h, &origin, "", "taken-and-held.bin").await;
    h.wait_for(id, Duration::from_secs(30), |d| d.summary.downloaded_bytes > 64 * 1024).await;
    let dest = h.destination(id).await;
    std::fs::write(&dest, b"another program's file").unwrap();
    let holder = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&dest).unwrap();

    assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed);
    drop(holder);
    assert_eq!(std::fs::read(&dest).unwrap(), b"another program's file");
    let landed = h.destination(id).await;
    assert_eq!(landed, dest.with_file_name("taken-and-held (1).bin"));
    assert_eq!(sha256_file(&landed), sha256_of(&body));
}

// ── N-DISK-07: a name taken during the download ─────────────────────────────

/// A folder made at the destination name while the download runs is never
/// replaced or written into; the file finishes beside it, numbered.
#[tokio::test]
async fn a_folder_made_at_the_destination_name_meanwhile_is_left_alone() {
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(slow_origin(body.len(), 512 * 1024)).await.unwrap();
    let h = Harness::start(None).await;
    let id = start(&h, &origin, "", "now-a-folder.bin").await;
    h.wait_for(id, Duration::from_secs(30), |d| d.summary.downloaded_bytes > 64 * 1024).await;
    let dest = h.destination(id).await;
    std::fs::create_dir(&dest).unwrap();
    std::fs::write(dest.join("inside.txt"), b"kept").unwrap();

    assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed);
    assert!(dest.is_dir());
    assert_eq!(std::fs::read(dest.join("inside.txt")).unwrap(), b"kept");
    let landed = h.destination(id).await;
    assert_eq!(landed, dest.with_file_name("now-a-folder (1).bin"));
    assert_eq!(sha256_file(&landed), sha256_of(&body));
}

// ── N-DISK-02: not enough room before the start ─────────────────────────────

/// A file larger than all the free space on the volume: the up-front
/// reservation of the part file meets a real ERROR_DISK_FULL (no elevation
/// and no space is spent finding out), and the download stops before any
/// body is written, as a full disk the user has to deal with. Since c12 the
/// probe's request is the download's first (from byte 0, its body the
/// file's): it is let go as soon as the size it names is known not to fit,
/// so the origin sends no more than that response had in flight (the
/// sockets' buffers; 0.75 MiB measured here on loopback), never the file.
#[tokio::test]
async fn a_file_bigger_than_the_free_space_is_refused_up_front_as_a_full_disk() {
    let h = Harness::start(None).await;
    let downloads = h.dir.join("downloads");
    let free = voltget_core::disk::free_space(&downloads).expect("free space of the temp volume");
    let size = free + (1u64 << 40);
    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.virtual_len = Some(size);
    let origin = TestOrigin::start(b).await.unwrap();
    let id = start(&h, &origin, "", "too-big.bin").await;

    assert_eq!(h.wait_terminal(id, Duration::from_secs(30)).await, DownloadState::Failed);
    let err = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    let advice = h.core.advice(id).await.unwrap();
    let served = origin.stats().body_bytes_sent.load(Ordering::Relaxed);
    eprintln!("N-DISK-02 oversize ({size} bytes, {free} free): kind {:?} code {:?} retryable {} advice {:?} message {:?}; body bytes sent {served}", err.kind, err.code, err.retryable, advice, err.message);
    assert!(served < IN_FLIGHT, "the transfer went on before space was reserved: {served} bytes");
    assert!(!err.retryable, "a full disk is not retried on a timer");
    assert_eq!(advice.situation, Situation::DiskFull);
}

// ── N-DISK-03: the volume fills during the download ─────────────────────────

/// On a small volume (`VOLTGET_TEST_SMALL_VOLUME`, a folder on it; made by
/// `test-support/app-qa/disk-full.ps1`, which needs elevation; on Linux a
/// loop-mounted file): another
/// program fills the volume while a download runs. Since RC2 issue 11 the
/// part file is sparse (half the volume free is room for it and the
/// reserve), so its space is taken as it is written, not when it is opened:
/// the download stops at its next write as a full disk, not retried, and
/// keeps its part file and what it committed. A second download started on
/// the full volume stops as a full disk before fetching a body. Once space
/// is freed both resume and finish byte-exact, the first from what it kept:
/// no committed range covers bytes that were never written.
#[tokio::test]
#[ignore = "needs VOLTGET_TEST_SMALL_VOLUME on a small volume (disk-full.ps1, elevated; N-DISK-03)"]
async fn a_volume_filled_mid_download_stops_the_sparse_download_as_a_full_disk_and_refuses_the_next_one() {
    let Some(vol) = std::env::var_os("VOLTGET_TEST_SMALL_VOLUME").map(PathBuf::from) else { return };
    let folder = vol.join("dl");
    std::fs::create_dir_all(&folder).unwrap();
    let _filler_guard = DirGuard(vol.join("filler"));
    let free = voltget_core::disk::free_space(&folder).unwrap();
    let size = free / 2;
    let expected: Vec<u8> = (0..size).map(voltget_testserver::virtual_byte).collect();
    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.virtual_len = Some(size);
    b.throttle_bps = Some((size / 6).max(256 * 1024));
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start(None).await;
    let id = start(&h, &origin, &folder.to_string_lossy(), "first.bin").await;
    h.wait_for(id, Duration::from_secs(30), |d| d.summary.downloaded_bytes > size / 8).await;

    // Fill what is left.
    std::fs::create_dir_all(vol.join("filler")).unwrap();
    let mut filler = std::fs::File::create(vol.join("filler").join("fill.bin")).unwrap();
    let chunk = vec![0u8; 1024 * 1024];
    let full = loop {
        if let Err(e) = std::io::Write::write_all(&mut filler, &chunk) {
            break e;
        }
    };
    drop(filler);
    eprintln!("N-DISK-03 filler stopped: {full} ({:?}); free now {:?}", full.raw_os_error(), voltget_core::disk::free_space(&folder));
    assert_eq!(full.kind(), std::io::ErrorKind::StorageFull);

    assert_eq!(h.wait_terminal(id, Duration::from_secs(120)).await, DownloadState::Failed);
    let first = h.core.get_download(id).await.unwrap().summary;
    let kept = first.downloaded_bytes;
    let err = first.error.unwrap();
    let advice = h.core.advice(id).await.unwrap();
    eprintln!(
        "N-DISK-03 first download: kind {:?} code {:?} retryable {} advice {:?}; {} of {size} bytes kept",
        err.kind, err.code, err.retryable, advice, kept
    );
    assert_eq!((err.kind, err.code, err.retryable), (DownloadErrorKind::Storage, ErrorCode::StorageFailed, false), "{err:?}");
    assert_eq!(advice.situation, Situation::DiskFull);
    assert!(kept > 0 && kept < size, "{kept} of {size} bytes kept");
    let served_first = origin.stats().body_bytes_sent.load(Ordering::Relaxed);

    // Twice what can be in flight: the whole of it arriving shows.
    let small = Behaviour::pseudo_random(2 * IN_FLIGHT as usize);
    let origin2 = TestOrigin::start(Behaviour::serving(small.clone())).await.unwrap();
    let id2 = start(&h, &origin2, &folder.to_string_lossy(), "second.bin").await;
    assert_eq!(h.wait_terminal(id2, Duration::from_secs(30)).await, DownloadState::Failed);
    let err = h.core.get_download(id2).await.unwrap().summary.error.unwrap();
    let advice = h.core.advice(id2).await.unwrap();
    let served = origin2.stats().body_bytes_sent.load(Ordering::Relaxed);
    eprintln!("N-DISK-02 on a full volume: kind {:?} code {:?} retryable {} advice {:?}; body bytes sent {served}", err.kind, err.code, err.retryable, advice);

    std::fs::remove_dir_all(vol.join("filler")).unwrap();
    h.core.resume(id2).await.unwrap();
    assert_eq!(h.wait_terminal(id2, Duration::from_secs(60)).await, DownloadState::Completed);
    assert_eq!(sha256_file(&h.destination(id2).await), sha256_of(&small));
    assert!(served < IN_FLIGHT, "the transfer went on before space was reserved: {served} bytes");
    assert_eq!(advice.situation, Situation::DiskFull);

    // The first download resumes from its part file and finishes
    // byte-exact, fetching less than the whole file again.
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(120)).await, DownloadState::Completed);
    assert_eq!(sha256_file(&h.destination(id).await), sha256_of(&expected));
    let resumed = h.core.get_download(id).await.unwrap().resumed_bytes;
    assert!(resumed > 0 && resumed <= kept, "the resume went on from {resumed} bytes of the {kept} kept");
    let refetched = origin.stats().body_bytes_sent.load(Ordering::Relaxed) - served_first;
    eprintln!("N-DISK-03 first download resumed: {refetched} body bytes fetched again of {size}");
    // What was sent counts what sat in the sockets when connections ended: on
    // Linux more than what was kept.
    assert!(refetched < size || cfg!(target_os = "linux"), "the resume fetched the whole file again: {refetched} of {size}");
}

// ── N-DISK-06: the destination drive goes away ──────────────────────────────

#[cfg(windows)]
/// A `subst` drive made for a test. Whatever happens in the test, the drive
/// is removed when this is dropped (a panic included), and only a drive
/// letter this made, still pointing where this pointed it, is ever removed.
struct SubstDrive {
    letter: char,
    target: PathBuf,
    mapped: bool,
}

#[cfg(windows)]
impl SubstDrive {
    fn subst(args: &[&str]) -> (bool, String) {
        let out = std::process::Command::new("subst").args(args).output().expect("subst runs");
        (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Whether `subst` lists this letter pointing at this target.
    fn listed(&self) -> bool {
        let (_, text) = Self::subst(&[]);
        let want = format!("{}:\\: => {}", self.letter, self.target.display()).to_lowercase();
        text.lines().any(|l| l.trim().to_lowercase() == want)
    }

    /// The first letter from Z down that no drive uses, mapped to `target`.
    fn create(target: &Path) -> Self {
        let (_, existing) = Self::subst(&[]);
        for letter in ('M'..='Z').rev() {
            if Path::new(&format!("{letter}:\\")).exists() || existing.to_uppercase().contains(&format!("{letter}:\\:")) {
                continue;
            }
            let mut d = SubstDrive { letter, target: target.to_path_buf(), mapped: false };
            if d.add() {
                return d;
            }
        }
        panic!("no free drive letter for a subst drive");
    }

    fn add(&mut self) -> bool {
        let (ok, _) = Self::subst(&[&format!("{}:", self.letter), &self.target.to_string_lossy()]);
        self.mapped = ok && self.listed();
        self.mapped
    }

    fn remove(&mut self) {
        if self.mapped && self.listed() {
            let (ok, _) = Self::subst(&[&format!("{}:", self.letter), "/d"]);
            assert!(ok, "subst {}: /d failed", self.letter);
        }
        self.mapped = false;
    }

    fn root(&self) -> PathBuf {
        PathBuf::from(format!("{}:\\", self.letter))
    }
}

#[cfg(windows)]
impl Drop for SubstDrive {
    fn drop(&mut self) {
        if self.mapped && self.listed() {
            let _ = Self::subst(&[&format!("{}:", self.letter), "/d"]);
        }
    }
}

/// Removes a folder when dropped.
struct DirGuard(PathBuf);

impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The destination is a `subst` drive that is removed mid-download and
/// comes back later. While it is gone the download says the destination is
/// unavailable; once it is back, the download resumes from where it was and
/// finishes byte-exact.
///
/// `VOLTGET_TEST_SUBST_BASE`: the folder the drive points into (default:
/// the temp folder; a folder on another volume, e.g. `D:\`, stages the part
/// file on the drive itself). `VOLTGET_TEST_SUBST_GAP_SECS`: how long the
/// drive stays away (default 30).
#[cfg(windows)]
#[tokio::test]
#[ignore = "N-DISK-06 maps a subst drive letter: run alone, by hand"]
async fn a_destination_drive_that_goes_away_says_so_and_resumes_exactly_when_back() {
    let base = std::env::var_os("VOLTGET_TEST_SUBST_BASE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let gap = Duration::from_secs(std::env::var("VOLTGET_TEST_SUBST_GAP_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(30));
    let target = base.join(format!("voltget-subst-{}", std::process::id()));
    std::fs::create_dir_all(&target).unwrap();
    // Dropped in reverse order: the drive goes before its folder.
    let _folder = DirGuard(target.clone());
    let mut drive = SubstDrive::create(&target);
    eprintln!("N-DISK-06: {} => {}", drive.root().display(), target.display());

    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    // Per connection: several connections take it in about 8 s.
    let origin = TestOrigin::start(slow_origin(body.len(), 96 * 1024)).await.unwrap();
    let h = Harness::start(None).await;
    let folder = drive.root().join("dl");
    let id = start(&h, &origin, &folder.to_string_lossy(), "on-subst.bin").await;
    h.wait_for(id, Duration::from_secs(30), |d| d.summary.downloaded_bytes > 512 * 1024).await;
    let part = h.core.partial_file(id).await.unwrap();
    let at = h.core.get_download(id).await.unwrap().summary.downloaded_bytes;
    eprintln!("N-DISK-06: part file at {}; drive removed at {at} of {} bytes", part.display(), body.len());

    drive.remove();
    let gone = Instant::now();
    let state = h.wait_terminal(id, Duration::from_secs(60)).await;
    let d = h.core.get_download(id).await.unwrap();
    let advice = h.core.advice(id).await.unwrap();
    eprintln!("N-DISK-06 drive gone: state {state:?} after {:?}, {} bytes, error {:?}, advice {:?}", gone.elapsed(), d.summary.downloaded_bytes, d.summary.error, advice);
    // Resuming while the drive is still away.
    if h.core.resume(id).await.is_ok() {
        let again = h.wait_terminal(id, Duration::from_secs(30)).await;
        let d = h.core.get_download(id).await.unwrap();
        eprintln!("N-DISK-06 resumed while gone: state {again:?}, error {:?}, advice {:?}", d.summary.error, h.core.advice(id).await.unwrap());
    }
    if let Some(left) = gap.checked_sub(gone.elapsed()) {
        tokio::time::sleep(left).await;
    }
    assert!(drive.add(), "the drive could not be mapped again");

    origin.set(|b| b.throttle_bps = None);
    let served_before = origin.stats().bytes_served.load(Ordering::Relaxed);
    h.core.resume(id).await.unwrap();
    assert_eq!(h.wait_terminal(id, Duration::from_secs(60)).await, DownloadState::Completed);
    let done = h.core.get_download(id).await.unwrap();
    let served = origin.stats().bytes_served.load(Ordering::Relaxed) - served_before;
    eprintln!("N-DISK-06 back: resumed {} bytes, origin served {served} after the resume", done.resumed_bytes);
    let landed = h.destination(id).await;
    assert_eq!(landed, folder.join("on-subst.bin"));
    assert_eq!(sha256_file(&landed), sha256_of(&body));
    assert!(served <= body.len() as u64 - done.resumed_bytes + REVALIDATION_PROBE, "a restored range was fetched again");
    assert_eq!(state, DownloadState::Failed, "the download did not notice its drive had gone");
    assert_eq!(advice.situation, Situation::DestinationUnavailable);
    drop(h);
    drive.remove();
}

// ── Where a failure came from: this computer's disk, or the network ─────────
//
// A local file call and a socket call fail with the same `io::Error`; the
// engine says which it was (`voltget_core::error::storage`). A full disk or
// a folder that cannot exist is the user's to fix and is never retried on a
// timer; a connection that failed is the network's, and is.

/// From the moment it is created until it fails, and through a hundred retry
/// ticks after: never queued for another attempt, never asked of the origin
/// again once failed, and every error on the way storage.
async fn stays_failed_without_retrying(h: &Harness, id: DownloadId, origin: &TestOrigin) -> voltget_app_api::DownloadError {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = h.core.get_download(id).await.unwrap().summary;
        if let Some(e) = &s.error {
            eprintln!("on the way: {:?} {:?} {:?} {}", s.state, e.kind, e.code, e.message);
            assert_eq!(e.kind, DownloadErrorKind::Storage, "a local failure was reported as {:?}: {}", e.kind, e.message);
        }
        assert!(s.retry.is_none(), "a storage failure was queued for a retry: {:?}", s.retry);
        if s.state.is_terminal() {
            assert_eq!(s.state, DownloadState::Failed);
            break;
        }
        assert!(Instant::now() < deadline, "never failed: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    let watch_until = Instant::now() + Duration::from_millis(2_000);
    while Instant::now() < watch_until {
        let s = h.core.get_download(id).await.unwrap().summary;
        assert_eq!(s.state, DownloadState::Failed, "a storage failure was put back in the queue: {:?}", s.waiting);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), asked, "the origin was asked again");
    h.core.get_download(id).await.unwrap().summary.error.unwrap()
}

/// Reserving the part file fails with ERROR_DISK_FULL: a full disk, not a
/// connection failure, and no retry loop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_disk_at_the_reservation_is_storage_and_is_not_retried() {
    let h = Harness::retrying().await;
    let free = voltget_core::disk::free_space(&h.dir.join("downloads")).expect("free space of the temp volume");
    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.virtual_len = Some(free + (1u64 << 40));
    let origin = TestOrigin::start(b).await.unwrap();
    let id = start(&h, &origin, "", "too-big.bin").await;
    let err = stays_failed_without_retrying(&h, id, &origin).await;
    assert_eq!((err.kind, err.code, err.retryable), (DownloadErrorKind::Storage, ErrorCode::StorageFailed, false), "{err:?}");
    assert_eq!(h.core.advice(id).await.unwrap().situation, Situation::DiskFull);
}

/// The destination folder cannot be made (a file stands where a folder of
/// its path should be): a local write failure on a drive that is there, so
/// the user is asked for another folder, and no retry loop. (A drive that
/// has gone is `DestinationUnavailable`: N-DISK-06.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_destination_folder_that_cannot_exist_is_storage_and_is_not_retried() {
    let h = Harness::retrying().await;
    let blocker = h.dir.join("downloads").join("not-a-folder");
    std::fs::write(&blocker, b"a file, not a folder").unwrap();
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    let id = start(&h, &origin, &blocker.join("inside").to_string_lossy(), "file.bin").await;
    let err = stays_failed_without_retrying(&h, id, &origin).await;
    assert_eq!((err.kind, err.code, err.retryable), (DownloadErrorKind::Storage, ErrorCode::StorageFailed, false), "{err:?}");
    let advice = h.core.advice(id).await.unwrap();
    assert_eq!((advice.situation, advice.action), (Situation::StorageFailed, Some(voltget_app_api::advice::RecoveryAction::ChooseFolder)));
    assert_eq!(std::fs::read(&blocker).unwrap(), b"a file, not a folder", "the file in the way is untouched");
}

/// The download's own resume-state folder cannot be made (a file stands at
/// its name in the data folder): the engine's first local step, a storage
/// failure from the first attempt, and no retry loop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_state_folder_that_cannot_be_made_is_storage_and_is_not_retried() {
    let h = Harness::retrying().await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    // The first download's id is 1; its state folder is `state/downloads/1`.
    let meta = h.dir.join("state").join("downloads");
    std::fs::create_dir_all(&meta).unwrap();
    std::fs::write(meta.join("1"), b"a file, not a folder").unwrap();
    let id = start(&h, &origin, "", "staged.bin").await;
    assert_eq!(id.0, 1, "the blocked name is this download's state folder");
    let err = stays_failed_without_retrying(&h, id, &origin).await;
    assert_eq!((err.kind, err.code, err.retryable), (DownloadErrorKind::Storage, ErrorCode::StorageFailed, false), "{err:?}");
}

/// A genuine socket failure (nothing listens at the origin's port): the
/// network's, retryable, and retried.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_refused_is_still_the_network_and_is_retried() {
    let h = Harness::retrying().await;
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut req = CreateDownloadRequest::new(format!("http://127.0.0.1:{port}/file.bin"), "");
    req.file_name = Some("refused.bin".into());
    let id = h.core.create_download(req).await.unwrap();
    // Each attempt fails the same way and goes back to wait for the next:
    // two waits seen means it was retried, not left failed.
    let mut retries_seen = 0;
    let mut last = None;
    let deadline = Instant::now() + Duration::from_secs(30);
    while retries_seen < 2 {
        let s = h.core.get_download(id).await.unwrap().summary;
        if let Some(e) = &s.error {
            assert_eq!((e.kind, e.code, e.retryable), (DownloadErrorKind::Network, ErrorCode::ConnectionFailed, true), "{e:?}");
        }
        if let (DownloadState::Queued, Some(r)) = (s.state, &s.retry) {
            if last != Some(r.attempt) {
                retries_seen += 1;
                last = Some(r.attempt);
            }
        }
        assert_ne!(s.state, DownloadState::Failed, "a refused connection was given up on: {:?}", s.error);
        assert!(Instant::now() < deadline, "never retried: {:?} {:?}", s.state, s.error);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
