// SPDX-License-Identifier: AGPL-3.0-only
//! Sustained saturation and stability benchmark (MP3 Phase B): does the
//! engine ramp fast, fill the pipe, hold it, adapt to a real change without
//! oscillating, and recover quickly?
//!
//! A diagnostic, `#[ignore]`d. Each scenario runs the production engine (only
//! the progress cadence is the Core's 250 ms) against the test origin shaped
//! like a path, with the path's *available capacity known at every instant*
//! (a schedule), so every figure is measured against what was possible:
//!
//! * ramp: time to 50 %, 90 % and 95 % of capacity, and to *stable*
//!   saturation (≥ 90 % for 3 s running);
//! * hold, from stable saturation to the tail: p5 / p50 / p95 of the 1 s
//!   useful rate over capacity, its coefficient of variation, the share of
//!   time below 90 %, the longest stretch below 90 % (the "unnecessary dip"),
//!   and dips below 50 %;
//! * change: for each capacity change, the time to 90 % of the new capacity;
//! * cost: requests, useful bytes per request, connections opened, peak
//!   active, redundant wire bytes (served − file), CPU seconds, peak private
//!   memory of the process, level changes after stable saturation.
//!
//! Everything is useful committed bytes: the file's ledger, never the wire.
//!
//! ```text
//! cargo test --release -p voltget-core --test saturation_benchmark -- --ignored --nocapture --test-threads=1
//! SB_SCEN=step-up,jitter SB_TRIALS=3 (same command)
//! ```
//!
//! Loss is not real packet loss (the loopback has none, and shaping it needs
//! a kernel driver): a lossy path is modelled by what loss does to TCP — a
//! lower, jumpier per-connection rate. Physical-path results are separate.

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
const LOCAL: &str = "127.0.0.1";

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(951),
        ipv6_if_index: 951,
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

#[cfg(windows)]
fn cpu_seconds() -> f64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (z, z, z, z);
    // SAFETY: valid pseudo-handle and out-pointers, as GetProcessTimes requires.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    if ok == 0 {
        return 0.0;
    }
    let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
    t(k) + t(u)
}
#[cfg(not(windows))]
fn cpu_seconds() -> f64 {
    0.0
}

#[cfg(windows)]
fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a zeroed struct of the documented size and the current process.
    unsafe {
        let mut m: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        m.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut m as *mut _ as *mut _, m.cb) == 0 {
            return 0;
        }
        m.PrivateUsage as u64
    }
}
#[cfg(not(windows))]
fn private_bytes() -> u64 {
    0
}

/// A change to the path at a moment (seconds from the start).
type Change = (f64, fn(&mut Behaviour));

/// A path: how the origin behaves from the start, the capacity available
/// (MB/s) at each instant, and changes made at given moments.
struct Scenario {
    name: &'static str,
    size: u64,
    shape: fn(&mut Behaviour),
    /// Capacity in MB/s at `t` seconds from the start of the transfer.
    capacity: fn(f64) -> f64,
    /// `(at seconds, change)`: applied to the origin while it serves.
    changes: Vec<Change>,
}

fn link_cap(b: &mut Behaviour, bps: u64) {
    b.link_capacity_by_source = vec![(LOCAL.parse().unwrap(), bps)];
    b.live_link_capacity = true;
}

const M: u64 = 1_000_000;

fn scenarios() -> Vec<Scenario> {
    vec![
        // Low latency, high bandwidth: a LAN or a nearby CDN edge.
        Scenario {
            name: "lan-fast",
            size: 512 * MIB,
            shape: |b| {
                b.throttle_bps = Some(25 * M);
                b.response_delay = Some(Duration::from_millis(2));
                link_cap(b, 100 * M);
            },
            capacity: |_| 100.0,
            changes: vec![],
        },
        // High RTT, high bandwidth: each connection limited by its window over
        // a long round trip, handshakes and slow start that cost.
        Scenario {
            name: "high-rtt",
            size: 256 * MIB,
            shape: |b| {
                b.throttle_bps = Some(3 * M);
                b.response_delay = Some(Duration::from_millis(150));
                b.connection_setup = Some(Duration::from_millis(300));
                b.slow_start = Some((256_000, Duration::from_millis(150)));
                link_cap(b, 24 * M);
            },
            capacity: |_| 24.0,
            changes: vec![],
        },
        // A constrained line: a few connections fill it.
        Scenario {
            name: "constrained",
            size: 48 * MIB,
            shape: |b| {
                b.throttle_bps = Some(M);
                b.response_delay = Some(Duration::from_millis(40));
                link_cap(b, 4 * M);
            },
            capacity: |_| 4.0,
            changes: vec![],
        },
        // Jitter: every rate wanders ±35 % four times a second.
        Scenario {
            name: "jitter",
            size: 256 * MIB,
            shape: |b| {
                b.throttle_bps = Some(4 * M);
                b.response_delay = Some(Duration::from_millis(30));
                b.rate_jitter = Some((0.35, Duration::from_millis(250)));
                link_cap(b, 30 * M);
            },
            capacity: |_| 30.0,
            changes: vec![],
        },
        // Moderate loss, as TCP feels it: a low, very uneven per-connection
        // rate on a long path (simulated; see the module doc).
        Scenario {
            name: "loss-sim",
            size: 192 * MIB,
            shape: |b| {
                b.throttle_bps = Some(1_200_000);
                b.response_delay = Some(Duration::from_millis(60));
                b.rate_jitter = Some((0.6, Duration::from_millis(500)));
                link_cap(b, 20 * M);
            },
            capacity: |_| 20.0,
            changes: vec![],
        },
        // Capacity steps up mid-transfer (other traffic stops).
        Scenario {
            name: "step-up",
            size: 384 * MIB,
            shape: |b| {
                b.throttle_bps = Some(3 * M);
                b.response_delay = Some(Duration::from_millis(20));
                link_cap(b, 10 * M);
            },
            capacity: |t| if t < 8.0 { 10.0 } else { 36.0 },
            changes: vec![(8.0, |b| link_cap(b, 36 * M))],
        },
        // Capacity steps down mid-transfer (other traffic starts).
        Scenario {
            name: "step-down",
            size: 256 * MIB,
            shape: |b| {
                b.throttle_bps = Some(3 * M);
                b.response_delay = Some(Duration::from_millis(20));
                link_cap(b, 36 * M);
            },
            capacity: |t| if t < 6.0 { 36.0 } else { 10.0 },
            changes: vec![(6.0, |b| link_cap(b, 10 * M))],
        },
        // A server that degrades, then recovers.
        Scenario {
            name: "degrade-recover",
            size: 384 * MIB,
            shape: |b| {
                b.throttle_bps = Some(3 * M);
                b.response_delay = Some(Duration::from_millis(20));
                link_cap(b, 30 * M);
            },
            capacity: |t| if (6.0..14.0).contains(&t) { 8.0 } else { 30.0 },
            changes: vec![(6.0, |b| link_cap(b, 8 * M)), (14.0, |b| link_cap(b, 30 * M))],
        },
        // A temporary concurrency limit answered with 429, lifted at 8 s.
        Scenario {
            name: "temp-429",
            size: 256 * MIB,
            shape: |b| {
                b.throttle_bps = Some(3 * M);
                b.response_delay = Some(Duration::from_millis(20));
                b.max_concurrent = Some(4);
                b.retry_after_secs = Some(1);
                link_cap(b, 30 * M);
            },
            capacity: |t| if t < 8.0 { 12.0 } else { 30.0 },
            changes: vec![(8.0, |b| b.max_concurrent = None)],
        },
        // The same with 503.
        Scenario {
            name: "temp-503",
            size: 256 * MIB,
            shape: |b| {
                b.throttle_bps = Some(3 * M);
                b.response_delay = Some(Duration::from_millis(20));
                b.max_concurrent = Some(4);
                b.busy_status = 503;
                b.retry_after_secs = Some(1);
                link_cap(b, 30 * M);
            },
            capacity: |t| if t < 8.0 { 12.0 } else { 30.0 },
            changes: vec![(8.0, |b| b.max_concurrent = None)],
        },
        // A permanent refusal ceiling: six at most, ever.
        Scenario {
            name: "refusal-ceiling",
            size: 192 * MIB,
            shape: |b| {
                b.throttle_bps = Some(3 * M);
                b.response_delay = Some(Duration::from_millis(20));
                b.max_concurrent = Some(6);
                b.retry_after_secs = Some(1);
            },
            capacity: |_| 18.0,
            changes: vec![],
        },
        // The same lasting limit on a download long enough to ask it again
        // several times: what asking costs over a long transfer.
        Scenario {
            name: "refusal-ceiling-long",
            size: 1024 * MIB,
            shape: |b| {
                b.throttle_bps = Some(3 * M);
                b.response_delay = Some(Duration::from_millis(20));
                b.max_concurrent = Some(6);
                b.retry_after_secs = Some(1);
            },
            capacity: |_| 18.0,
            changes: vec![],
        },
        // Ranges capped at 1 MiB per response (a "broken" range server): many
        // short requests instead of long streams.
        Scenario {
            name: "short-ranges",
            size: 192 * MIB,
            shape: |b| {
                b.throttle_bps = Some(4 * M);
                b.response_delay = Some(Duration::from_millis(30));
                b.max_range_len = Some(MIB);
                link_cap(b, 30 * M);
            },
            capacity: |_| 30.0,
            changes: vec![],
        },
        // A slow-start server: costly handshakes, slow start per connection.
        Scenario {
            name: "slow-start",
            size: 192 * MIB,
            shape: |b| {
                b.throttle_bps = Some(4 * M);
                b.response_delay = Some(Duration::from_millis(80));
                b.connection_setup = Some(Duration::from_millis(400));
                b.slow_start = Some((128_000, Duration::from_millis(80)));
                link_cap(b, 30 * M);
            },
            capacity: |_| 30.0,
            changes: vec![],
        },
        // Very uneven connections: each response's rate wanders ±80 % every 2 s.
        Scenario {
            name: "uneven-conns",
            size: 256 * MIB,
            shape: |b| {
                b.throttle_bps = Some(4 * M);
                b.response_delay = Some(Duration::from_millis(25));
                b.rate_jitter = Some((0.8, Duration::from_secs(2)));
                link_cap(b, 30 * M);
            },
            capacity: |_| 30.0,
            changes: vec![],
        },
        // Sizes on one ordinary path (60 ms, 4 MB/s per connection, 40 MB/s).
        Scenario { name: "size-4m", size: 4 * MIB, shape: ordinary, capacity: |_| 40.0, changes: vec![] },
        Scenario { name: "size-64m", size: 64 * MIB, shape: ordinary, capacity: |_| 40.0, changes: vec![] },
        Scenario { name: "size-512m", size: 512 * MIB, shape: ordinary, capacity: |_| 40.0, changes: vec![] },
        Scenario {
            name: "size-2g",
            size: 2048 * MIB,
            shape: |b| {
                ordinary(b);
                b.virtual_len = Some(2048 * MIB);
            },
            capacity: |_| 40.0,
            changes: vec![],
        },
    ]
}

fn ordinary(b: &mut Behaviour) {
    b.throttle_bps = Some(4 * M);
    b.response_delay = Some(Duration::from_millis(60));
    b.connection_setup = Some(Duration::from_millis(120));
    link_cap(b, 40 * M);
}

#[derive(Clone, Copy)]
struct Sample {
    at: f64,
    committed: u64,
    active: usize,
    target: usize,
    requests: u64,
    opened: u64,
}

struct Run {
    samples: Vec<Sample>,
    elapsed: f64,
    served: u64,
    cpu: f64,
    peak_private: u64,
    size: u64,
    boost: voltget_core::session::BoostReport,
}

async fn run(sc: &Scenario) -> Run {
    let mut b = if sc.size > 1024 * MIB { Behaviour::serving(bytes::Bytes::new()) } else { Behaviour::serving(Behaviour::pseudo_random(sc.size as usize)) };
    (sc.shape)(&mut b);
    let origin = Arc::new(TestOrigin::start(b).await.unwrap());
    let out = TempFile(std::env::temp_dir().join(format!("voltget-sat-{}-{}.bin", sc.name, std::process::id())));
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let cfg = SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(250), ..SessionConfig::default() };
    let session = DownloadSession::prepare(req, cfg, link()).await.unwrap();
    let st = origin.shared_stats();
    let (opened0, requests0, served0) = (st.connections_total(), st.total_requests.load(Ordering::Relaxed), st.body_bytes_sent.load(Ordering::Relaxed));
    let snaps: Arc<Mutex<Vec<Sample>>> = Arc::default();
    let peak = Arc::new(std::sync::atomic::AtomicU64::new(private_bytes()));
    let start = Instant::now();
    // The path's changes, on their schedule.
    let changer = {
        let origin = origin.clone();
        let changes: Vec<Change> = sc.changes.clone();
        tokio::spawn(async move {
            for (at, f) in changes {
                let wait = Duration::from_secs_f64(at).saturating_sub(start.elapsed());
                tokio::time::sleep(wait).await;
                origin.set(f);
            }
        })
    };
    let cpu0 = cpu_seconds();
    let sink = snaps.clone();
    let st2 = st.clone();
    let peak2 = peak.clone();
    let result = session
        .run(move |s: ProgressSnapshot| {
            peak2.fetch_max(private_bytes(), Ordering::Relaxed);
            sink.lock().unwrap().push(Sample {
                at: start.elapsed().as_secs_f64(),
                committed: s.committed_bytes,
                active: s.boost.active_connections,
                target: s.boost.target_connections,
                requests: st2.total_requests.load(Ordering::Relaxed) - requests0,
                opened: st2.connections_total() - opened0,
            });
        })
        .await;
    let elapsed = start.elapsed().as_secs_f64();
    let cpu = cpu_seconds() - cpu0;
    changer.abort();
    let summary = result.expect("download completes");
    // The exact file, every byte.
    assert_eq!(std::fs::metadata(&out.0).unwrap().len(), sc.size);
    if sc.size > 1024 * MIB {
        use std::io::Read;
        let mut f = std::io::BufReader::with_capacity(4 * MIB as usize, std::fs::File::open(&out.0).unwrap());
        let mut buf = vec![0u8; 4 * MIB as usize];
        let mut at = 0u64;
        loop {
            let n = f.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            assert!(buf[..n].iter().enumerate().all(|(i, &v)| v == voltget_testserver::virtual_byte(at + i as u64)), "exact virtual file at {at}");
            at += n as u64;
        }
    } else {
        assert!(std::fs::read(&out.0).unwrap() == origin.body().as_ref(), "exact file");
    }
    let samples = snaps.lock().unwrap().clone();
    Run { samples, elapsed, served: st.body_bytes_sent.load(Ordering::Relaxed) - served0, cpu, peak_private: peak.load(Ordering::Relaxed), size: sc.size, boost: summary.boost }
}

fn quantile(v: &[f64], q: f64) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    let mut v = v.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f64 * q).round() as usize]
}

/// The useful rate over the trailing second at each sample, MB/s.
fn one_second(samples: &[Sample]) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for (i, s) in samples.iter().enumerate() {
        let Some(j) = samples[..i].iter().rposition(|p| s.at - p.at >= 1.0) else { continue };
        let p = &samples[j];
        out.push((s.at, (s.committed - p.committed) as f64 / (s.at - p.at) / MB));
    }
    out
}

fn report(sc: &Scenario, r: &Run) -> serde_json::Value {
    let rates = one_second(&r.samples);
    let cap = |t: f64| (sc.capacity)(t);
    // The tail: the last 5 % of the file, where fewer connections are right.
    let tail_at = r.samples.iter().find(|s| s.committed as f64 >= 0.95 * r.size as f64).map(|s| s.at).unwrap_or(r.elapsed);
    let first = |q: f64| rates.iter().find(|(t, v)| *v >= q * cap(*t)).map(|(t, _)| *t);
    let (t50, t90, t95) = (first(0.5), first(0.9), first(0.95));
    // Stable saturation: ≥ 90 % for 3 s running.
    let mut stable = None;
    for (i, (t, _)) in rates.iter().enumerate() {
        let run: Vec<_> = rates[i..].iter().take_while(|(u, _)| *u - *t <= 3.0).collect();
        if run.last().is_some_and(|(u, _)| *u - *t >= 2.75) && run.iter().all(|(u, v)| *v >= 0.9 * cap(*u)) {
            stable = Some(*t);
            break;
        }
    }
    let held: Vec<(f64, f64)> = rates.iter().filter(|(t, _)| stable.is_some_and(|s| *t >= s) && *t <= tail_at).map(|(t, v)| (*t, *v / cap(*t))).collect();
    let ratios: Vec<f64> = held.iter().map(|(_, x)| *x).collect();
    let mean = ratios.iter().sum::<f64>() / ratios.len().max(1) as f64;
    let sd = (ratios.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / ratios.len().max(1) as f64).sqrt();
    let dt = 0.25;
    let below90 = ratios.iter().filter(|x| **x < 0.9).count() as f64 * dt;
    let mut longest = 0.0f64;
    let mut cur = 0.0;
    for x in &ratios {
        if *x < 0.9 {
            cur += dt;
            longest = longest.max(cur);
        } else {
            cur = 0.0;
        }
    }
    let dips50 = ratios.windows(2).filter(|w| w[0] >= 0.5 && w[1] < 0.5).count();
    // Each capacity change: time to 90 % of the new capacity.
    let recover: Vec<String> = sc
        .changes
        .iter()
        .map(|(at, _)| {
            let new = cap(*at + 0.01);
            rates.iter().find(|(t, v)| *t >= *at && *v >= 0.9 * new).map(|(t, _)| format!("{:.2}", t - at)).unwrap_or_else(|| "never".into())
        })
        .collect();
    let last = r.samples.last().copied().unwrap_or(Sample { at: 0.0, committed: 0, active: 0, target: 0, requests: 0, opened: 0 });
    let peak_active = r.samples.iter().map(|s| s.active).max().unwrap_or(0);
    let changes_after = stable.map(|st| r.samples.windows(2).filter(|w| w[0].at >= st && w[1].at <= tail_at && w[0].target != w[1].target).count()).unwrap_or(0);
    let mean_cap = {
        let n = 200;
        (0..n).map(|i| cap(r.elapsed * i as f64 / n as f64)).sum::<f64>() / n as f64
    };
    let f = |x: Option<f64>| x.map(|v| format!("{v:.2}")).unwrap_or_else(|| "never".into());
    serde_json::json!({
        "scenario": sc.name,
        "size_mib": sc.size / MIB,
        "elapsed_s": format!("{:.2}", r.elapsed),
        "avg_mbps": format!("{:.2}", r.size as f64 / MB / r.elapsed),
        "util_overall": format!("{:.3}", r.size as f64 / MB / r.elapsed / mean_cap),
        "t50_s": f(t50), "t90_s": f(t90), "t95_s": f(t95), "stable_s": f(stable),
        "p5": format!("{:.3}", quantile(&ratios, 0.05)), "p50": format!("{:.3}", quantile(&ratios, 0.5)), "p95": format!("{:.3}", quantile(&ratios, 0.95)),
        "cv": format!("{:.3}", if mean > 0.0 { sd / mean } else { f64::NAN }),
        "below90_s": format!("{below90:.2}"), "longest_dip_s": format!("{longest:.2}"), "dips50": dips50,
        "recover_s": recover,
        "requests": last.requests, "mib_per_request": format!("{:.2}", r.size as f64 / MIB as f64 / last.requests.max(1) as f64),
        "opened": last.opened, "peak_active": peak_active, "level_changes_after_stable": changes_after,
        "redundant_mib": format!("{:.2}", r.served.saturating_sub(r.size) as f64 / MIB as f64),
        "cpu_s": format!("{:.2}", r.cpu), "cpu_s_per_gib": format!("{:.2}", r.cpu / (r.size as f64 / (1024.0 * MIB as f64))),
        "peak_private_mib": r.peak_private / MIB,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark: run explicitly with --ignored --nocapture"]
async fn saturation_benchmark() {
    let only: Vec<String> = std::env::var("SB_SCEN").map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
    let trials: usize = std::env::var("SB_TRIALS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    for sc in scenarios() {
        if !only.is_empty() && !only.iter().any(|o| o == sc.name) {
            continue;
        }
        for trial in 1..=trials {
            let r = run(&sc).await;
            let mut row = report(&sc, &r);
            row["trial"] = trial.into();
            println!("RUN {row}");
            if std::env::var_os("SB_TRACE").is_some() {
                for (t, v) in one_second(&r.samples).iter().step_by(4) {
                    let s = r.samples.iter().find(|s| s.at >= *t).unwrap();
                    println!("  t {t:6.2}  {v:7.2} MB/s  cap {:6.2}  active {:2}  target {:2}", (sc.capacity)(*t), s.active, s.target);
                }
                for d in &r.boost.decisions {
                    println!(
                        "  D {:>6.2} s {:<10} {:>2} -> {:>2}  {:<15} mean {:>6} best {:>6} hw {:>2} active {:>2}",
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
        }
    }
}
