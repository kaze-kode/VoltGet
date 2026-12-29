// SPDX-License-Identifier: AGPL-3.0-only
//! W2-F13: a response that goes silent mid-body on a link whose other
//! connections are free must be taken over after `lease_idle_timeout`
//! (6 s), never left to `body_idle_timeout` (20 s).
//!
//! net_torture's N-NET-12 loop (`stalls_mid_body_loop`, one link, Volt Boost
//! Auto, paced per connection, 256 KiB responses) waited the 20 s out in about
//! one run in three, on C1 and on the W2 candidate alike. This file is the
//! same download driven at the session level, so the cause can be seen and
//! held: `f13_diag` (ignored) repeats it with every Volt Boost decision and,
//! with `VOLTGET_F13_LOG`, the session's debug log.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn only_link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(976),
        ipv6_if_index: 976,
        name: "OnlyLink".into(),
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
        Self(std::env::temp_dir().join(format!("voltget-f13-{tag}-{}-{n}.bin", std::process::id())))
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for ext in ["voltget-part", "voltget-resume", "voltget-resume.bak", "voltget-resume.tmp"] {
            let _ = std::fs::remove_file(self.0.with_extension(format!("bin.{ext}")));
        }
    }
}

/// One N-NET-12 download: what it took, and the origin's view of the stall.
struct Run {
    elapsed: Duration,
    exact: bool,
    stalled: u64,
    /// From the silent response's last byte to the request that took over
    /// the offset after it.
    takeover: Option<Duration>,
    decisions: String,
    peak_connections: usize,
}

async fn one_run(cfg: SessionConfig) -> Run {
    let quiet_after = 64 * KIB;
    let body = Behaviour::pseudo_random(3 * MIB as usize);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(MIB);
    b.max_range_len = Some(256 * KIB);
    let origin = Arc::new(TestOrigin::start(b).await.unwrap());
    let out = TempFile::new("stall");
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, only_link()).await.unwrap();
    // Armed once the download has bytes, as net_torture arms it: the stall
    // lands on a range, not on the first request.
    let armed = Arc::new(AtomicBool::new(false));
    let (o, a) = (origin.clone(), armed.clone());
    let started = Instant::now();
    let summary = tokio::time::timeout(
        Duration::from_secs(120),
        session.run(move |p| {
            if p.committed_bytes > 0 && !a.swap(true, Ordering::SeqCst) {
                o.set(|b| {
                    b.stall_sources = vec![("127.0.0.1".parse().unwrap(), quiet_after)];
                    b.stall_limit = Some(1);
                });
            }
        }),
    )
    .await
    .expect("the download hung")
    .expect("the download failed");
    let elapsed = started.elapsed();
    let exact = std::fs::read(&out.0).map(|f| f == body.as_ref()).unwrap_or(false);
    let spans = origin.stats().spans();
    let takeover = spans
        .iter()
        .filter(|s| s.end - s.start == quiet_after)
        .filter_map(|s| {
            let quiet = s.last_byte?;
            spans
                .iter()
                .filter(|t| t.start <= s.end && s.end < t.end.max(t.start + 1) && t.requested.is_some_and(|r| r > quiet))
                .filter_map(|t| t.requested)
                .min()
                .map(|t| t - quiet)
        })
        .min();
    let decisions = summary
        .boost
        .decisions
        .iter()
        .filter(|d| d.to != d.from)
        .map(|d| format!("{:.2}s:{}->{}({:?})", d.at.as_secs_f64(), d.from, d.to, d.why))
        .collect::<Vec<_>>()
        .join(" ");
    Run {
        elapsed,
        exact,
        stalled: origin.stats().stalled_responses.load(Ordering::Relaxed),
        takeover,
        decisions,
        peak_connections: summary.boost.peak_connections,
    }
}

/// The first request of a link held at one connection goes silent after
/// 64 KiB; the link's other worker slots are parked by the level. Before
/// W2-F13 nobody asked for work while the silent request held the only
/// admitted slot, so it was left to `body_idle_timeout`; a parked slot now
/// replaces it once it has committed nothing for `lease_idle_timeout`.
///
/// The level is pinned at one (diagnostics; stealing behaves as in Auto) so
/// the silent request is certainly the only admitted one: in Auto the same
/// holds whenever the level falls to one with the silent request on slot 0,
/// as the tail does once less than two tail segments are left (`f13_diag`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_request_on_the_only_admitted_connection_is_replaced_by_a_parked_slot() {
    let quiet_after = 64 * KIB;
    let body = Behaviour::pseudo_random(3 * MIB as usize);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(MIB);
    b.max_range_len = Some(256 * KIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("replaced");
    let cfg = SessionConfig {
        pin_connections: Some(1),
        lease_idle_timeout: Duration::from_secs(1),
        body_idle_timeout: Duration::from_secs(10),
        ..SessionConfig::default()
    };
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, only_link()).await.unwrap();
    // Armed after the probe: the first response of the download goes silent.
    origin.set(|b| {
        b.stall_sources = vec![("127.0.0.1".parse().unwrap(), quiet_after)];
        b.stall_limit = Some(1);
    });
    let summary = tokio::time::timeout(Duration::from_secs(60), session.run(|_| {}))
        .await
        .expect("the download hung")
        .expect("the download failed");

    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "not the origin's file");
    assert_eq!(origin.stats().stalled_responses.load(Ordering::Relaxed), 1, "the stall did not happen once");
    let spans = origin.stats().spans();
    let silent = spans.iter().find(|s| s.end - s.start == quiet_after).expect("no silent response");
    let quiet = silent.last_byte.expect("the silent response sent nothing");
    // The request that took over the offset where the silent one stopped.
    let next = spans
        .iter()
        .filter(|t| t.start <= silent.end && silent.end < t.end.max(t.start + 1) && t.requested.is_some_and(|r| r > quiet))
        .filter_map(|t| t.requested)
        .min()
        .expect("nothing ever asked for the silent request's bytes again");
    let took = next - quiet;
    assert!(
        took < Duration::from_secs(3),
        "the silent request was waited out ({took:?}; takeover after 1 s of nothing, body idle 10 s)"
    );
    // A different connection, not the silent one asking again.
    let by = spans.iter().find(|t| t.requested == Some(next)).unwrap();
    assert_ne!(by.conn, silent.conn, "taken over on the silent connection itself");
    assert!(summary.boost.peak_connections <= 2, "more than a replacement: {} connections", summary.boost.peak_connections);
}

/// The N-NET-12 download, `VOLTGET_F13_RUNS` times (20), under the app's own
/// policy (6 s takeover, 20 s body idle): one line per run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "W2-F13 diagnosis: VOLTGET_F13_RUNS (20), VOLTGET_F13_LOG (a file for the debug log)"]
async fn f13_diag() {
    if let Some(path) = std::env::var_os("VOLTGET_F13_LOG") {
        let file = std::fs::File::create(path).unwrap();
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("voltget_core=debug"))
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .try_init();
    }
    let runs: usize = std::env::var("VOLTGET_F13_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
    let mut slow = 0;
    for i in 0..runs {
        tracing::info!("F13 RUN {i} START");
        let r = one_run(SessionConfig::default()).await;
        let waited_out = r.takeover.is_none_or(|t| t >= Duration::from_secs(19));
        slow += usize::from(waited_out);
        tracing::info!("F13 RUN {i} END waited_out={waited_out}");
        println!(
            "F13 run {i:2}: {} in {:.2}s, exact {}, stalled {}, takeover {:?}, peak conns {}, levels [{}]",
            if waited_out { "WAITED OUT" } else { "taken over" },
            r.elapsed.as_secs_f64(),
            r.exact,
            r.stalled,
            r.takeover.map(|t| format!("{:.2}s", t.as_secs_f64())),
            r.peak_connections,
            r.decisions
        );
    }
    println!("F13 waited out {slow}/{runs}");
}
