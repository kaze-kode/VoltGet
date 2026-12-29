// SPDX-License-Identifier: AGPL-3.0-only
//! Final Proof Pack, phase E: the destination folder, attacked.
//!
//! `disk_faults.rs`, `staging_storage.rs`, `duplicates.rs` and
//! `resume_matrix.rs` already cover held and locked files, a full volume, a
//! drive that goes away, publication over a name taken meanwhile and crash
//! recovery. This file adds what they do not:
//!
//! * names in other scripts and hostile shapes, as an origin suggests them,
//!   each published as one ordinary file with exactly the origin's bytes;
//! * several downloads racing for one final name: each its own file, none
//!   written over;
//! * a folder the user may not write to: a clear storage failure with nothing
//!   published and no retry loop, then, once allowed, the download finishes
//!   exactly;
//! * a path near the Windows limit: published exactly, or refused clearly,
//!   never a false completion.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadErrorKind, DownloadId, DownloadState, InterfaceSource, RetryTiming, VoltGetCore};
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
        let dir = std::env::temp_dir().join(format!("voltget-proof-fs-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.retry_timing = RetryTiming { base: Duration::from_millis(100), cap: Duration::from_millis(400), tick: Duration::from_millis(20) };
        let core = VoltGetCore::start(cfg).await.unwrap();
        Self { core, dir }
    }

    fn downloads(&self) -> PathBuf {
        self.dir.join("downloads")
    }

    /// Until the download is terminal; its final state.
    async fn settle(&self, id: DownloadId) -> voltget_app_api::DownloadDetails {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let d = self.core.get_download(id).await.unwrap();
            if d.summary.state.is_terminal() {
                return d;
            }
            assert!(Instant::now() < deadline, "never settled: {:?}", d.summary.state);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn finish(&self, id: DownloadId) -> voltget_app_api::DownloadDetails {
        let d = self.settle(id).await;
        assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
        d
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn listing(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn encoded(name: &str) -> String {
    name.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

/// Names an origin can suggest, and what each must be published as.
fn name_matrix() -> Vec<(String, String)> {
    let long = format!("{}.bin", "ل".repeat(150));
    vec![
        ("plain report.pdf".into(), "plain report.pdf".into()),
        ("تقرير ٢٠٢٦.pdf".into(), "تقرير ٢٠٢٦.pdf".into()),
        ("Größenübersicht.txt".into(), "Größenübersicht.txt".into()),
        ("報告書 第1版.zip".into(), "報告書 第1版.zip".into()),
        ("Cafe\u{301} menu.txt".into(), "Cafe\u{301} menu.txt".into()),
        ("😀 party.mp4".into(), "😀 party.mp4".into()),
        ("archive.tar.gz".into(), "archive.tar.gz".into()),
        // Directories an origin names are dropped (the last component is kept, as browsers do),
        // then the rest is sanitised.
        ("a/b\\c:d.txt".into(), "c_d.txt".into()),
        ("trailing. . .".into(), voltget_core::naming::sanitise_file_name("trailing. . .")),
        ("CON.txt".into(), voltget_core::naming::sanitise_file_name("CON.txt")),
        ("invoice\u{202e}fdp.exe".into(), voltget_core::naming::sanitise_file_name("invoice\u{202e}fdp.exe")),
        (long.clone(), voltget_core::naming::sanitise_file_name(&long)),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn names_from_any_script_publish_as_one_ordinary_file_with_the_exact_bytes() {
    let h = Harness::start().await;
    for (i, (suggested, expected)) in name_matrix().into_iter().enumerate() {
        let body = Behaviour::pseudo_random(64 * 1024 + i);
        let mut b = Behaviour::serving(body.clone());
        b.content_disposition = Some(format!("attachment; filename*=UTF-8''{}", encoded(&suggested)));
        let origin = TestOrigin::start(b).await.unwrap();
        let before = listing(&h.downloads());
        let d = h.finish(h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap()).await;
        assert_eq!(d.summary.file_name, expected, "suggested {suggested:?}");
        let dest = Path::new(&d.summary.destination);
        assert_eq!(dest.parent(), Some(h.downloads().as_path()), "{suggested:?} left the folder");
        assert_eq!(std::fs::read(dest).unwrap(), body.as_ref(), "{suggested:?}: not the origin's bytes");
        let after = listing(&h.downloads());
        let new: Vec<&String> = after.iter().filter(|n| !before.contains(n)).collect();
        assert_eq!(new, vec![&expected], "{suggested:?}: the folder gained {new:?}");
        assert!(std::fs::metadata(dest).unwrap().is_file());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_name_differing_only_in_case_is_numbered_not_written_over() {
    let h = Harness::start().await;
    let first = Behaviour::pseudo_random(40_000);
    let mut b = Behaviour::serving(first.clone());
    b.content_disposition = Some("attachment; filename=\"Case.TXT\"".into());
    let o1 = TestOrigin::start(b).await.unwrap();
    let d1 = h.finish(h.core.create_download(CreateDownloadRequest::new(o1.file_url(), "")).await.unwrap()).await;
    let second = Behaviour::pseudo_random(41_000);
    let mut b = Behaviour::serving(second.clone());
    b.content_disposition = Some("attachment; filename=\"case.txt\"".into());
    let o2 = TestOrigin::start(b).await.unwrap();
    let d2 = h.finish(h.core.create_download(CreateDownloadRequest::new(o2.file_url(), "")).await.unwrap()).await;
    assert_ne!(d1.summary.file_name.to_lowercase(), d2.summary.file_name.to_lowercase(), "NTFS would make these one file");
    assert_eq!(std::fs::read(&d1.summary.destination).unwrap(), first.as_ref(), "the first file was written over");
    assert_eq!(std::fs::read(&d2.summary.destination).unwrap(), second.as_ref());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_racing_for_one_name_each_get_their_own_file() {
    let h = Harness::start().await;
    let mut origins = Vec::new();
    for i in 0..6 {
        let mut b = Behaviour::serving(Behaviour::pseudo_random(300_000 + i * 977));
        b.content_disposition = Some("attachment; filename=\"same.bin\"".into());
        b.throttle_bps = Some(2_000_000 + i as u64 * 150_000);
        origins.push(TestOrigin::start(b).await.unwrap());
    }
    let mut ids = Vec::new();
    for o in &origins {
        ids.push(h.core.create_download(CreateDownloadRequest::new(o.file_url(), "")).await.unwrap());
    }
    let mut seen = std::collections::BTreeSet::new();
    for (id, o) in ids.into_iter().zip(&origins) {
        let d = h.finish(id).await;
        assert!(seen.insert(d.summary.destination.clone()), "two downloads published to {}", d.summary.destination);
        assert_eq!(std::fs::read(&d.summary.destination).unwrap(), o.body(), "{} holds another download's bytes", d.summary.file_name);
    }
    assert_eq!(listing(&h.downloads()).len(), 6, "{:?}", listing(&h.downloads()));
}

/// The current user's SID, for an ACL entry on a scratch folder only.
fn my_sid() -> String {
    let out = std::process::Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim().rsplit(',').next().unwrap().trim_matches('"').to_string()
}

fn icacls(dir: &Path, args: &[&str]) {
    let st = std::process::Command::new("icacls").arg(dir).args(args).output().unwrap();
    assert!(st.status.success(), "icacls {args:?}: {}", String::from_utf8_lossy(&st.stdout));
}

/// Undoes the deny entry however the test ends, so the scratch folder can go.
struct Denied(PathBuf, String);

impl Drop for Denied {
    fn drop(&mut self) {
        let _ = std::process::Command::new("icacls").arg(&self.0).args(["/remove:d", &format!("*{}", self.1)]).output();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg(windows)]
async fn a_folder_the_user_may_not_write_fails_clearly_then_finishes_exactly_once_allowed() {
    let h = Harness::start().await;
    let body = Behaviour::pseudo_random(512 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let folder = h.downloads().join("locked away");
    std::fs::create_dir_all(&folder).unwrap();
    let sid = my_sid();
    let guard = Denied(folder.clone(), sid.clone());
    // Files and folders may not be created in it; it can still be listed (generic W would
    // deny SYNCHRONIZE too, and with it opening the folder at all).
    icacls(&folder, &["/deny", &format!("*{sid}:(OI)(CI)(WD,AD)")]);

    let mut req = CreateDownloadRequest::new(origin.file_url(), folder.to_string_lossy());
    req.file_name = Some("guarded.bin".into());
    let id = match h.core.create_download(req).await {
        Ok(id) => id,
        Err(e) => {
            // Refused at creation is a clear failure too; nothing may be there.
            println!("refused at creation: {e:?}");
            assert!(listing(&folder).is_empty());
            return;
        }
    };
    let d = h.settle(id).await;
    assert_eq!(d.summary.state, DownloadState::Failed, "a download into a folder it may not write did not fail");
    let err = d.summary.error.clone().unwrap();
    assert_eq!(err.kind, DownloadErrorKind::Storage, "{err:?}");
    assert!(!err.retryable, "{err:?}");
    assert!(listing(&folder).is_empty(), "something was published: {:?}", listing(&folder));
    // No retry loop: still failed a moment later.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(h.core.get_download(id).await.unwrap().summary.state, DownloadState::Failed);

    // Allowed again: started by the user, it finishes, exactly, once.
    drop(guard);
    h.core.start_download(id).await.unwrap();
    let d = h.finish(id).await;
    assert_eq!(std::fs::read(&d.summary.destination).unwrap(), body.as_ref());
    assert_eq!(listing(&folder), vec!["guarded.bin".to_string()]);
}

/// ENG-064: past the old 260-character `MAX_PATH`, with a folder that alone
/// passes it (Windows' own limit for a folder is 248), a download is
/// published exactly, staged and marked like any other. Not refused: every
/// call VoltGet makes takes a long path, the raw Win32 ones included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_path_past_the_windows_limit_is_published_exactly() {
    let h = Harness::start().await;
    let body = Behaviour::pseudo_random(200 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let mut folder = h.downloads();
    while folder.as_os_str().len() < 250 {
        folder.push("deep folder level");
    }
    std::fs::create_dir_all(&folder).unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), folder.to_string_lossy());
    req.file_name = Some(format!("{}.bin", "n".repeat(60)));
    let id = h.core.create_download(req).await.expect("a long path is accepted");
    let d = h.finish(id).await;
    let full = d.summary.destination.chars().count();
    assert!(full >= 300, "{full} characters");
    assert_eq!(std::fs::read(&d.summary.destination).unwrap(), body.as_ref(), "a {full}-character path completed with other bytes");
    assert_eq!(listing(&folder), vec![format!("{}.bin", "n".repeat(60))], "one file, nothing beside it");
    // Elsewhere the origin is kept only where the file system has room for it.
    assert!(!cfg!(windows) || voltget_core::motw::read(Path::new(&d.summary.destination)).unwrap().is_some(), "marked as from the Internet");
    println!("published at a {full}-character path");
}
