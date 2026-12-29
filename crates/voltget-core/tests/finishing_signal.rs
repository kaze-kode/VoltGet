// SPDX-License-Identifier: AGPL-3.0-only
//! RC2 issue 11: the moment a download's last byte is in is reported, and
//! nothing after it, so the app can show the finishing work that follows
//! (the final sync, the checks, the publish; on a slow disk, seconds) as
//! finishing, never as a transfer stuck at its last speed
//! (`ProgressSnapshot::committed_bytes`).
//!
//! A segmented download from a loopback origin whose part file's syncs are
//! held (`test_hooks::hold_syncs`, a slow disk's flush): its last report
//! has every byte, it comes once, and from it to the summary is at least
//! the held final save, which `DownloadSummary::finishing_ms` measures
//! apart from `transfer_ms`. A download on one stream (an origin without
//! ranges) whose body ends between two reports says its last byte too.
//! The files are exact.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(912),
        ipv6_if_index: 912,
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

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-finish-{tag}-{}-{n}.bin", std::process::id())))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Each report: when it came, the bytes in, the length, and whether it is known.
type Reports = Arc<Mutex<Vec<(Instant, u64, u64, bool)>>>;

#[cfg(feature = "test-session-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_last_byte_is_reported_once_and_the_slow_save_after_it_is_finishing() {
    use voltget_core::session::test_hooks::hold_syncs;
    const HOLD: Duration = Duration::from_millis(800);
    let body = Behaviour::pseudo_random(8 * MIB as usize);
    let mut b = Behaviour::serving(body.clone());
    b.etag = Some("\"v1\"".into());
    b.throttle_bps = Some(2 * MIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("seg");
    let marker = out.0.file_name().unwrap().to_string_lossy().into_owned();
    hold_syncs(&marker, HOLD);
    let mut cfg = SessionConfig { telemetry_interval: Duration::from_millis(100), ..SessionConfig::default() };
    cfg.permits = ConnectionPermits::new(cfg.limits);
    let session = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), cfg, link()).await.unwrap();
    let reports: Reports = Arc::default();
    let sink = reports.clone();
    let summary = session
        .run(move |s| sink.lock().unwrap().push((Instant::now(), s.committed_bytes, s.total_bytes, s.length_known)))
        .await
        .expect("the download");
    let returned = Instant::now();
    hold_syncs(&marker, Duration::ZERO);
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "the file is exact");

    let reports = reports.lock().unwrap().clone();
    let size = body.len() as u64;
    let complete: Vec<_> = reports.iter().filter(|(_, c, t, k)| *k && *t == size && *c == size).collect();
    assert_eq!(complete.len(), 1, "the last byte is reported once: {} reports with every byte", complete.len());
    let last = reports.last().expect("reports");
    assert_eq!((last.1, last.2, last.3), (size, size, true), "the last report has every byte");
    assert!(reports.iter().rev().skip(1).all(|(_, c, _, _)| *c < size), "nothing is reported after it");
    // From that report on, the run is finishing: at least the held final
    // save, measured apart from the transfer.
    let finishing = returned - last.0;
    eprintln!("transfer {} ms, finishing {} ms (seen {finishing:?}), elapsed {:?}", summary.transfer_ms, summary.finishing_ms, summary.elapsed);
    assert!(finishing >= HOLD, "finishing after the last report took {finishing:?}");
    assert!(summary.finishing_ms >= HOLD.as_millis() as u64, "the summary's finishing: {} ms", summary.finishing_ms);
    assert!(summary.transfer_ms > 0, "the transfer was timed");
    let parts = Duration::from_millis(summary.transfer_ms + summary.finishing_ms);
    assert!(parts <= summary.elapsed && summary.elapsed - parts < Duration::from_millis(100), "{parts:?} of {:?}", summary.elapsed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_stream_reports_its_last_byte_when_the_body_ends() {
    let body = Behaviour::pseudo_random(3 * MIB as usize);
    let mut b = Behaviour::serving(body.clone());
    b.support_ranges = false;
    b.advertise_accept_ranges = false;
    b.throttle_bps = Some(4 * MIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("stream");
    // Reports far apart: the body ends between two of them.
    let mut cfg = SessionConfig { telemetry_interval: Duration::from_secs(30), ..SessionConfig::default() };
    cfg.permits = ConnectionPermits::new(cfg.limits);
    let session = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), cfg, link()).await.unwrap();
    let reports: Reports = Arc::default();
    let sink = reports.clone();
    session
        .run(move |s| sink.lock().unwrap().push((Instant::now(), s.committed_bytes, s.total_bytes, s.length_known)))
        .await
        .expect("the download");
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "the file is exact");
    let reports = reports.lock().unwrap().clone();
    let size = body.len() as u64;
    let last = reports.last().copied().expect("the last byte is reported");
    assert_eq!((last.1, last.2, last.3), (size, size, true), "the last report has every byte: {:?}", reports.iter().map(|r| r.1).collect::<Vec<_>>());
    assert_eq!(reports.iter().filter(|r| r.1 == size).count(), 1, "once");
}

/// An Add window's pre-download waits, verified, at its publish gate until
/// Download Now (RC2 issue 12). That wait is the user's: the summary keeps it
/// as `held_ms`, never as finishing work (review D3), and the parts still
/// add up to the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wait_at_a_publish_gate_is_neither_transfer_nor_finishing() {
    use voltget_core::session::PublishGate;
    const WAIT: Duration = Duration::from_millis(1500);
    let body = Behaviour::pseudo_random(4 * MIB as usize);
    let mut b = Behaviour::serving(body.clone());
    b.etag = Some("\"v1\"".into());
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("gate");
    let gate = PublishGate::new();
    let mut req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    req.publish_gate = Some(gate.clone());
    let mut cfg = SessionConfig { telemetry_interval: Duration::from_millis(100), ..SessionConfig::default() };
    cfg.permits = ConnectionPermits::new(cfg.limits);
    let session = DownloadSession::prepare(req, cfg, link()).await.unwrap();
    // Download Now comes WAIT after the last byte.
    let last: Arc<Mutex<Option<Instant>>> = Arc::default();
    let (seen, dest) = (last.clone(), out.0.clone());
    let opener = tokio::spawn(async move {
        loop {
            let at = *seen.lock().unwrap();
            if let Some(at) = at {
                tokio::time::sleep_until((at + WAIT).into()).await;
                gate.open_to(dest);
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let sink = last.clone();
    let summary = session
        .run(move |s| {
            if s.length_known && s.committed_bytes == s.total_bytes {
                sink.lock().unwrap().get_or_insert_with(Instant::now);
            }
        })
        .await
        .expect("the download");
    opener.await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "the file is exact");
    eprintln!("transfer {} ms, finishing {} ms, held {} ms, elapsed {:?}", summary.transfer_ms, summary.finishing_ms, summary.held_ms, summary.elapsed);
    assert!(summary.held_ms >= 700, "the wait for Download Now is held: {} ms", summary.held_ms);
    assert!(summary.finishing_ms < summary.held_ms, "the wait is not finishing: {} ms finishing, {} ms held", summary.finishing_ms, summary.held_ms);
    let parts = Duration::from_millis(summary.transfer_ms + summary.finishing_ms + summary.held_ms);
    assert!(parts <= summary.elapsed && summary.elapsed - parts < Duration::from_millis(100), "{parts:?} of {:?}", summary.elapsed);
}
