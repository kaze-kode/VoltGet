// SPDX-License-Identifier: AGPL-3.0-only
//! Audit run 3, F15, and F2 item 4 (how the part file is opened), on
//! Windows and Linux: the file that takes a download's name is the file the download
//! wrote and verified, and a part file is never opened through a link.
//!
//! An Add window's pre-download waits, verified, at its publish gate until
//! Download Now (RC2 issue 12), for as long as the window stays open. The
//! handle that guards the part file meanwhile shares DELETE, so whoever can
//! reach the part file's folder can rename it aside and put another file
//! under its name. The session used to publish by path: that other file
//! took the download's name. Here the test plays that someone: it renames
//! the part aside and writes a file of the same length under its name, then
//! opens the gate. The download must fail, saying so, and the destination
//! must not be made. Both writers are covered: the segmented one and the
//! one-stream one (an origin without ranges).
//!
//! A symbolic link under the part file's name (an unprivileged user can make
//! one with Developer Mode on, as on this computer) used to be written
//! through: a download into a folder others can write could then write
//! over any file of the user's the link pointed at. It must be refused
//! before a byte is written, and the file behind it left as it was.
#![cfg(any(windows, target_os = "linux"))]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, PublishGate, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: usize = 1024 * 1024;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(915),
        ipv6_if_index: 915,
        name: "LinkA".into(),
        description: "synthetic test adapter on 127.0.0.1".into(),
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

/// A destination in the temp folder, and everything a test puts beside it.
struct Out(PathBuf);

impl Out {
    fn new(tag: &str) -> Self {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-f15-{tag}-{}-{n}.exe", std::process::id())))
    }
    fn part(&self) -> PathBuf {
        voltget_core::partial::part_path(&self.0)
    }
    fn aside(&self) -> PathBuf {
        self.0.with_extension("aside")
    }
    fn victim(&self) -> PathBuf {
        self.0.with_extension("victim")
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        for p in [self.0.clone(), self.part(), self.aside(), self.victim()] {
            let _ = std::fs::remove_file(p);
        }
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn config() -> SessionConfig {
    let mut cfg = SessionConfig { telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
    cfg.permits = ConnectionPermits::new(cfg.limits);
    cfg
}

async fn origin(body: &bytes::Bytes, ranges: bool) -> TestOrigin {
    let mut b = Behaviour::serving(body.clone());
    b.etag = Some("\"v1\"".into());
    if !ranges {
        b.support_ranges = false;
        b.advertise_accept_ranges = false;
    }
    TestOrigin::start(b).await.unwrap()
}

/// Download to the gate, swap the part file for another of the same length
/// while the session waits there, then open the gate.
async fn swapped_at_the_gate(ranges: bool) {
    let what = if ranges { "segmented" } else { "one stream" };
    let body = Behaviour::pseudo_random(4 * MIB);
    let origin = origin(&body, ranges).await;
    let out = Out::new(if ranges { "gate-seg" } else { "gate-one" });
    let gate = PublishGate::new();
    let mut req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    req.publish_gate = Some(gate.clone());
    let session = DownloadSession::prepare(req, config(), link()).await.unwrap();
    let last: Arc<Mutex<Option<Instant>>> = Arc::default();
    let sink = last.clone();
    let run = tokio::spawn(session.run(move |s| {
        if s.length_known && s.committed_bytes == s.total_bytes {
            sink.lock().unwrap().get_or_insert_with(Instant::now);
        }
    }));
    let deadline = Instant::now() + Duration::from_secs(60);
    while last.lock().unwrap().is_none() {
        assert!(Instant::now() < deadline, "{what}: the last byte never came");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The checks before publishing take well under this for 4 MiB; the
    // session is then waiting at the gate, with the part verified.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!run.is_finished(), "{what}: the session waits at the gate");
    assert!(!out.0.exists(), "{what}: nothing published before the gate opens");

    // The swap: the download's file renamed aside, another under its name.
    std::fs::rename(out.part(), out.aside()).expect("the part file can be renamed while it is guarded (the guard shares DELETE)");
    let planted = vec![b'E'; body.len()];
    std::fs::write(out.part(), &planted).unwrap();

    gate.open_to(out.0.clone());
    let result = tokio::time::timeout(Duration::from_secs(60), run).await.expect("the session ends").unwrap();
    match &result {
        Ok(summary) => panic!("{what}: published after the part file was replaced: {}", summary.destination.display()),
        Err(e) => {
            let text = e.to_string();
            eprintln!("{what}: {text}");
            assert!(text.contains("replaced"), "{what}: the failure says the file was replaced: {text}");
        }
    }
    assert!(!out.0.exists(), "{what}: the destination is untouched: {:?}", std::fs::read(&out.0).ok().map(|b| b.len()));
    assert_eq!(std::fs::read(out.part()).unwrap(), planted, "{what}: the other file is left as it was");
    assert_eq!(std::fs::read(out.aside()).unwrap(), body.as_ref(), "{what}: the download's own file is left as it was");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_part_file_replaced_while_it_waits_at_the_publish_gate_is_never_published() {
    swapped_at_the_gate(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_streams_part_file_replaced_at_the_publish_gate_is_never_published_either() {
    swapped_at_the_gate(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_symbolic_link_under_the_part_files_name_is_never_written_through() {
    for ranges in [true, false] {
        let what = if ranges { "segmented" } else { "one stream" };
        let body = Behaviour::pseudo_random(2 * MIB);
        let origin = origin(&body, ranges).await;
        let out = Out::new(if ranges { "link-seg" } else { "link-one" });
        let mine = b"a file of the user's, not to be written over".to_vec();
        std::fs::write(out.victim(), &mine).unwrap();
        #[cfg(target_os = "linux")]
        std::os::unix::fs::symlink(out.victim(), out.part()).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(out.victim(), out.part())
            .expect("a file symbolic link: needs Developer Mode (on here) or the right to create symbolic links");

        let result = match DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), config(), link()).await {
            Ok(session) => tokio::time::timeout(Duration::from_secs(60), session.run(|_| {})).await.expect("the session ends").map(|s| s.destination),
            Err(e) => Err(e),
        };
        assert!(result.is_err(), "{what}: a download through a link finished: {result:?}");
        eprintln!("{what}: {}", result.unwrap_err());
        assert_eq!(std::fs::read(out.victim()).unwrap(), mine, "{what}: the file behind the link is untouched");
        assert!(!out.0.exists(), "{what}: nothing published");
    }
}

/// A second name (a hard link) for the part file has the same file id, so
/// the identity check cannot tell it apart, and need not: it is the same
/// file. What matters is that it gives nobody a way to change the bytes
/// between the checks and the publish. The guard is on the file, not on one
/// of its names, so a write through the other name is refused as one through
/// the part's is, and what is published is what was downloaded.
///
/// Windows: Linux has no sharing modes. There the part file's own permissions
/// keep other users from writing it under any name.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hard_link_to_the_part_file_gives_no_way_to_change_what_is_published() {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_USER_MAPPED_FILE: i32 = 1224;
    for ranges in [true, false] {
        let what = if ranges { "segmented" } else { "one stream" };
        let body = Behaviour::pseudo_random(4 * MIB);
        let origin = origin(&body, ranges).await;
        let out = Out::new(if ranges { "hard-seg" } else { "hard-one" });
        let gate = PublishGate::new();
        let mut req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
        req.publish_gate = Some(gate.clone());
        let session = DownloadSession::prepare(req, config(), link()).await.unwrap();
        let last: Arc<Mutex<Option<Instant>>> = Arc::default();
        let sink = last.clone();
        let run = tokio::spawn(session.run(move |s| {
            if s.length_known && s.committed_bytes == s.total_bytes {
                sink.lock().unwrap().get_or_insert_with(Instant::now);
            }
        }));
        let deadline = Instant::now() + Duration::from_secs(60);
        while last.lock().unwrap().is_none() {
            assert!(Instant::now() < deadline, "{what}: the last byte never came");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!run.is_finished(), "{what}: the session waits at the gate");

        std::fs::hard_link(out.part(), out.aside()).expect("a second name for the part file");
        for name in [out.aside(), out.part()] {
            let write = std::fs::OpenOptions::new().write(true).open(&name).map(|_| ());
            assert_eq!(write.unwrap_err().raw_os_error(), Some(ERROR_SHARING_VIOLATION), "{what}: {} opened for writing", name.display());
            let cut = std::fs::OpenOptions::new().write(true).truncate(true).open(&name).map(|_| ());
            assert!(matches!(cut.unwrap_err().raw_os_error(), Some(ERROR_SHARING_VIOLATION | ERROR_USER_MAPPED_FILE)), "{what}: {} cut short", name.display());
        }

        gate.open_to(out.0.clone());
        let summary = tokio::time::timeout(Duration::from_secs(60), run).await.expect("the session ends").unwrap().unwrap();
        assert_eq!(summary.destination, out.0, "{what}");
        assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "{what}: the published file is what was downloaded");
        assert!(!out.part().exists(), "{what}: the part's name is gone");
    }
}
