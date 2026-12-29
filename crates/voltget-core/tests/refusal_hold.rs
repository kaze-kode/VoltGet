// SPDX-License-Identifier: AGPL-3.0-only
//! A refusal is not a failure of the download's only path while its origin is
//! serving (W2 F14/F16, IDM-REA feature 2).
//!
//! An origin that answers `503` or `429` with a `Retry-After` is reachable and
//! has said when to come back. On the download's only path, a run of such
//! refusals one back-off apart used to bench the link at its fifth, which
//! ended the attempt with nothing left to carry it — during a 30 s outage of
//! an origin that had been delivering, and for downloads waiting their turn
//! at an origin that serves one response at a time. The only path now waits,
//! as told, while the origin is serving this network; an origin that never
//! delivers is benched exactly as before (`link_recovery.rs`).
//!
//! Its own test binary: the deliveries an origin made are kept for the
//! process (`net::deadlines`), so these runs share nothing with other tests;
//! within it, each test has its own origin (port) and adapter, so their
//! records never meet.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::scheduler::policy::LinkHealth;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::telemetry::ProgressSnapshot;
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn iface(if_index: u32, name: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: name.to_string(),
        description: "synthetic test adapter".to_string(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

/// Production rules on shorter clocks, as `link_recovery.rs` runs them, with
/// requests of at most 512 KiB (`max_chunk` bounds a stream request too): a
/// download keeps asking, so a refusal spell meets new requests whatever was
/// already in flight when it began.
fn quick() -> SessionConfig {
    let mut c = SessionConfig {
        boost: BoostMode::Auto,
        telemetry_interval: Duration::from_millis(100),
        checkpoint_interval: Duration::from_millis(300),
        link_rejoin_after: Duration::from_secs(600),
        ..SessionConfig::default()
    };
    c.controller.observation_window = Duration::from_millis(900);
    c.controller.settle = Duration::from_millis(300);
    c.controller.min_segment = 256 * KIB;
    c.chunk_policy.min_chunk = 256 * KIB;
    c.chunk_policy.max_chunk = 512 * KIB;
    c.chunk_policy.target_chunk_duration = Duration::from_millis(500);
    c.chunk_policy.tail_threshold = 4 * MIB;
    c.min_steal_bytes = 128 * KIB;
    c.permits = ConnectionPermits::new(c.limits);
    c
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        Self(std::env::temp_dir().join(format!("voltget-hold-{tag}-{}.bin", std::process::id())))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// What the run saw of its one link.
#[derive(Default)]
struct Seen {
    offline: usize,
    failovers: u64,
    most_in_a_row: u32,
}

fn watch(seen: Arc<Mutex<Seen>>, if_index: u32) -> impl Fn(&ProgressSnapshot) + Send + Sync + 'static {
    move |s: &ProgressSnapshot| {
        let mut seen = seen.lock().unwrap();
        for l in s.links.iter().filter(|l| l.interface_id == if_index) {
            seen.offline += usize::from(l.health == LinkHealth::Offline);
            seen.failovers = seen.failovers.max(l.failovers);
            seen.most_in_a_row = seen.most_in_a_row.max(l.consecutive_errors);
        }
    }
}

/// F14's shape on one link: an origin that was delivering goes into an 18 s
/// `503` outage with `Retry-After: 2` — about nine back-offs, where the fifth
/// benched the only link before. The link waits it out and the file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_only_path_waits_out_an_outage_of_an_origin_that_was_delivering() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("voltget_core::net::pacing=debug,voltget_core::session=debug"))
        .with_test_writer()
        .try_init();
    let mut b = Behaviour::serving(Behaviour::pseudo_random((24 * MIB) as usize));
    b.throttle_bps = Some(2 * MIB);
    let o = Arc::new(TestOrigin::start(b).await.unwrap());
    let out = TempFile::new("outage");
    let seen = Arc::new(Mutex::new(Seen::default()));
    let session = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), quick(), vec![iface(5101, "HoldEthernet")])
        .await
        .unwrap();
    let w = watch(seen.clone(), 5101);
    let outage = async {
        let t0 = Instant::now();
        while o.stats().body_bytes_sent.load(Ordering::Relaxed) < 2 * MIB {
            assert!(t0.elapsed() < Duration::from_secs(30), "the download never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        o.set(|b| {
            b.force_status = Some(503);
            b.retry_after_secs = Some(2);
        });
        tokio::time::sleep(Duration::from_secs(18)).await;
        o.set(|b| {
            b.force_status = None;
            b.retry_after_secs = None;
        });
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(120), async { tokio::join!(session.run(move |s| w(&s)), outage) })
        .await
        .expect("the download ends");
    let summary = result.unwrap_or_else(|e| panic!("the download outlasts the outage: {e}"));
    assert_eq!(std::fs::read(&out.0).unwrap(), o.body().as_ref(), "the file is exact");
    let seen = seen.lock().unwrap();
    eprintln!(
        "MEASURE outage refused_in_a_row={} offline_samples={} failovers={} elapsed={:?}",
        seen.most_in_a_row, seen.offline, seen.failovers, summary.elapsed
    );
    assert!(seen.most_in_a_row >= 5, "the outage refused at least five back-offs in a row ({}): nothing was tested", seen.most_in_a_row);
    assert_eq!((seen.offline, seen.failovers), (0, 0), "the only path was benched while its origin was reachable");
}

/// F16's shape: an origin that serves one response at a time and refuses
/// the rest with `Retry-After: 0`. Download A holds the one slot with a
/// single 16 s response (one connection, the whole file as one range); B,
/// waiting its turn, is refused for far longer than five back-offs while the
/// origin serves A. B is never benched, and both files are exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_waiting_its_turn_at_a_busy_origin_is_not_benched() {
    let mut b = Behaviour::serving(Behaviour::pseudo_random((16 * MIB) as usize));
    b.throttle_bps = Some(MIB);
    let o = Arc::new(TestOrigin::start(b).await.unwrap());
    let (out_a, out_b) = (TempFile::new("turn-a"), TempFile::new("turn-b"));
    let single = SessionConfig { boost: BoostMode::SingleConnection, ..quick() };
    // Probed while the origin takes everyone, so both sessions exist; then it
    // serves one response at a time.
    let a = DownloadSession::prepare(DownloadRequest::new(o.url("/a.bin"), &out_a.0).unwrap(), single, vec![iface(5201, "HoldEthernet")])
        .await
        .unwrap();
    let bs = DownloadSession::prepare(DownloadRequest::new(o.url("/b.bin"), &out_b.0).unwrap(), quick(), vec![iface(5201, "HoldEthernet")])
        .await
        .unwrap();
    o.set(|b| {
        b.max_concurrent = Some(1);
        b.busy_status = 429;
        b.retry_after_secs = Some(0);
    });
    let (seen_a, seen_b) = (Arc::new(Mutex::new(Seen::default())), Arc::new(Mutex::new(Seen::default())));
    let (wa, wb) = (watch(seen_a.clone(), 5201), watch(seen_b.clone(), 5201));
    let first = async {
        let r = a.run(move |s| wa(&s)).await;
        // A is done: the origin takes everyone again, so B's turn is short.
        o.set(|b| b.max_concurrent = None);
        r
    };
    let second = async {
        let t0 = Instant::now();
        while o.stats().active_responses.load(Ordering::Relaxed) == 0 {
            assert!(t0.elapsed() < Duration::from_secs(30), "A never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bs.run(move |s| wb(&s)).await
    };
    let (ra, rb) = tokio::time::timeout(Duration::from_secs(120), async { tokio::join!(first, second) })
        .await
        .expect("the downloads end");
    ra.unwrap_or_else(|e| panic!("download a completes: {e}"));
    rb.unwrap_or_else(|e| panic!("download b completes: {e}"));
    assert_eq!(std::fs::read(&out_a.0).unwrap(), o.body().as_ref());
    assert_eq!(std::fs::read(&out_b.0).unwrap(), o.body().as_ref());
    let refused = o.stats().throttled_responses.load(Ordering::Relaxed);
    let sb = seen_b.lock().unwrap();
    eprintln!(
        "MEASURE turn refused={refused} b_refused_in_a_row={} b_offline_samples={} b_failovers={}",
        sb.most_in_a_row, sb.offline, sb.failovers
    );
    assert!(sb.most_in_a_row >= 5, "B was refused fewer than five back-offs in a row ({}): nothing was tested", sb.most_in_a_row);
    assert_eq!((sb.offline, sb.failovers), (0, 0), "the download waiting its turn was benched");
}
