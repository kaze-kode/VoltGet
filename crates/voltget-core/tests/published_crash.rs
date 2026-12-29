// SPDX-License-Identifier: AGPL-3.0-only
//! A crash after the finished file took its name and before the resume state
//! was cleared (ENG-061). The next start must recognise its own file and be
//! done: no body fetched again, no `name (1)` beside it, the file untouched.
//! A same-named file that is not the one it published is never adopted.
//! The finished file is adopted before any probe: the origin is not asked.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::{PublishedFile, ResumeManifest};
use voltget_core::scheduler::{ByteRange, RangeSet};
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::storage::Staging;
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(996),
        ipv6_if_index: 996,
        name: "OnlyLink".into(),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })]
}

fn cfg() -> SessionConfig {
    SessionConfig { telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(100), ..SessionConfig::default() }
}

/// A folder of its own, removed afterwards.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir().join(format!("voltget-published-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn request(o: &TestOrigin, dest: &Path, staging: &Staging) -> DownloadRequest {
    let mut req = DownloadRequest::new(o.file_url(), dest).unwrap();
    req.staging = staging.clone();
    req
}

/// Beside the destination, or staged in folders of the app's (`dir`'s).
fn layout(tag: &str, dir: &Path) -> Staging {
    match tag {
        "beside" => Staging::Beside,
        _ => Staging::Staged { payload: dir.join("stage").join("payload.part"), meta: dir.join("stage").join("meta") },
    }
}

/// Download the file, then put back the resume state a crash between the
/// publish and its clearing leaves: the manifest, whole, saying which file it
/// published.
async fn finished_then_crashed(o: &TestOrigin, dest: &Path, staging: &Staging, published: impl Fn(&Path) -> Option<PublishedFile>) {
    let session = DownloadSession::prepare(request(o, dest, staging), cfg(), link()).await.unwrap();
    let identity = session.identity().clone();
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(summary.destination, dest);
    let mut m = ResumeManifest::new("dl-crashed", o.file_url(), identity, dest.to_path_buf());
    let mut all = RangeSet::new();
    all.insert(ByteRange::new(0, summary.total_bytes));
    m.set_committed(all);
    m.published = published(dest);
    staging.prepare().unwrap();
    staging.resume_store(dest).save(&m).await.unwrap();
}

#[tokio::test]
async fn a_start_after_a_crash_between_publish_and_clear_adopts_its_file() {
    let body = Behaviour::pseudo_random(3 * 1024 * 1024 + 11);
    let o = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    for tag in ["beside", "staged"] {
        let dir = Dir::new(&format!("adopt-{tag}"));
        let staging = layout(tag, &dir.0);
        let dest = dir.0.join("report.bin");
        finished_then_crashed(&o, &dest, &staging, PublishedFile::of).await;
        if PublishedFile::of(&dest).is_none() {
            eprintln!("SKIP: no file ids on this file system");
            return;
        }
        let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed);
        let asked = o.stats().total_requests.load(Ordering::Relaxed);

        let session = DownloadSession::prepare(request(&o, &dest, &staging), cfg(), link()).await.unwrap();
        // The adopted file is what was restored: every byte credited once, never 0 for a finished file.
        let restored = session.restored_bytes();
        assert_eq!(restored, body.len() as u64, "{tag}: the adopted file counts as restored");
        let summary = session.run(|_| {}).await.unwrap();
        assert_eq!(summary.boost.wire.useful_bytes + restored, summary.total_bytes, "{tag}: useful + restored is the file");
        assert_eq!(summary.destination, dest, "{tag}: its own file, not a copy beside it");
        assert!(!voltget_core::naming::numbered(&dest, 1).exists(), "{tag}: a second copy was made");
        assert!(std::fs::read(&dest).unwrap() == body.as_ref(), "{tag}: the file changed");
        let fetched = o.stats().body_bytes_sent.load(Ordering::Relaxed) - sent;
        assert_eq!(fetched, 0, "{tag}: {fetched} body bytes fetched again");
        // Adopted before any probe: the origin is not asked at all.
        let requests = o.stats().total_requests.load(Ordering::Relaxed) - asked;
        assert_eq!(requests, 0, "{tag}: {requests} requests to the origin for a finished file");
        assert!(!staging.resume_store(&dest).manifest_path().exists(), "{tag}: the resume state is cleared");
    }
}

#[tokio::test]
async fn a_same_named_file_that_is_not_the_published_one_is_never_adopted() {
    let body = Behaviour::pseudo_random(2 * 1024 * 1024 + 5);
    let o = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    for tag in ["beside", "staged"] {
        let dir = Dir::new(&format!("other-{tag}"));
        let staging = layout(tag, &dir.0);
        let dest = dir.0.join("report.bin");
        // The manifest names a file id the destination does not have.
        finished_then_crashed(&o, &dest, &staging, |p| PublishedFile::of(p).map(|f| PublishedFile { id: format!("{}0", f.id), ..f })).await;
        // Someone else's file under the name since.
        std::fs::write(&dest, b"not the download").unwrap();

        let summary = DownloadSession::prepare(request(&o, &dest, &staging), cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
        assert_ne!(summary.destination, dest, "{tag}: an unrelated file was taken for the download");
        assert_eq!(std::fs::read(&dest).unwrap(), b"not the download", "{tag}: the other file was touched");
        assert!(std::fs::read(&summary.destination).unwrap() == body.as_ref(), "{tag}: the download is exact");
    }
}

/// A-02: the part file is gone, the resume state still says the download is
/// under way, and another file has taken the download's name. That file is
/// someone's: the download starts over and is saved beside it. Also when the
/// server gives no ranges any more, and the resume state is of a segmented
/// attempt before that.
#[tokio::test]
async fn a_file_under_the_name_of_an_unfinished_download_is_never_written_to() {
    let body = Behaviour::pseudo_random(2 * 1024 * 1024 + 17);
    // As long as the download itself, so no length tells the two apart.
    let theirs = vec![0x5A_u8; body.len()];
    for (path, ranges) in [("segmented", true), ("stream", false)] {
        for tag in ["beside", "staged"] {
            let o = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
            let dir = Dir::new(&format!("theirs-{path}-{tag}"));
            let staging = layout(tag, &dir.0);
            let dest = dir.0.join("report.bin");
            let identity = DownloadSession::prepare(request(&o, &dir.0.join("asked-only.bin"), &Staging::Beside), cfg(), link()).await.unwrap().identity().clone();
            let mut m = ResumeManifest::new("dl-under-way", o.file_url(), identity, dest.clone());
            let mut half = RangeSet::new();
            half.insert(ByteRange::new(0, 1024 * 1024));
            m.set_committed(half);
            staging.prepare().unwrap();
            staging.resume_store(&dest).save(&m).await.unwrap();
            std::fs::write(&dest, &theirs).unwrap();
            o.set(|b| (b.support_ranges, b.advertise_accept_ranges) = (ranges, ranges));

            let session = DownloadSession::prepare(request(&o, &dest, &staging), cfg(), link()).await.unwrap();
            assert_eq!(session.restored_bytes(), 0, "{path} {tag}: nothing of the other file counts as progress");
            let summary = session.run(|_| {}).await.unwrap();
            assert!(std::fs::read(&dest).unwrap() == theirs, "{path} {tag}: the other file was changed");
            assert_eq!(summary.destination, voltget_core::naming::numbered(&dest, 1), "{path} {tag}: saved beside it");
            assert!(std::fs::read(&summary.destination).unwrap() == body.as_ref(), "{path} {tag}: the download is exact");
        }
    }
}

/// The process the kill test starts plays this download in these folders.
const CHILD_DIR: &str = "VOLTGET_PUBLISHED_CHILD_DIR";
const CHILD_URL: &str = "VOLTGET_PUBLISHED_CHILD_URL";
const CHILD_TAG: &str = "VOLTGET_PUBLISHED_CHILD_TAG";
const KILL_TEST: &str = "a_process_killed_between_publish_and_clear_adopts_its_file_without_asking";

/// The child's log. When the finished file takes its name, the child says so
/// in a marker file and stops right there, on the engine's own thread, until
/// it is killed: its resume state is still on disk.
struct StopAtPublish(PathBuf);

impl std::io::Write for StopAtPublish {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if String::from_utf8_lossy(buf).contains("the finished file took its name") {
            std::fs::write(&self.0, b"published").unwrap();
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn child(dir: PathBuf) {
    let marker = dir.join("published.marker");
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing_subscriber::filter::LevelFilter::INFO)
        .with_writer(move || StopAtPublish(marker.clone()))
        .init();
    let tag = std::env::var(CHILD_TAG).unwrap();
    let staging = layout(&tag, &dir);
    let mut req = DownloadRequest::new(std::env::var(CHILD_URL).unwrap(), dir.join("report.bin")).unwrap();
    req.staging = staging;
    let _ = DownloadSession::prepare(req, cfg(), link()).await.unwrap().run(|_| {}).await;
    panic!("the child went past the publish without stopping");
}

/// The same crash as above, made by a real process killed at that moment
/// (TerminateProcess): its file has its name and its resume state is still
/// on disk. The next start adopts the file without asking the origin anything.
#[tokio::test]
async fn a_process_killed_between_publish_and_clear_adopts_its_file_without_asking() {
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        return child(PathBuf::from(dir)).await;
    }
    let body = Behaviour::pseudo_random(3 * 1024 * 1024 + 7);
    let o = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    for tag in ["beside", "staged"] {
        let dir = Dir::new(&format!("killed-{tag}"));
        let staging = layout(tag, &dir.0);
        let dest = dir.0.join("report.bin");
        let marker = dir.0.join("published.marker");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", KILL_TEST, "--nocapture", "--test-threads", "1"])
            .env(CHILD_DIR, &dir.0)
            .env(CHILD_URL, o.file_url())
            .env(CHILD_TAG, tag)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        while !marker.exists() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("{tag}: the child ended ({status}) before its file took its name");
            }
            assert!(std::time::Instant::now() < deadline, "{tag}: the child never published");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(staging.resume_store(&dest).manifest_path().exists(), "{tag}: the resume state was cleared before the kill");
        assert!(!staging.part_path(&dest).exists(), "{tag}: the part is still there");
        if PublishedFile::of(&dest).is_none() {
            eprintln!("SKIP: no file ids on this file system");
            return;
        }
        let asked = o.stats().total_requests.load(Ordering::Relaxed);

        let session = DownloadSession::prepare(request(&o, &dest, &staging), cfg(), link()).await.unwrap();
        assert_eq!(session.restored_bytes(), body.len() as u64, "{tag}: the adopted file counts as restored");
        let summary = session.run(|_| {}).await.unwrap();
        assert_eq!(summary.destination, dest, "{tag}: its own file, not a copy beside it");
        assert!(!voltget_core::naming::numbered(&dest, 1).exists(), "{tag}: a second copy was made");
        assert!(std::fs::read(&dest).unwrap() == body.as_ref(), "{tag}: the file changed");
        let requests = o.stats().total_requests.load(Ordering::Relaxed) - asked;
        assert_eq!(requests, 0, "{tag}: {requests} requests to the origin for a finished file");
        assert!(!staging.resume_store(&dest).manifest_path().exists(), "{tag}: the resume state is cleared");
    }
}

/// The receipt a caller that keeps its own record asks for (F03): the
/// manifest naming the published file stays after the finish, on every path
/// that publishes, and the next start adopts the file from it without asking
/// the origin anything. The caller clears it once its record is on disk.
#[tokio::test]
async fn a_kept_receipt_lets_the_next_start_adopt_the_file_on_every_path() {
    let body = Behaviour::pseudo_random(2 * 1024 * 1024 + 9);
    // Ranges; one stream of a known length; one stream that never says.
    for (path, ranges, length) in [("segmented", true, true), ("stream", false, true), ("unknown length", false, false)] {
        let o = TestOrigin::start(Behaviour { support_ranges: ranges, advertise_accept_ranges: ranges, send_length: length, ..Behaviour::serving(body.clone()) }).await.unwrap();
        for tag in ["beside", "staged"] {
            let dir = Dir::new(&format!("receipt-{}-{tag}", path.replace(' ', "-")));
            let staging = layout(tag, &dir.0);
            let dest = dir.0.join("report.bin");
            let kept = |o: &TestOrigin| {
                let mut req = request(o, &dest, &staging);
                req.keep_receipt = true;
                req
            };
            let first = DownloadSession::prepare(kept(&o), cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
            assert_eq!(first.destination, dest, "{path} {tag}");
            let store = staging.resume_store(&dest);
            let m = store.load().await.unwrap().unwrap_or_else(|| panic!("{path} {tag}: no receipt"));
            assert!(m.published.is_some_and(|p| p.is(&dest)), "{path} {tag}: the receipt names the file");

            let asked = o.stats().total_requests.load(Ordering::Relaxed);
            let again = DownloadSession::prepare(kept(&o), cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
            assert_eq!((again.destination.clone(), again.total_bytes), (dest.clone(), body.len() as u64), "{path} {tag}");
            assert_eq!(o.stats().total_requests.load(Ordering::Relaxed), asked, "{path} {tag}: the origin was asked");
            assert!(!voltget_core::naming::numbered(&dest, 1).exists(), "{path} {tag}: a second copy was made");
            assert!(store.manifest_path().exists(), "{path} {tag}: the receipt is the caller's to clear");

            // Thrown away: the receipt goes, the finished file never does.
            voltget_core::partial::discard_staged(&staging, &dest).await;
            assert!(!store.manifest_path().exists(), "{path} {tag}");
            assert!(std::fs::read(&dest).unwrap() == body.as_ref(), "{path} {tag}: the finished file was touched");
        }
    }
}

/// F02: a stop after the copy across volumes took its name and before the
/// part it was copied from was removed. The next start adopts the finished
/// file and removes the part, rather than finish it a second time.
#[tokio::test]
async fn a_stop_after_a_copy_across_volumes_took_its_name_is_adopted() {
    let body = Behaviour::pseudo_random(1024 * 1024 + 3);
    let o = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let dir = Dir::new("across");
    let staging = layout("staged", &dir.0);
    let dest = dir.0.join("report.bin");
    finished_then_crashed(&o, &dest, &staging, PublishedFile::of).await;
    // The part, whole, where the copy was read from: another file.
    let part = staging.part_path(&dest);
    std::fs::write(&part, body.as_ref()).unwrap();
    let asked = o.stats().total_requests.load(Ordering::Relaxed);
    let summary = DownloadSession::prepare(request(&o, &dest, &staging), cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
    assert_eq!(summary.destination, dest);
    assert!(!part.exists(), "the part the copy was made from is removed");
    assert!(!voltget_core::naming::numbered(&dest, 1).exists(), "a second copy was made");
    assert_eq!(o.stats().total_requests.load(Ordering::Relaxed), asked);
}

/// A file takes its name as a second name of the part, and only then does the
/// part's own name go. A stop in between leaves one file under both. The next
/// start takes the finished file and lets the other name go: the part was
/// opened and emptied for a new try, and the finished file with it.
#[tokio::test]
async fn a_stop_between_the_two_names_of_one_file_keeps_the_file() {
    let body = Behaviour::pseudo_random(1024 * 1024 + 21);
    for (path, ranges) in [("segmented", true), ("stream", false)] {
        let o = TestOrigin::start(Behaviour { support_ranges: ranges, advertise_accept_ranges: ranges, ..Behaviour::serving(body.clone()) }).await.unwrap();
        for tag in ["beside", "staged"] {
            let dir = Dir::new(&format!("two-names-{path}-{tag}"));
            let staging = layout(tag, &dir.0);
            let dest = dir.0.join("report.bin");
            let mut req = request(&o, &dest, &staging);
            req.keep_receipt = true;
            DownloadSession::prepare(req, cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
            let part = staging.part_path(&dest);
            if std::fs::hard_link(&dest, &part).is_err() {
                eprintln!("SKIP: no second names on this file system");
                return;
            }
            let asked = o.stats().total_requests.load(Ordering::Relaxed);
            let summary = DownloadSession::prepare(request(&o, &dest, &staging), cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
            assert_eq!(summary.destination, dest, "{path} {tag}");
            assert!(std::fs::read(&dest).unwrap() == body.as_ref(), "{path} {tag}: the finished file was written over");
            assert!(!part.exists(), "{path} {tag}: the part's name is still there");
            assert!(!voltget_core::naming::numbered(&dest, 1).exists(), "{path} {tag}: a second copy was made");
            assert_eq!(o.stats().total_requests.load(Ordering::Relaxed), asked, "{path} {tag}: the origin was asked");
        }
    }
}

/// The same leftover with nothing that says so (the resume state is gone, or
/// of another file): what the part's name leads to is not written to.
#[tokio::test]
async fn a_part_that_is_another_files_second_name_is_never_written_through() {
    let body = Behaviour::pseudo_random(512 * 1024 + 3);
    let theirs = vec![7u8; 700_000];
    for (path, ranges) in [("segmented", true), ("stream", false)] {
        let o = TestOrigin::start(Behaviour { support_ranges: ranges, advertise_accept_ranges: ranges, ..Behaviour::serving(body.clone()) }).await.unwrap();
        for tag in ["beside", "staged"] {
            let dir = Dir::new(&format!("shared-{path}-{tag}"));
            let staging = layout(tag, &dir.0);
            let dest = dir.0.join("report.bin");
            let other = dir.0.join("finished before.bin");
            std::fs::write(&other, &theirs).unwrap();
            staging.prepare().unwrap();
            if std::fs::hard_link(&other, staging.part_path(&dest)).is_err() {
                eprintln!("SKIP: no second names on this file system");
                return;
            }
            let summary = DownloadSession::prepare(request(&o, &dest, &staging), cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
            assert!(std::fs::read(&other).unwrap() == theirs, "{path} {tag}: the other file was written through its second name");
            assert!(std::fs::read(&summary.destination).unwrap() == body.as_ref(), "{path} {tag}: the download is exact");
        }
    }
}

/// The origin gives the file its name, and the caller knew only the one it
/// had planned when the stop came: the receipt says the name.
#[tokio::test]
async fn a_file_the_origin_named_is_found_by_a_caller_that_knows_the_planned_name() {
    let body = Behaviour::pseudo_random(512 * 1024 + 1);
    let o = TestOrigin::start(Behaviour { content_disposition: Some("attachment; filename=\"setup.exe\"".into()), ..Behaviour::serving(body.clone()) }).await.unwrap();
    let dir = Dir::new("named");
    let staging = layout("staged", &dir.0);
    let planned = dir.0.join("download");
    let with = |keep: bool| {
        let mut req = request(&o, &planned, &staging);
        req.allow_origin_file_name = true;
        req.keep_receipt = keep;
        req
    };
    let first = DownloadSession::prepare(with(true), cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
    assert_eq!(first.destination, dir.0.join("setup.exe"));
    let asked = o.stats().total_requests.load(Ordering::Relaxed);
    assert_eq!(voltget_core::session::published_file(&staging, &planned).await, Some((first.destination.clone(), body.len() as u64)));
    let again = DownloadSession::prepare(with(false), cfg(), link()).await.unwrap().run(|_| {}).await.unwrap();
    assert_eq!(again.destination, first.destination);
    assert_eq!(o.stats().total_requests.load(Ordering::Relaxed), asked);
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().filter(|e| e.as_ref().unwrap().path().is_file()).count(), 1, "one file");
}
