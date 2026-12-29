// SPDX-License-Identifier: AGPL-3.0-only
//! RC2 issue 11: a download's finishing work is shown as finishing, and its
//! time is not its transfer's.
//!
//! On a slow disk the final save before the file takes its name takes the
//! disk's own time (1 GiB on a 5,400 rpm disk: 1.1-4.4 s of transfer, then
//! 9-12 s of final flush). Here every sync of this test's part file is held
//! (`test_hooks::hold_syncs`), a slow disk's flush made as long as the test
//! needs, and a real download from a loopback origin finishes behind it.
//! What is checked: the moment the last byte is in, the download is
//! Verifying, with no speed, no time left and no live transfer telemetry
//! (never the last speed, frozen); its transfer time stops at the last byte
//! while its finishing time grows; once Completed, the finishing time is
//! recorded beside the transfer's and is not in it. The file is exact.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{CoreConfig, CoreEvent, CreateDownloadRequest, DownloadDetails, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
/// Each sync of the part file: the final save is at least one of them.
const HOLD: Duration = Duration::from_millis(1500);

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(911),
        ipv6_if_index: 911,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for the finishing test".into(),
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

/// The test's own folder, removed with it.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-finishing-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn core(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    VoltGetCore::start(cfg).await.expect("core starts")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_final_save_is_shown_as_finishing_and_timed_apart_from_the_transfer() {
    use voltget_core::session::test_hooks::hold_syncs;
    let dir = scratch("slowsave");
    // The part file is staged under this test's own folder: its name is in
    // the part file's path, and in no other test's.
    let marker = dir.0.file_name().unwrap().to_string_lossy().into_owned();
    let body = Behaviour::pseudo_random(6 * MIB as usize);
    let mut b = Behaviour::serving(body.clone());
    b.etag = Some("\"v1\"".into());
    // About 4 MiB/s: the transfer lasts a second or two and reports progress.
    b.throttle_bps = Some(MIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let c = core(&dir.0).await;
    let mut rx = c.subscribe_events();
    let events: Arc<Mutex<Vec<(Instant, CoreEvent)>>> = Arc::default();
    let sink = events.clone();
    let listener = tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(e) => sink.lock().unwrap().push((Instant::now(), e)),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return,
            }
        }
    });

    hold_syncs(&marker, HOLD);
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("finishing.bin".into());
    let id = c.create_download(req).await.unwrap();

    // Readings while it finishes: Verifying, no speed, the transfer frozen at
    // its last byte, the finishing growing.
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut finishing: Vec<DownloadDetails> = Vec::new();
    let done = loop {
        let d = c.get_download(id).await.unwrap();
        match d.summary.state {
            DownloadState::Completed => break d,
            DownloadState::Verifying => finishing.push(d),
            DownloadState::Failed | DownloadState::Cancelled => panic!("ended {:?}: {:?}", d.summary.state, d.summary.error),
            _ => {}
        }
        assert!(Instant::now() < deadline, "never completed");
        tokio::time::sleep(Duration::from_millis(40)).await;
    };
    hold_syncs(&marker, Duration::ZERO);
    let path = PathBuf::from(&done.summary.destination);
    assert_eq!(hex::encode(Sha256::digest(std::fs::read(&path).unwrap())), hex::encode(Sha256::digest(&body)), "the file is exact");

    // While it finished.
    assert!(finishing.len() >= 2, "the final save was not seen as finishing: {} readings", finishing.len());
    for d in &finishing {
        assert_eq!(d.summary.downloaded_bytes, body.len() as u64, "finishing: every byte is in");
        assert_eq!((d.summary.speed_bps, d.summary.eta_seconds), (0, None), "finishing: no speed, no time left");
        assert!(d.volt_boost.is_none(), "finishing: no live transfer telemetry");
        assert!(d.per_interface.iter().all(|c| c.speed_bps == 0), "finishing: no network speed {:?}", d.per_interface);
        assert!(d.finishing_since_unix_ms.is_some() && d.run_started_unix_ms.is_some(), "finishing, live");
    }
    let (first, last) = (&finishing[0], &finishing[finishing.len() - 1]);
    assert_eq!(first.transfer_millis, last.transfer_millis, "the transfer time stops at the last byte");
    assert!(last.finishing_millis > first.finishing_millis, "the finishing time grows: {:?} then {:?}", first.finishing_millis, last.finishing_millis);

    // Once Completed: recorded apart, nothing live.
    let (transfer, finish) = (done.transfer_millis.expect("the transfer was timed"), done.finishing_millis.expect("the finishing was timed"));
    eprintln!("transfer {transfer} ms, finishing {finish} ms, {} readings while finishing", finishing.len());
    assert_eq!(done.transfer_millis, first.transfer_millis, "the transfer time is the same after the finishing");
    assert!(finish >= HOLD.as_millis() as u64, "the held final save is finishing: {finish} ms");
    assert_eq!((done.finishing_since_unix_ms, done.run_started_unix_ms), (None, None));
    assert!(
        done.history.iter().any(|h| h.state == DownloadState::Verifying),
        "the history says it was finishing: {:?}",
        done.history.iter().map(|h| h.state).collect::<Vec<_>>()
    );

    // The events: Verifying, with no speed, before Completed; no transfer
    // event after it (the last speed never shows again, frozen).
    tokio::time::sleep(Duration::from_millis(100)).await;
    listener.abort();
    let events = events.lock().unwrap().clone();
    let mine = |e: &CoreEvent| match e {
        CoreEvent::DownloadProgress(p) => p.id == id,
        CoreEvent::DownloadStateChanged { id: i, .. } | CoreEvent::DownloadCompleted { id: i, .. } => *i == id,
        _ => false,
    };
    let events: Vec<(Instant, CoreEvent)> = events.into_iter().filter(|(_, e)| mine(e)).collect();
    let at = |want: &dyn Fn(&CoreEvent) -> bool| events.iter().position(|(_, e)| want(e));
    let verifying = at(&|e| matches!(e, CoreEvent::DownloadStateChanged { state: DownloadState::Verifying, .. })).expect("the state change to Verifying");
    let completed = at(&|e| matches!(e, CoreEvent::DownloadCompleted { .. })).expect("Completed");
    assert!(verifying < completed);
    let finishing_progress: Vec<_> = events
        .iter()
        .filter_map(|(_, e)| match e {
            CoreEvent::DownloadProgress(p) if p.state == DownloadState::Verifying => Some(p),
            _ => None,
        })
        .collect();
    assert!(!finishing_progress.is_empty(), "a progress event says it is finishing");
    for p in &finishing_progress {
        assert_eq!((p.speed_bps, p.eta_seconds, p.downloaded_bytes), (0, None, body.len() as u64));
        assert!(p.volt_boost.is_none() && p.per_interface.iter().all(|c| c.speed_bps == 0));
    }
    let first_finishing = at(&|e| matches!(e, CoreEvent::DownloadProgress(p) if p.state == DownloadState::Verifying)).unwrap();
    assert!(
        !events[first_finishing..].iter().any(|(_, e)| matches!(e, CoreEvent::DownloadProgress(p) if p.state == DownloadState::Downloading)),
        "a transfer event after the finishing began"
    );
    // The finishing lasted the held save, from the last byte to Completed.
    let (began, ended) = (events[first_finishing].0, events[completed].0);
    assert!(ended - began >= HOLD, "finishing lasted {:?}", ended - began);
    c.shutdown().await.unwrap();
}
