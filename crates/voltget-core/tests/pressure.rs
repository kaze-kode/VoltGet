// SPDX-License-Identifier: AGPL-3.0-only
//! Pressure through the real session (Phase G): a busy origin that queues
//! requests beyond its workers, what the session tells each link's
//! controller about it, the two pressure rules side by side, and the flight
//! recorder that lets a decision taken in a download be replayed in a test.
//!
//! The origin is `Behaviour::hold_above`: a fixed number of workers, and a
//! request beyond them has its headers answered and its body held —
//! connection open, nothing delivered — until a response ends. That is the
//! shape of Program 06's D1 origin, where requests above the served width
//! were given back unanswered while the link delivered at full rate, and
//! the legacy rule read each as an error: 32 → 24 → 18 → 14 → 11 → 9 → 7 in
//! six seconds while throughput rose.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::{BoostMode, ChangeReason, PressureRule};
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(9801),
        ipv6_if_index: 9801,
        name: "LinkA".into(),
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

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        Self(std::env::temp_dir().join(format!("voltget-pressure-{tag}-{}.bin", std::process::id())))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Controller clocks scaled down so a decision takes under a second; every
/// rule the production one (as the benchmarks' `quick`).
fn quick() -> SessionConfig {
    let mut c = SessionConfig {
        boost: BoostMode::Auto,
        telemetry_interval: Duration::from_millis(100),
        checkpoint_interval: Duration::from_millis(500),
        ..SessionConfig::default()
    };
    c.controller.observation_window = Duration::from_millis(900);
    c.controller.settle = Duration::from_millis(300);
    c.controller.ceiling_hold = Duration::from_secs(4);
    c.controller.max_ceiling_hold = Duration::from_secs(16);
    c.controller.throttle_hold = Duration::from_secs(3);
    c.controller.min_segment = 256 * KIB;
    c.chunk_policy.min_chunk = 256 * KIB;
    c.chunk_policy.max_chunk = 8 * MIB;
    c.chunk_policy.target_chunk_duration = Duration::from_millis(500);
    c.chunk_policy.tail_threshold = 4 * MIB;
    c.min_steal_bytes = 128 * KIB;
    c.permits = ConnectionPermits::new(c.limits);
    c
}

/// One download of `origin` on one link; the file must come out exact.
async fn download(origin: &TestOrigin, cfg: SessionConfig, tag: &str) -> DownloadSummary {
    let out = TempFile::new(tag);
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, link()).await.unwrap();
    let summary = tokio::time::timeout(Duration::from_secs(180), session.run(|_| {}))
        .await
        .expect("the download ends")
        .expect("the download completes");
    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "{tag}: exact file");
    summary
}

/// A worker-pool origin of `width` workers, each response paced to
/// `per_connection` bytes/s: more connections pay up to the width, and above
/// it a request waits, headers answered and body held, for as long as the
/// responses ahead of it take — longer than the session's grace for a
/// request that delivers nothing.
async fn worker_pool(width: usize, per_connection: u64, size: u64) -> TestOrigin {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.hold_above = Some(width);
    b.throttle_bps = Some(per_connection);
    TestOrigin::start(b).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_pool_origin_serves_at_most_its_width_and_the_flight_replays() {
    if std::env::var_os("VOLTGET_TEST_TRACE").is_some() {
        let _ = tracing::subscriber::set_global_default(
            tracing_subscriber::fmt().with_max_level(tracing::Level::DEBUG).with_ansi(false).with_writer(std::io::stderr).finish(),
        );
    }
    let origin = worker_pool(6, 2 * MIB, 24 * MIB).await;
    let summary = download(&origin, quick(), "pool").await;
    let spans = origin.stats().spans();
    let served: Vec<u64> = spans.iter().map(|s| s.end - s.start).collect();
    let mut sorted = served.clone();
    sorted.sort_unstable();
    println!(
        "spans {}: served mean {} min {} p50 {} max {}; request_bytes_mean {}, exact_ends {}, sizing {:?}",
        spans.len(),
        served.iter().sum::<u64>() / spans.len().max(1) as u64,
        sorted.first().unwrap_or(&0),
        sorted.get(sorted.len() / 2).unwrap_or(&0),
        sorted.last().unwrap_or(&0),
        summary.boost.transfer.request_bytes_mean,
        summary.boost.transfer.exact_ends,
        summary.boost.transfer.sizing.iter().take(12).map(|x| (x.at.as_millis(), x.bytes, format!("{:?}", x.sizing))).collect::<Vec<_>>()
    );
    println!(
        "pool width 6: requests {}, sockets {}, origin connections {}, placements {:?}, first byte {:?}, end to request {:?}",
        summary.boost.requests,
        summary.boost.transfer.sockets_used,
        origin.stats().connections_total(),
        summary.boost.transfer.placements,
        summary.boost.transfer.first_byte,
        summary.boost.transfer.end_to_request
    );
    // Served at most `width` at once: the origin's own count, independent of
    // anything the engine reports.
    assert!(origin.stats().peak_workers() <= 6, "peak workers {}", origin.stats().peak_workers());
    let flight = summary.boost.flight.values().next().expect("the link's flight");
    assert!(!flight.frames.is_empty());
    assert!(!flight.truncated, "{} frames", flight.frames.len());
    assert!(flight.replays_identically(), "a fresh controller fed the recorded inputs decides the same");
    let rows = flight.rows();
    assert_eq!(rows.len(), flight.frames.len());
    let peak_target = rows.iter().map(|r| r.target).max().unwrap_or(0);
    for d in &summary.boost.decisions {
        println!("decision {:>6} ms {:?} {} -> {} {:?} active {} errors {}", d.at.as_millis(), d.state, d.from, d.to, d.why, d.active_connections, d.errors);
    }
    for r in &rows {
        println!("frame {:>6} ms {} target {} active {:?} {:?}", r.at_ms, r.event, r.target, r.active_connections, r.reason);
    }
    println!(
        "pool width 6: peak workers {}, peak target {peak_target}, errors {}, unanswered {}, decisions {}, frames {}",
        origin.stats().peak_workers(),
        summary.boost.errors,
        summary.boost.unanswered,
        summary.boost.decisions.len(),
        rows.len()
    );
}

/// **Owner's case 1 through the session (Program 06 D1).** A busy origin of
/// 16 workers; the level climbs past the width and the requests above it
/// are given back unanswered, one per connection per grace, while the link
/// carries the whole width. Under the legacy rule they are errors and the
/// level collapses below the width; under the causal rule they are pressure
/// without a loss, the level holds, and the throughput rule brings it back to
/// the width as a knee.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_legacy_rule_collapses_below_a_busy_origins_width_and_the_causal_rule_holds_it() {
    const WIDTH: usize = 16;
    for rule in [PressureRule::Legacy, PressureRule::Causal] {
        let origin = worker_pool(WIDTH, 512 * KIB, 128 * MIB).await;
        let mut cfg = quick();
        cfg.controller.pressure_rule = rule;
        // Requests of a megabyte: two seconds of one worker, so a request
        // above the width waits past the grace, and the level's requests
        // never hold the whole file at once (a file held whole has nothing
        // free, and workers then split one another's requests instead).
        cfg.chunk_policy.max_chunk = MIB;
        let summary = download(&origin, cfg, &format!("width-{rule:?}")).await;
        assert!(origin.stats().peak_workers() <= WIDTH);
        let flight = summary.boost.flight.values().next().expect("the link's flight");
        let rows = flight.rows();
        // The body of the download: once the level first stood above the
        // width, and while enough remains that the tail does not shrink it.
        let above = rows.iter().position(|r| r.target > WIDTH);
        let body: Vec<_> = above.map(|i| rows[i..].iter().filter(|r| r.remaining_bytes >= 16 * MIB).collect()).unwrap_or_default();
        let peak = rows.iter().map(|r| r.target).max().unwrap_or(0);
        let min_after = body.iter().map(|r| r.target).min().unwrap_or(0);
        let error_cuts = rows.iter().filter(|r| r.reason == Some(ChangeReason::Errors)).count();
        println!(
            "{rule:?}: peak level {peak}, lowest level after it {min_after}, cuts on errors {error_cuts}, errors {}, unanswered {}, requests {}, sockets {}, {:.1} s",
            summary.boost.errors,
            summary.boost.unanswered,
            summary.boost.requests,
            summary.boost.transfer.sockets_used,
            summary.elapsed.as_secs_f64()
        );
        assert!(above.is_some(), "{rule:?}: the level never stood above the width: peak {peak}");
        match rule {
            PressureRule::Legacy => {
                assert!(summary.boost.errors > 0, "legacy: the unanswered requests are errors");
                assert!(error_cuts >= 1, "legacy: the errors cut the level");
            }
            PressureRule::Causal => {
                assert!(summary.boost.unanswered > 0, "causal: the unanswered requests were seen");
                assert_eq!(summary.boost.errors, 0, "causal: and none was an error");
                assert!(min_after >= WIDTH * 3 / 4, "causal: never more than one cut below the width: lowest {min_after}");
            }
        }
    }
}
