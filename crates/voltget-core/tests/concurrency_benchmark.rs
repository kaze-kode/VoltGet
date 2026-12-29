// SPDX-License-Identifier: AGPL-3.0-only
//! Several downloads at once (MP3 Phase C): do downloads sharing an origin
//! and a line fill it together, fairly, without fighting over it?
//!
//! A diagnostic, `#[ignore]`d. `n` downloads start together, as the app's
//! queue starts them: one origin, one line, the app's one set of connection
//! permits (`SessionConfig::permits`) and, when the scenario says so, the
//! app's origin coordination (`SessionConfig::coordinator`). Measured against
//! the line's known capacity, in useful committed bytes:
//!
//! * fill: the batch's useful rate over capacity, from the first byte until
//!   the first download finishes (all running) and until the last one does;
//! * fairness: Jain's index of the downloads' rates while all are running;
//! * finish spread: last finish − first finish, for equal files;
//! * cost: refusals (429/503) the origin sent, peak connections at once,
//!   requests, redundant wire bytes.
//!
//! ```text
//! cargo test --release -p voltget-core --test concurrency_benchmark -- --ignored --nocapture --test-threads=1
//! CB2_SCEN=line-4,origin-cap-4 CB2_TRIALS=3 (same command)
//! CB2_ROUNDS=2: each trial's batch again once the last finished, same origin
//! ```

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::{BoostMode, ConnectionLimits};
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MB: f64 = 1_000_000.0;
const MIB: u64 = 1024 * 1024;
const M: u64 = 1_000_000;
const LOCAL: &str = "127.0.0.1";

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(961),
        ipv6_if_index: 961,
        name: "LinkA".into(),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec![LOCAL.parse().unwrap()],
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

struct Scenario {
    name: &'static str,
    /// File sizes, one per download (one origin serves one file: all equal).
    sizes: Vec<u64>,
    shape: fn(&mut Behaviour),
    /// The line's capacity, MB/s.
    capacity: f64,
    /// Download 0 asks for its start first (Preview-first), this many bytes.
    preview: Option<u64>,
}

fn line(b: &mut Behaviour) {
    b.throttle_bps = Some(3 * M);
    b.response_delay = Some(Duration::from_millis(30));
    b.connection_setup = Some(Duration::from_millis(60));
    b.link_capacity_by_source = vec![(LOCAL.parse().unwrap(), 30 * M)];
    b.live_link_capacity = true;
}

fn scenarios() -> Vec<Scenario> {
    let eq = |n: usize, mib: u64| vec![mib * MIB; n];
    vec![
        Scenario { name: "line-2", sizes: eq(2, 128), shape: line, capacity: 30.0, preview: None },
        Scenario { name: "line-4", sizes: eq(4, 96), shape: line, capacity: 30.0, preview: None },
        Scenario { name: "line-8", sizes: eq(8, 64), shape: line, capacity: 30.0, preview: None },
        Scenario { name: "line-16", sizes: eq(16, 32), shape: line, capacity: 30.0, preview: None },
        // An origin that takes four connections in all, refusing the fifth.
        Scenario {
            name: "origin-cap-4",
            sizes: eq(4, 48),
            shape: |b| {
                line(b);
                b.max_concurrent = Some(4);
                b.retry_after_secs = Some(1);
            },
            capacity: 12.0,
            preview: None,
        },
        Scenario {
            name: "origin-cap-8",
            sizes: eq(8, 32),
            shape: |b| {
                line(b);
                b.max_concurrent = Some(8);
                b.retry_after_secs = Some(1);
            },
            capacity: 24.0,
            preview: None,
        },
        // A preview wanted while three others run.
        Scenario { name: "preview-vs-3", sizes: eq(4, 96), shape: line, capacity: 30.0, preview: Some(8 * MIB) },
    ]
}

/// Per download: (seconds from the start, committed bytes) at each report.
type Trace = Vec<(f64, u64)>;

fn at(trace: &Trace, t: f64) -> u64 {
    trace.iter().rev().find(|(u, _)| *u <= t).map(|(_, c)| *c).unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run explicitly with --release -- --ignored --nocapture --test-threads=1"]
async fn concurrency_benchmark() {
    let only: Vec<String> = std::env::var("CB2_SCEN").map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
    let trials: usize = std::env::var("CB2_TRIALS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    let rounds: usize = std::env::var("CB2_ROUNDS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    for sc in scenarios() {
        if !only.is_empty() && !only.iter().any(|o| o == sc.name) {
            continue;
        }
        for trial in 1..=trials {
            let largest = *sc.sizes.iter().max().unwrap();
            let mut b = Behaviour::serving(Behaviour::pseudo_random(largest as usize));
            (sc.shape)(&mut b);
            let origin = TestOrigin::start(b).await.unwrap();
            let st = origin.shared_stats();
            let permits = ConnectionPermits::new(ConnectionLimits::default());
            // The app's origin coordination, shared like the permits (arm: CB2_COORD=0 runs without it).
            let coordinator = (std::env::var("CB2_COORD").as_deref() != Ok("0"))
                .then(|| voltget_core::scheduler::coordinator::OriginCoordinator::new(Default::default()));
            // A busy answer (429/503 to a concurrency limit) counts as throttled at the origin.
            let refusals_now = || st.refused_responses.load(Ordering::Relaxed) + st.throttled_responses.load(Ordering::Relaxed);
            // Rounds one after another on the same origin, permits and coordination
            // (CB2_ROUNDS): a queue working through a list of one site's files (ENG-013).
            for round in 1..=rounds {
                let (req0, refused0, served0) = (st.total_requests.load(Ordering::Relaxed), refusals_now(), st.body_bytes_sent.load(Ordering::Relaxed));
                let n = sc.sizes.len();
                let traces: Arc<Vec<Mutex<Trace>>> = Arc::new((0..n).map(|_| Mutex::new(Vec::new())).collect());
                let active: Arc<Vec<AtomicUsize>> = Arc::new((0..n).map(|_| AtomicUsize::new(0)).collect());
                let peak = Arc::new(AtomicUsize::new(0));
                let mut outs = Vec::new();
                let mut jobs = Vec::new();
                let start = Instant::now();
                for i in 0..sc.sizes.len() {
                    let out = TempFile(std::env::temp_dir().join(format!("voltget-cb2-{}-{trial}-{round}-{i}-{}.bin", sc.name, std::process::id())));
                    // Each download asks for its own length of the origin's file.
                    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
                    let cfg = SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(250), permits: permits.clone(), coordinator: coordinator.clone(), ..SessionConfig::default() };
                    let (traces, active, peak) = (traces.clone(), active.clone(), peak.clone());
                    let preview = if i == 0 { sc.preview } else { None };
                    outs.push(out);
                    jobs.push(tokio::spawn(async move {
                        let session = DownloadSession::prepare(req, cfg, link()).await.unwrap();
                        if let Some(p) = preview {
                            session.handle().want_prefix(p);
                        }
                        let summary = session
                            .run(move |s| {
                                traces[i].lock().unwrap().push((start.elapsed().as_secs_f64(), s.committed_bytes));
                                active[i].store(s.boost.active_connections, Ordering::Relaxed);
                                let total: usize = active.iter().map(|a| a.load(Ordering::Relaxed)).sum();
                                peak.fetch_max(total, Ordering::Relaxed);
                            })
                            .await
                            .expect("download completes");
                        (start.elapsed().as_secs_f64(), summary)
                    }));
                }
                let mut finish = Vec::new();
                let mut summaries = Vec::new();
                for j in jobs {
                    let (t, s) = j.await.unwrap();
                    finish.push(t);
                    summaries.push(s);
                }
                for out in &outs {
                    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "exact file");
                }
                let traces: Vec<Trace> = traces.iter().map(|t| t.lock().unwrap().clone()).collect();
                let first_done = finish.iter().cloned().fold(f64::INFINITY, f64::min);
                let last_done = finish.iter().cloned().fold(0.0, f64::max);
                let first_byte = traces.iter().filter_map(|t| t.iter().find(|(_, c)| *c > 0).map(|(u, _)| *u)).fold(f64::INFINITY, f64::min);
                let total = |t: f64| traces.iter().map(|tr| at(tr, t)).sum::<u64>() as f64;
                let fill_all = (total(first_done) - total(first_byte)) / (first_done - first_byte) / MB / sc.capacity;
                let all_bytes: u64 = sc.sizes.iter().map(|_| largest).sum();
                let fill_batch = all_bytes as f64 / MB / (last_done - first_byte) / sc.capacity;
                // Rates while every download runs.
                let rates: Vec<f64> = traces.iter().map(|tr| (at(tr, first_done) - at(tr, first_byte)) as f64 / (first_done - first_byte)).collect();
                let jain = rates.iter().sum::<f64>().powi(2) / (n as f64 * rates.iter().map(|r| r * r).sum::<f64>());
                let preview_at = sc.preview.and_then(|p| traces[0].iter().find(|(_, c)| *c >= p).map(|(u, _)| *u));
                let row = serde_json::json!({
                    "scenario": sc.name, "n": n, "trial": trial, "round": round, "coord": coordinator.is_some(),
                    "fill_all_running": format!("{fill_all:.3}"),
                    "fill_batch": format!("{fill_batch:.3}"),
                    "jain": format!("{jain:.3}"),
                    "first_done_s": format!("{first_done:.2}"), "last_done_s": format!("{last_done:.2}"),
                    "finish_spread_s": format!("{:.2}", last_done - first_done),
                    "refusals": refusals_now() - refused0,
                    "peak_connections": peak.load(Ordering::Relaxed),
                    "requests": st.total_requests.load(Ordering::Relaxed) - req0,
                    "redundant_mib": format!("{:.2}", (st.body_bytes_sent.load(Ordering::Relaxed) - served0).saturating_sub(all_bytes) as f64 / MIB as f64),
                    "preview_ready_s": preview_at.map(|t| format!("{t:.2}")),
                });
                println!("RUN {row}");
                if std::env::var_os("CB2_TRACE").is_some() {
                    // Per second: each download's committed rate (MB/s); then each one's decisions.
                    let end = last_done.ceil() as usize;
                    for sec in 0..end {
                        let (a, b) = (sec as f64, sec as f64 + 1.0);
                        let cols: Vec<String> = traces.iter().map(|t| format!("{:5.2}", (at(t, b) - at(t, a)) as f64 / MB)).collect();
                        println!("  t {sec:3}  {}", cols.join(" "));
                    }
                    for (i, s) in summaries.iter().enumerate() {
                        for d in &s.boost.decisions {
                            println!(
                                "  #{i} D {:>6.2} s {:<10} {:>2} -> {:>2}  {:<15} active {:>2}",
                                d.at.as_secs_f64(),
                                format!("{:?}", d.state),
                                d.from,
                                d.to,
                                format!("{:?}", d.why),
                                d.active_connections
                            );
                        }
                    }
                }
            }
        }
    }
}
