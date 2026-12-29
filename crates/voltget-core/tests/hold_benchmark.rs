// SPDX-License-Identifier: AGPL-3.0-only
//! Throughput hold benchmark: does the engine reach a path's ceiling quickly
//! and then *stay* there?
//!
//! A diagnostic, `#[ignore]`d. Each scenario runs the production engine (only
//! the progress cadence is the Core's 250 ms) against the test origin shaped
//! like a real path — a line capacity shared by every connection, a
//! per-connection rate (TCP's window over a round trip), jitter, a request
//! round trip, a handshake charged once per new connection and slow start —
//! and prints what the file received, second by second, with the level the
//! controller chose and how many connections the origin saw opened.
//!
//! ```text
//! cargo test --release -p voltget-core --test hold_benchmark -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The figures that matter for "found the speed and held it": time to 90 % of
//! the ceiling, the spread of the 1 s rate after that, how often the 1 s rate
//! fell 25 % or more below the steady median, how often the level changed
//! after the ceiling was reached, and connections opened per request.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::telemetry::ProgressSnapshot;
use voltget_testserver::{Behaviour, TestOrigin};

const MB: f64 = 1_000_000.0;
const MIB: u64 = 1024 * 1024;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(941),
        ipv6_if_index: 941,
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

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Sample {
    at: Duration,
    received: u64,
    committed: u64,
    displayed_bps: u64,
    active: usize,
    target: usize,
    opened: u64,
    requests: u64,
}

/// A progress snapshot, when it came, and the origin's connections opened
/// and requests seen at that moment.
type Snap = (Duration, ProgressSnapshot, u64, u64);

struct Run {
    samples: Vec<Sample>,
    elapsed: Duration,
    served: u64,
    boost: voltget_core::session::BoostReport,
}

async fn run(tag: &str, size: u64, shape: impl FnOnce(&mut Behaviour)) -> Run {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    shape(&mut b);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile(std::env::temp_dir().join(format!("voltget-hold-{tag}-{}.bin", std::process::id())));
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let cfg = SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(250), ..SessionConfig::default() };
    let session = DownloadSession::prepare(req, cfg, link()).await.unwrap();
    // The probe's own connection and request are not the transfer's.
    let (opened0, requests0) = (origin.stats().connections_total(), origin.stats().total_requests.load(Ordering::Relaxed));
    let snaps: Arc<Mutex<Vec<Snap>>> = Arc::default();
    let sink = snaps.clone();
    let st = origin.shared_stats();
    let start = Instant::now();
    let result = session
        .run(move |s| {
            let opened = st.connections_total();
            let requests = st.total_requests.load(Ordering::Relaxed);
            sink.lock().unwrap().push((start.elapsed(), s, opened, requests));
        })
        .await;
    let elapsed = start.elapsed();
    let summary = result.expect("download completes");
    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "exact file");
    let samples = snaps
        .lock()
        .unwrap()
        .iter()
        .map(|(at, s, opened, requests)| Sample {
            at: *at,
            received: s.links.iter().map(|l| l.bytes_received).sum(),
            committed: s.committed_bytes,
            displayed_bps: s.aggregate_bps,
            active: s.boost.active_connections,
            target: s.boost.target_connections,
            opened: opened - opened0,
            requests: requests - requests0,
        })
        .collect();
    Run { samples, elapsed, served: origin.stats().body_bytes_sent.load(Ordering::Relaxed), boost: summary.boost }
}

/// The committed rate over the trailing `window`, at each sample once the
/// window is full, in MB/s.
fn rate_series(samples: &[Sample], window: Duration) -> Vec<(Duration, f64)> {
    let mut out = Vec::new();
    for (i, s) in samples.iter().enumerate() {
        let Some(j) = samples[..i].iter().rposition(|p| s.at.saturating_sub(p.at) >= window) else { continue };
        let p = &samples[j];
        out.push((s.at, s.committed.saturating_sub(p.committed) as f64 / (s.at - p.at).as_secs_f64() / MB));
    }
    out
}

fn quantile(v: &[f64], q: f64) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f64 * q).round() as usize]
}

/// Report one scenario. `ceiling` is what the path can sustain, in MB/s.
fn report(name: &str, ceiling: f64, r: &Run) {
    let s = &r.samples;
    let size = s.last().map(|x| x.committed).unwrap_or(0);
    let one_s = rate_series(s, Duration::from_secs(1));
    let t90 = one_s.iter().find(|(_, v)| *v >= 0.9 * ceiling).map(|(t, _)| *t);
    // Steady state: from reaching 90 % to 90 % of the file (the tail is
    // governed by how much is left, not by the path).
    let tail_at = s.iter().find(|x| x.committed as f64 >= 0.9 * size as f64).map(|x| x.at).unwrap_or(r.elapsed);
    let steady: Vec<f64> = one_s.iter().filter(|(t, _)| t90.is_some_and(|t9| *t >= t9 + Duration::from_secs(1)) && *t <= tail_at).map(|(_, v)| *v).collect();
    let (mean, median, p10, low) = if steady.len() >= 4 {
        (steady.iter().sum::<f64>() / steady.len() as f64, quantile(&steady, 0.5), quantile(&steady, 0.1), quantile(&steady, 0.0))
    } else {
        (0.0, 0.0, 0.0, 0.0)
    };
    let peak = one_s.iter().map(|(_, v)| *v).fold(0.0, f64::max);
    // A dip: an episode of the 1 s rate below 75 % of the steady median.
    let mut dips = 0;
    let mut in_dip = false;
    for v in &steady {
        let below = *v < 0.75 * median;
        if below && !in_dip {
            dips += 1;
        }
        in_dip = below;
    }
    let targets: Vec<(Duration, usize)> = s.iter().map(|x| (x.at, x.target)).collect();
    let (mut ups, mut downs, mut halvings, mut after90) = (0, 0, 0, 0);
    for w in targets.windows(2) {
        let ((_, a), (t, b)) = (w[0], w[1]);
        if a == b || a == 0 || b == 0 {
            continue;
        }
        if b > a {
            ups += 1;
        } else {
            downs += 1;
            if b * 2 <= a {
                halvings += 1;
            }
        }
        if t90.is_some_and(|t9| t >= t9) && t <= tail_at {
            after90 += 1;
        }
    }
    let last = s.last().copied().unwrap_or_default();
    let displayed: Vec<f64> = s.iter().filter(|x| t90.is_some_and(|t9| x.at >= t9) && x.at <= tail_at).map(|x| x.displayed_bps as f64 / MB).collect();
    println!("\n### {name}\n");
    println!("ceiling {ceiling:.2} MB/s; completed {:.1} MB in {:.2} s (average {:.2} MB/s)", size as f64 / MB, r.elapsed.as_secs_f64(), size as f64 / MB / r.elapsed.as_secs_f64());
    println!(
        "time to 90 %: {}; steady 1 s rate mean {mean:.2} / median {median:.2} / p10 {p10:.2} / min {low:.2}; peak {peak:.2}; dips ≥25 %: {dips}",
        t90.map(|t| format!("{:.2} s", t.as_secs_f64())).unwrap_or_else(|| "never".into())
    );
    if displayed.len() >= 4 {
        println!("displayed speed (steady): median {:.2} / p10 {:.2} / min {:.2}", quantile(&displayed, 0.5), quantile(&displayed, 0.1), quantile(&displayed, 0.0));
    }
    println!(
        "level changes: {} ups, {downs} downs ({halvings} halvings); {after90} after reaching 90 %; levels {}..{}",
        ups,
        targets.iter().map(|t| t.1).filter(|n| *n > 0).min().unwrap_or(0),
        targets.iter().map(|t| t.1).max().unwrap_or(0)
    );
    println!(
        "connections opened {} for {} requests (reuse {:.2}); wire/useful {:.4}; origin sent/useful {:.4}",
        last.opened,
        last.requests,
        last.requests as f64 / last.opened.max(1) as f64,
        last.received as f64 / last.committed.max(1) as f64,
        r.served as f64 / last.committed.max(1) as f64
    );
    let w = &r.boost.wire;
    println!(
        "lease splits {}, tail steals {}, abandoned (estimated) {:.2} MB; idle polls {}, permit waits {}; assignment gap mean {} µs, worst {} µs",
        w.lease_splits,
        w.tail_steals,
        w.abandoned_estimate_bytes as f64 / MB,
        r.boost.idle_polls,
        r.boost.permit_waits,
        r.boost.assignment_mean.as_micros(),
        r.boost.assignment_worst.as_micros()
    );
    if !r.boost.decisions.is_empty() {
        let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
        for d in &r.boost.decisions {
            *counts.entry(format!("{:?}", d.why)).or_default() += 1;
        }
        // A cut below the highest proven level with no pressure behind it is
        // an unnecessary backoff. (A level re-measured as better is not.)
        let pressure = |d: &voltget_core::session::DecisionEntry| {
            use voltget_core::scheduler::boost::Why::*;
            matches!(d.why, Throttled | Errors | DiskPressure | LittleRemaining | Budget | Remeasured)
        };
        let unnecessary = r.boost.decisions.iter().filter(|d| d.to < d.from && d.high_water > 0 && d.to < d.high_water && !pressure(d)).count();
        println!("decisions {counts:?}; unnecessary backoffs (below the proven level, no pressure): {unnecessary}");
        println!("decision log:");
        for d in &r.boost.decisions {
            println!(
                "  {:>6.2} s {:<10} {:>2} -> {:>2}  {:<15} mean {:>6} best {:>6} hw {:>2} active {:>2}",
                d.at.as_secs_f64(),
                format!("{:?}", d.state),
                d.from,
                d.to,
                format!("{:?}", d.why),
                d.mean_bps.map(|b| format!("{:.2}", b / MB)).unwrap_or_else(|| "-".into()),
                d.best_bps.map(|b| format!("{:.2}", b / MB)).unwrap_or_else(|| "-".into()),
                d.high_water,
                d.active_connections
            );
        }
    }
    // Timeline, one row per second.
    println!("\n| t s | committed MB/s (1 s) | displayed MB/s | active | target | opened |");
    println!("|---:|---:|---:|---:|---:|---:|");
    let mut next = Duration::from_secs(1);
    for x in s {
        if x.at < next {
            continue;
        }
        next += Duration::from_secs(1);
        let r1 = one_s.iter().find(|(t, _)| *t == x.at).map(|(_, v)| *v).unwrap_or(0.0);
        println!("| {:.0} | {r1:.2} | {:.2} | {} | {} | {} |", x.at.as_secs_f64(), x.displayed_bps as f64 / MB, x.active, x.target, x.opened);
    }
}

/// A home line of `line` bytes/sec reached over the Internet: each connection
/// carries at most `per_conn` (its TCP window over the round trip), rates move
/// by ±25 % every 250 ms, a request costs a 40 ms round trip, a new connection
/// three more (TCP and TLS), and a new or idle connection starts slow.
fn internet(line: u64, per_conn: u64) -> impl FnOnce(&mut Behaviour) {
    move |b| {
        b.origin_capacity_bps = Some(line);
        b.throttle_bps = Some(per_conn);
        b.rate_jitter = Some((0.25, Duration::from_millis(250)));
        b.response_delay = Some(Duration::from_millis(40));
        b.connection_setup = Some(Duration::from_millis(120));
        b.slow_start = Some((96 * 1024, Duration::from_millis(40)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "diagnostic: run with --release -- --ignored --nocapture --test-threads=1"]
async fn hold_benchmark() {
    // The reported case: an 80 Mbps line, where no single connection can
    // fill it — 0.75 MB/s each, so about 14 are needed.
    let r = run("80", 400 * MIB, internet(10_000_000, 750_000)).await;
    report("80 Mbps line (10 MB/s), 0.75 MB/s per connection, ±25 % jitter, 40 ms RTT, 120 ms handshake, slow start", 10.0, &r);

    let r = run("20", 90 * MIB, internet(2_500_000, 300_000)).await;
    report("20 Mbps line (2.5 MB/s), 0.3 MB/s per connection, ±25 % jitter, 40 ms RTT, 120 ms handshake, slow start", 2.5, &r);

    // One connection could fill the line: only the line limits.
    let r = run("cap", 300 * MIB, |b| {
        internet(10_000_000, 1_000_000_000)(b);
        b.throttle_bps = None;
    })
    .await;
    report("80 Mbps line, no per-connection limit, ±25 % jitter, 40 ms RTT, handshake, slow start", 10.0, &r);

    // More connections help up to a knee, then cost: 12 MB/s from 6, less above.
    let r = run("knee", 300 * MIB, |b| {
        internet(12_000_000, 2_000_000)(b);
        b.contention = Some((6, 0.08));
    })
    .await;
    report("knee at 6 connections (2 MB/s each, 12 MB/s total, −8 % per extra connection)", 12.0, &r);

    // The origin refuses more than 8 at once with 429 + Retry-After: 1.
    let r = run("429", 200 * MIB, |b| {
        internet(40_000_000, 1_000_000)(b);
        b.max_concurrent = Some(8);
    })
    .await;
    report("429 above 8 concurrent responses (1 MB/s each)", 8.0, &r);
}
