// SPDX-License-Identifier: AGPL-3.0-only
//! The transfer-engine program's consolidated benchmark: one download per
//! invocation, so the same file can be built against the engine before the
//! program (`357ac66`) and after it, and a driver can alternate the two
//! binaries trial by trial.
//!
//! Only what both engines have is used: `DownloadSession::prepare` and `run`,
//! the progress snapshots, and the test origin's own records (the origin is
//! the same crate in both builds). Scenarios and the path model are the stage
//! harness's (`stage1_benchmark.rs`), copied as they are.
//!
//! `CB_SCEN` (a tag), `CB_TRIAL` and `CB_ARM` (a label for the RUN line);
//! run with `--release -- --ignored --nocapture`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::{BoostMode, PressureRule};
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MB: f64 = 1_000_000.0;
const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const ETH: &str = "127.0.0.1";
const WIFI: &str = "127.0.0.2";

fn iface(index: u32, name: &str, ip: &str, kind: InterfaceKind) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(index),
        ipv6_if_index: index,
        name: name.into(),
        description: format!("synthetic test adapter on {ip}"),
        kind,
        oper_state: OperState::Up,
        ipv4: vec![ip.parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

fn one_link() -> Vec<Arc<NetInterface>> {
    vec![iface(951, "Ethernet", ETH, InterfaceKind::Ethernet)]
}

fn two_links() -> Vec<Arc<NetInterface>> {
    vec![iface(951, "Ethernet", ETH, InterfaceKind::Ethernet), iface(952, "Wi-Fi", WIFI, InterfaceKind::WiFi)]
}

/// A path over the Internet: `line` bytes/sec shared, `per_conn` per
/// connection, ±`jitter` every 250 ms, a request costing `req` (round trip
/// plus the server's first byte), a new connection `setup` more, TCP slow
/// start from ten segments per `rtt`.
#[derive(Clone, Copy)]
struct Path {
    line: u64,
    per_conn: u64,
    jitter: f64,
    rtt: Duration,
    req: Duration,
    setup: Duration,
}

impl Path {
    fn shape(self, b: &mut Behaviour) {
        b.origin_capacity_bps = Some(self.line);
        b.throttle_bps = Some(self.per_conn);
        if self.jitter > 0.0 {
            b.rate_jitter = Some((self.jitter, Duration::from_millis(250)));
        }
        b.response_delay = Some(self.req);
        b.connection_setup = Some(self.setup);
        b.slow_start = Some(((14_600.0 / self.rtt.as_secs_f64()) as u64, self.rtt));
    }
}

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn user(rtt: u64, ttfb: u64) -> Path {
    Path { line: 10_500_000, per_conn: 650_000, jitter: 0.3, rtt: ms(rtt), req: ms(rtt + ttfb), setup: ms(2 * rtt) }
}

fn path(line: u64, per_conn: u64, rtt: u64, ttfb: u64) -> Path {
    Path { line, per_conn, jitter: 0.3, rtt: ms(rtt), req: ms(rtt + ttfb), setup: ms(2 * rtt) }
}

type OriginChange = fn(&mut Behaviour);

struct Scenario {
    tag: &'static str,
    size: u64,
    /// What the path sustains, MB/s: the reference for time-to-X %.
    ceiling: f64,
    path: Option<Path>,
    links: fn() -> Vec<Arc<NetInterface>>,
    extra: fn(&mut Behaviour),
    /// Run with [`quick`] settings instead of the production ones.
    quick: bool,
    /// A change to the origin this long after the start.
    event: Option<(Duration, OriginChange)>,
}

fn nothing(_: &mut Behaviour) {}

fn deg_before(b: &mut Behaviour) {
    b.link_capacity_by_source = vec![(ETH.parse().unwrap(), 8 * MIB), (WIFI.parse().unwrap(), 2 * MIB)];
}

fn deg_before_live(b: &mut Behaviour) {
    deg_before(b);
    b.live_link_capacity = true;
}

fn deg_swap(b: &mut Behaviour) {
    b.link_capacity_by_source = vec![(ETH.parse().unwrap(), MIB), (WIFI.parse().unwrap(), 8 * MIB)];
}

/// Controller clocks and sizes scaled down so a decision takes under a
/// second; every rule the production one. The same fields in both builds.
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

fn scenarios() -> Vec<Scenario> {
    let sc = |tag, size, ceiling, path, links, extra| Scenario { tag, size, ceiling, path: Some(path), links, extra, quick: false, event: None };
    let deg = |tag, extra| Scenario {
        tag,
        size: 40 * MIB,
        ceiling: 9.0 * MIB as f64 / MB,
        path: None,
        links: two_links,
        extra,
        quick: true,
        event: Some((Duration::from_millis(1500), deg_swap as OriginChange)),
    };
    vec![
        sc("user-rtt120-ttfb200", 300 * MIB, 10.5, user(120, 200), one_link, nothing),
        sc("knee8-rtt120-ttfb200", 300 * MIB, 10.5, path(10_500_000, 1_400_000, 120, 200), one_link, nothing),
        sc("hc-uncapped-1mb-rtt120-ttfb200", 800 * MIB, 64.0, path(0, 1_000_000, 120, 200), one_link, |b| b.origin_capacity_bps = None),
        sc("mw-healthy-rtt120-ttfb200", 300 * MIB, 10.5, user(120, 200), two_links, nothing),
        sc("mw-dead-rtt120-ttfb200", 300 * MIB, 10.5, user(120, 200), two_links, |b| b.hold_sources = vec![WIFI.parse().unwrap()]),
        sc("mw-asym-rtt120-ttfb200", 300 * MIB, 9.5, user(120, 200), two_links, |b| {
            b.origin_capacity_bps = None;
            b.link_capacity_by_source = vec![(ETH.parse().unwrap(), 8_000_000), (WIFI.parse().unwrap(), 1_500_000)];
        }),
        sc("long-4mb-rtt120-ttfb200", 600 * MIB, 4.0, path(4_000_000, 250_000, 120, 200), one_link, nothing),
        sc("short-1mb", MIB, 10.5, user(120, 200), one_link, nothing),
        sc("short-4mb", 4 * MIB, 10.5, user(120, 200), one_link, nothing),
        sc("short-16mb", 16 * MIB, 10.5, user(120, 200), one_link, nothing),
        sc("short-64mb", 64 * MIB, 10.5, user(120, 200), one_link, nothing),
        Scenario {
            tag: "c429",
            size: 48 * MIB,
            ceiling: 12.0,
            path: None,
            links: one_link,
            extra: |b| {
                b.throttle_bps = Some(3 * MIB);
                b.max_concurrent = Some(4);
            },
            quick: false,
            event: None,
        },
        deg("deg-watch", deg_before),
        deg("deg-live", deg_before_live),
    ]
}

/// Process CPU time (user + kernel), seconds.
#[cfg(windows)]
fn cpu_seconds() -> f64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (z, z, z, z);
    // SAFETY: the pseudo-handle of the current process and four valid
    // out-pointers, as GetProcessTimes requires.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    if ok == 0 {
        return f64::NAN;
    }
    let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
    t(k) + t(u)
}

#[cfg(not(windows))]
fn cpu_seconds() -> f64 {
    f64::NAN
}

/// A scratch folder for one download, removed with everything in it.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, Default)]
struct Sample {
    at: Duration,
    committed: u64,
    active: usize,
}

fn committed_at(s: &[Sample], t: Duration) -> f64 {
    let i = s.partition_point(|x| x.at <= t);
    if i == 0 {
        return 0.0;
    }
    if i >= s.len() {
        return s.last().unwrap().committed as f64;
    }
    let (a, b) = (&s[i - 1], &s[i]);
    let span = (b.at - a.at).as_secs_f64();
    if span <= 0.0 {
        return b.committed as f64;
    }
    a.committed as f64 + (t - a.at).as_secs_f64() / span * (b.committed as f64 - a.committed as f64)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
async fn consolidated() {
    let tag = std::env::var("CB_SCEN").expect("CB_SCEN names a scenario");
    let trial: usize = std::env::var("CB_TRIAL").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let arm = std::env::var("CB_ARM").unwrap_or_else(|_| "this".into());
    let sc = scenarios().into_iter().find(|s| s.tag == tag).unwrap_or_else(|| panic!("no scenario {tag}"));

    let mut b = Behaviour::serving(Behaviour::pseudo_random(sc.size as usize));
    if let Some(p) = sc.path {
        p.shape(&mut b);
    }
    (sc.extra)(&mut b);
    let origin = TestOrigin::start(b).await.unwrap();
    let scratch = Scratch(std::env::temp_dir().join(format!("voltget-cb-{}-{arm}-{trial}", std::process::id())));
    std::fs::create_dir_all(&scratch.0).unwrap();
    let out = scratch.0.join("file.bin");
    let mut cfg = if sc.quick {
        quick()
    } else {
        SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(250), ..SessionConfig::default() }
    };
    // Diagnostics (Phase G): `CB_PRESSURE_RULE=legacy|causal` pins the pressure
    // rule; `CB_DECISIONS=1` prints every Volt Boost decision after the run.
    if let Ok(rule) = std::env::var("CB_PRESSURE_RULE") {
        cfg.controller.pressure_rule = if rule.eq_ignore_ascii_case("legacy") { PressureRule::Legacy } else { PressureRule::Causal };
    }

    let req = DownloadRequest::new(origin.file_url(), &out).unwrap();
    let prepared = Instant::now();
    let session = DownloadSession::prepare(req, cfg, (sc.links)()).await.unwrap();
    let prepare = prepared.elapsed();
    let conns0 = origin.stats().connections_total();
    let spans0 = origin.stats().spans().len();
    let samples: Arc<Mutex<Vec<Sample>>> = Arc::default();
    let sink = samples.clone();
    let cpu0 = cpu_seconds();
    let start = Instant::now();
    let event = async {
        if let Some((after, change)) = sc.event {
            tokio::time::sleep(after).await;
            origin.set(change);
        }
    };
    let download = session.run(move |p| {
        sink.lock().unwrap().push(Sample {
            at: start.elapsed(),
            committed: p.committed_bytes,
            active: p.links.iter().map(|l| l.active_connections).sum(),
        })
    });
    let (summary, ()) = tokio::join!(download, event);
    let summary = summary.expect("download completes");
    if std::env::var_os("CB_DECISIONS").is_some() {
        for d in &summary.boost.decisions {
            println!(
                "DECISION {:>7} ms {:?} {:?} {} -> {} {:?} mean {:?} best {:?} high {} active {} errors {} unanswered {}",
                d.at.as_millis(),
                d.interface,
                d.state,
                d.from,
                d.to,
                d.why,
                d.mean_bps.map(|b| b as u64),
                d.best_bps.map(|b| b as u64),
                d.high_water,
                d.active_connections,
                d.errors,
                d.unanswered
            );
        }
        println!("ERRORS {} UNANSWERED {} THROTTLE_EVENTS {} CHANGES {}", summary.boost.errors, summary.boost.unanswered, summary.boost.throttle_events, summary.boost.connection_changes);
    }
    let elapsed = start.elapsed();
    let cpu = cpu_seconds() - cpu0;
    assert_eq!(std::fs::read(&out).unwrap(), origin.body().as_ref(), "exact file");

    let mut s = vec![Sample::default()];
    s.extend(samples.lock().unwrap().iter().copied());
    let last = *s.last().unwrap();
    s.push(Sample { at: elapsed, committed: sc.size, ..last });

    let mut kv: Vec<(String, String)> = Vec::new();
    let mut put = |k: &str, v: String| kv.push((k.into(), v));
    put("scen", sc.tag.into());
    put("arm", arm.clone());
    put("trial", trial.to_string());
    put("completion", format!("{:.3}", elapsed.as_secs_f64()));
    put("prepare_s", format!("{:.3}", prepare.as_secs_f64()));
    put("wait", format!("{:.3}", (prepare + elapsed).as_secs_f64()));
    for secs in [5u64, 10] {
        put(&format!("first{secs}"), format!("{:.2}", committed_at(&s, Duration::from_secs(secs)) / MB));
    }
    // Time to 90 % of the ceiling: the 2 s trailing rate crossing it.
    let w = Duration::from_secs(2);
    let t90 = s
        .iter()
        .filter(|p| p.at >= w)
        .find(|p| (p.committed as f64 - committed_at(&s, p.at - w)) / w.as_secs_f64() / MB >= 0.9 * sc.ceiling)
        .map(|p| format!("{:.2}", p.at.as_secs_f64()))
        .unwrap_or_else(|| "-".into());
    put("t90", t90);
    for (name, share) in [("tail90", 0.90), ("tail95", 0.95)] {
        let reached = s.iter().find(|x| x.committed as f64 >= share * sc.size as f64).map(|x| x.at);
        let (took, ideal) = match reached {
            Some(t) if !t.is_zero() => {
                let rate = share * sc.size as f64 / t.as_secs_f64();
                (elapsed.saturating_sub(t).as_secs_f64(), (1.0 - share) * sc.size as f64 / rate)
            }
            _ => (0.0, 0.0),
        };
        put(name, format!("{took:.2}"));
        put(&format!("{name}_ideal"), format!("{ideal:.2}"));
    }
    put("peak_active", s.iter().map(|x| x.active).max().unwrap_or(0).to_string());
    put("requests", (origin.stats().spans().len() - spans0).to_string());
    put("sockets", (origin.stats().connections_total() - conns0).to_string());
    put("cpu_s", format!("{cpu:.2}"));
    let line: Vec<String> = kv.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    println!("RUN {}", line.join(" "));
}
