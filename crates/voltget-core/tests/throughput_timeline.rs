// SPDX-License-Identifier: AGPL-3.0-only
//! Throughput timeline: what the network carried, what reached the file, and
//! what the engine reported as the download's speed, sample by sample.
//!
//! A diagnostic, `#[ignore]`d: it prints aligned timelines and the spread of
//! each rate for several origin shapes, with the engine at its production
//! settings (only the progress cadence is the Core's 250 ms). It answers
//! whether a jumpy speed comes from the wire, from when bytes are committed,
//! or from how the speed is estimated.
//!
//! ```text
//! cargo test --release -p voltget-core --test throughput_timeline -- --ignored --nocapture --test-threads=1
//! ```

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::telemetry::ProgressSnapshot;
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(931),
        ipv6_if_index: 931,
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

/// One sample: when, and the counters at that moment.
#[derive(Clone, Copy)]
pub struct Sample {
    pub at: Duration,
    pub served: u64,
    pub received: u64,
    pub committed: u64,
    pub displayed_bps: u64,
    pub connections: usize,
    pub target: usize,
    pub sync_micros: u64,
    pub worst_write_micros: u64,
}

pub async fn run(tag: &str, size: u64, shape: impl FnOnce(&mut Behaviour), cfg: SessionConfig) -> Vec<Sample> {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    shape(&mut b);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile(std::env::temp_dir().join(format!("voltget-tl-{tag}-{}.bin", std::process::id())));
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, link()).await.unwrap();
    let snaps: Arc<Mutex<Vec<(Duration, ProgressSnapshot)>>> = Arc::default();
    let sink = snaps.clone();
    let start = Instant::now();
    // The origin's own count of bytes sent, sampled beside the snapshots.
    let served: Arc<Mutex<Vec<(Duration, u64)>>> = Arc::default();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sampling = async {
        while !done.load(Ordering::Relaxed) {
            served.lock().unwrap().push((start.elapsed(), origin.stats().body_bytes_sent.load(Ordering::Relaxed)));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let download = async {
        let r = session.run(move |s| sink.lock().unwrap().push((start.elapsed(), s))).await;
        done.store(true, Ordering::Relaxed);
        r
    };
    let (result, ()) = tokio::join!(download, sampling);
    result.expect("download completes");
    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "exact file");
    let served = served.lock().unwrap().clone();
    let served_at = |t: Duration| served.iter().rfind(|(e, _)| *e <= t).map(|(_, b)| *b).unwrap_or(0);
    let snaps = snaps.lock().unwrap().clone();
    snaps
        .into_iter()
        .map(|(at, s)| Sample {
            at,
            served: served_at(at),
            received: s.links.iter().map(|l| l.bytes_received).sum(),
            committed: s.committed_bytes,
            displayed_bps: s.aggregate_bps,
            connections: s.boost.active_connections,
            target: s.boost.target_connections,
            sync_micros: s.boost.disk.sync_micros,
            worst_write_micros: s.boost.disk.worst_write_micros,
        })
        .collect()
}

/// Rates over a trailing window, one per sample once the window is full.
pub fn rates(samples: &[Sample], window: Duration, pick: impl Fn(&Sample) -> u64) -> Vec<f64> {
    let mut out = Vec::new();
    for (i, s) in samples.iter().enumerate() {
        let Some(j) = samples[..i].iter().rposition(|p| s.at.saturating_sub(p.at) >= window) else { continue };
        let p = &samples[j];
        let dt = (s.at - p.at).as_secs_f64();
        out.push(pick(s).saturating_sub(pick(p)) as f64 / dt / MIB as f64);
    }
    out
}

pub struct Spread {
    pub mean: f64,
    pub cv: f64,
    pub p10: f64,
    pub p90: f64,
    pub min: f64,
    pub max: f64,
}

pub fn spread(v: &[f64]) -> Spread {
    // The ramp and the tail are not steady state: the middle 80 % of samples.
    let trim = v.len() / 10;
    let mut v: Vec<f64> = v[trim..v.len() - trim].to_vec();
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    let var = v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / v.len() as f64;
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    Spread { mean, cv: var.sqrt() / mean, p10: q(0.1), p90: q(0.9), min: v[0], max: v[v.len() - 1] }
}

fn report(name: &str, samples: &[Sample]) {
    println!("\n### {name}\n");
    println!("| Series | Mean MiB/s | CV | p10 | p90 | min | max |");
    println!("|---|---:|---:|---:|---:|---:|---:|");
    let tick = Duration::from_millis(240);
    let rows: [(&str, Vec<f64>); 7] = [
        ("origin sent, 250 ms", rates(samples, tick, |s| s.served)),
        ("wire received, 250 ms", rates(samples, tick, |s| s.received)),
        ("committed, 250 ms", rates(samples, tick, |s| s.committed)),
        ("displayed (aggregate_bps)", samples.iter().skip(1).map(|s| s.displayed_bps as f64 / MIB as f64).collect()),
        ("committed, 1 s", rates(samples, Duration::from_secs(1), |s| s.committed)),
        ("committed, 3 s", rates(samples, Duration::from_secs(3), |s| s.committed)),
        ("committed, 5 s", rates(samples, Duration::from_secs(5), |s| s.committed)),
    ];
    for (label, v) in rows {
        if v.len() < 10 {
            continue;
        }
        let s = spread(&v);
        println!("| {label} | {:.2} | {:.3} | {:.2} | {:.2} | {:.2} | {:.2} |", s.mean, s.cv, s.p10, s.p90, s.min, s.max);
    }
    let conns: Vec<usize> = samples.iter().map(|s| s.connections).collect();
    let changes = conns.windows(2).filter(|w| w[0] != w[1]).count();
    let (lo, hi) = (conns.iter().min().unwrap(), conns.iter().max().unwrap());
    let targets: Vec<usize> = samples.iter().map(|s| s.target).collect();
    let target_changes = targets.windows(2).filter(|w| w[0] != w[1]).count();
    let last = samples.last().unwrap();
    println!(
        "\nconnections {lo}..{hi}, {changes} changes over {} samples; target changes {target_changes}; wire/useful {:.4}",
        samples.len(),
        last.received as f64 / last.committed.max(1) as f64
    );
    let worst = samples.iter().map(|s| s.worst_write_micros).max().unwrap_or(0);
    println!("disk: {} ms in syncs over the run; worst single write {} ms", last.sync_micros / 1000, worst / 1000);
    println!(
        "\n| t (s) | origin MiB/s | wire MiB/s | committed MiB/s | displayed MiB/s | conns | target | sync ms | worst write ms |"
    );
    println!("|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for w in samples.windows(2).step_by(2).take(90) {
        let (p, s) = (w[0], w[1]);
        let dt = (s.at - p.at).as_secs_f64();
        let r = |a: u64, b: u64| b.saturating_sub(a) as f64 / dt / MIB as f64;
        println!(
            "| {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {} | {} | {} | {} |",
            s.at.as_secs_f64(),
            r(p.served, s.served),
            r(p.received, s.received),
            r(p.committed, s.committed),
            s.displayed_bps as f64 / MIB as f64,
            s.connections,
            s.target,
            (s.sync_micros - p.sync_micros) / 1000,
            p.worst_write_micros.max(s.worst_write_micros) / 1000
        );
    }
}

/// The engine as the Core runs it: production settings, 250 ms progress.
pub fn production() -> SessionConfig {
    SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(250), ..SessionConfig::default() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "diagnostic: run with --release -- --ignored --nocapture"]
async fn throughput_timeline_diagnostic() {
    let cap = run("cap", 160 * MIB, |b| b.origin_capacity_bps = Some(10 * MIB), production()).await;
    report("origin total 10 MiB/s, Auto", &cap);

    let mixed = run(
        "mixed",
        400 * MIB,
        |b| {
            b.throttle_bps = Some(400 * 1024);
            b.origin_capacity_bps = Some(9 * MIB);
        },
        production(),
    )
    .await;
    report("0.4 MiB/s per connection, origin total 9 MiB/s, Auto", &mixed);
}

/// The shape of the reported download: many connections each paced by the
/// origin, a total cap near 9 MiB/s, and rates that move by up to ±35 %
/// every 250 ms, as flows on the Internet do.
pub fn noisy(b: &mut Behaviour) {
    b.throttle_bps = Some(400 * 1024);
    b.origin_capacity_bps = Some(9 * MIB);
    b.rate_jitter = Some((0.35, Duration::from_millis(250)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "diagnostic: run with --release -- --ignored --nocapture"]
async fn noisy_timeline_diagnostic() {
    let samples = run("noisy", 400 * MIB, noisy, production()).await;
    report("0.4 MiB/s per connection, origin 9 MiB/s, ±35 % jitter every 250 ms, Auto", &samples);
}
