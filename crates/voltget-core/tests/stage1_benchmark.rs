// SPDX-License-Identifier: AGPL-3.0-only
//! Stage-1 benchmark: the production loop against continuous streams, with
//! Volt Boost unchanged in both. A diagnostic, `#[ignore]`d.
//!
//! ```text
//! S1_SCEN=user-rtt120-ttfb200 S1_TRIALS=20 S1_ARMS=base,stream \
//! cargo test --release -p voltget-core --test stage1_benchmark -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Arms: `base` and `base2` (the production loop twice, for the A/A noise
//! floor) and `stream` (`SessionConfig::continuous_streams`). The arms of a
//! trial run back to back, in an order that rotates from trial to trial.
//!
//! One `RUN` line per download, `key=value`, for the analysis script. All
//! throughput is useful committed bytes.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{
    ConnectionPermits, DownloadRequest, DownloadSession, DownloadSummary, SessionConfig, Spread,
};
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
    vec![iface(951, "Ethernet", "127.0.0.1", InterfaceKind::Ethernet)]
}

fn two_links() -> Vec<Arc<NetInterface>> {
    vec![iface(951, "Ethernet", "127.0.0.1", InterfaceKind::Ethernet), iface(952, "Wi-Fi", WIFI, InterfaceKind::WiFi)]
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

/// A path over the Internet, as the E-series benchmarks modelled it:
/// `line` bytes/sec shared, `per_conn` per connection, ±`jitter` every
/// 250 ms, a request costing `req` (round trip plus the server's first byte),
/// a new connection `setup` more, TCP slow start from ten segments per `rtt`.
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

struct Scenario {
    tag: &'static str,
    size: u64,
    /// What the path sustains, MB/s: the reference for time-to-X %.
    ceiling: f64,
    path: Option<Path>,
    links: fn() -> Vec<Arc<NetInterface>>,
    extra: fn(&mut Behaviour),
    /// Whether a final level under 24 counts as held low (the reported shape).
    held_low_applies: bool,
    /// Run with [`quick`] settings instead of the production ones.
    quick: bool,
    /// A change to the origin this long after the start.
    event: Option<(Duration, OriginChange)>,
}

type OriginChange = fn(&mut Behaviour);

fn nothing(_: &mut Behaviour) {}

/// The degradation watch: `volt_boost::f_allocation_follows_a_link_that_degrades`
/// as a benchmark. Ethernet leads at 8 MiB/s with Wi-Fi at 2; at 1.5 s they
/// swap to 1 and 8. `deg-live` also slows what is already in flight, as a
/// real link would; `deg-watch` keeps the test's own origin, where only
/// requests sent after the change see it.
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

const DEG_SWAP_AT: Duration = Duration::from_millis(1500);
/// Ethernet's share of the capacity after the swap, and the total.
const DEG_A_SHARE: f64 = 1.0 / 9.0;
const DEG_AFTER_BPS: f64 = 9.0 * MIB as f64;

/// As `volt_boost.rs`: controller clocks and sizes scaled down so a decision
/// takes under a second; every rule the production one.
fn quick(stream: bool) -> SessionConfig {
    let mut c = SessionConfig {
        boost: BoostMode::Auto,
        telemetry_interval: Duration::from_millis(100),
        checkpoint_interval: Duration::from_millis(500),
        continuous_streams: stream,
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
    let sc = |tag, size, ceiling, path, links, extra, held| Scenario {
        tag,
        size,
        ceiling,
        path: Some(path),
        links,
        extra,
        held_low_applies: held,
        quick: false,
        event: None,
    };
    let deg = |tag, extra| Scenario {
        tag,
        size: 40 * MIB,
        ceiling: DEG_AFTER_BPS / MB,
        path: None,
        links: two_links,
        extra,
        held_low_applies: false,
        quick: true,
        event: Some((DEG_SWAP_AT, deg_swap as OriginChange)),
    };
    vec![
        sc("user-rtt120-ttfb200", 300 * MIB, 10.5, user(120, 200), one_link, nothing, true),
        sc("user-rtt40", 300 * MIB, 10.5, user(40, 0), one_link, nothing, true),
        sc("knee8-rtt120-ttfb200", 300 * MIB, 10.5, path(10_500_000, 1_400_000, 120, 200), one_link, nothing, false),
        sc(
            "hc-uncapped-1mb-rtt120-ttfb200",
            800 * MIB,
            64.0,
            path(0, 1_000_000, 120, 200),
            one_link,
            |b| b.origin_capacity_bps = None,
            false,
        ),
        sc("mw-healthy-rtt120-ttfb200", 300 * MIB, 10.5, user(120, 200), two_links, nothing, true),
        sc(
            "mw-dead-rtt120-ttfb200",
            300 * MIB,
            10.5,
            user(120, 200),
            two_links,
            |b| b.hold_sources = vec![WIFI.parse().unwrap()],
            true,
        ),
        // Stage 3: long enough (about 160 s) for every connection to pass the
        // client's 120 s age limit, on a 32 Mbit/s line at 0.25 MB/s per
        // connection.
        sc("long-4mb-rtt120-ttfb200", 600 * MIB, 4.0, path(4_000_000, 250_000, 120, 200), one_link, nothing, false),
        // Stage 4: short and medium files on the same path, where request
        // setup is a large share of the work.
        sc("short-1mb", MIB, 10.5, user(120, 200), one_link, nothing, false),
        sc("short-4mb", 4 * MIB, 10.5, user(120, 200), one_link, nothing, false),
        sc("short-16mb", 16 * MIB, 10.5, user(120, 200), one_link, nothing, false),
        sc("short-64mb", 64 * MIB, 10.5, user(120, 200), one_link, nothing, false),
        // Stage 6: two links, one five times slower, sharing no line cap: the
        // slow one must not hold the end.
        sc(
            "mw-asym-rtt120-ttfb200",
            300 * MIB,
            9.5,
            user(120, 200),
            two_links,
            |b| {
                b.origin_capacity_bps = None;
                b.link_capacity_by_source = vec![(ETH.parse().unwrap(), 8_000_000), (WIFI.parse().unwrap(), 1_500_000)];
            },
            false,
        ),
        // Stage 5: an origin that answers 429 (Retry-After: 1) above four
        // concurrent responses, 3 MiB/s each, as `volt_boost_2_benchmark`.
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
            held_low_applies: false,
            quick: false,
            event: None,
        },
        deg("deg-watch", deg_before),
        deg("deg-live", deg_before_live),
    ]
}

#[derive(Clone, Copy)]
struct Arm {
    name: &'static str,
    stream: bool,
    /// The client's connection age limit, where the arm sets one.
    max_age: Option<Duration>,
    /// Stage 8: the Add dialog probed the address first, and the download is
    /// prepared over that probe's clients (`prepare_over`).
    preflight: bool,
    /// ENG-017: while the dialog was open it also fetched the file's first
    /// 4 MiB, which the download starts with (`adopt_prefix`).
    prefetch: bool,
}

fn arms() -> Vec<Arm> {
    let all = [
        Arm { name: "base", stream: false, max_age: None, preflight: false, prefetch: false },
        Arm { name: "base2", stream: false, max_age: None, preflight: false, prefetch: false },
        Arm { name: "stream", stream: true, max_age: None, preflight: false, prefetch: false },
        // Stage 3: streams with the connection age limit out of the way.
        Arm { name: "noage", stream: true, max_age: Some(Duration::from_secs(3600)), preflight: false, prefetch: false },
        // Stage 8: streams, started from the Add dialog's probe.
        Arm { name: "preflight", stream: true, max_age: None, preflight: true, prefetch: false },
        // ENG-017: the same, with the first 4 MiB fetched while the dialog was open.
        Arm { name: "prefetch", stream: true, max_age: None, preflight: true, prefetch: true },
    ];
    let want = std::env::var("S1_ARMS").unwrap_or_else(|_| "base,stream".into());
    want.split(',').filter_map(|w| all.iter().find(|a| a.name == w.trim()).copied()).collect()
}

#[derive(Clone, Copy, Default)]
struct Sample {
    at: Duration,
    committed: u64,
    target: usize,
    active: usize,
    link_committed: [u64; 2],
    link_active: [usize; 2],
}

fn link_slot(id: InterfaceId) -> Option<usize> {
    match id.if_index {
        951 => Some(0),
        952 => Some(1),
        _ => None,
    }
}

/// One response body as the origin sent it, relative to the session start.
#[derive(Clone, Copy)]
struct Span {
    conn: u64,
    source: IpAddr,
    bytes: u64,
    requested: Option<Duration>,
    first: Duration,
    last: Duration,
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

struct Run {
    samples: Vec<Sample>,
    spans: Vec<Span>,
    elapsed: Duration,
    size: u64,
    summary: DownloadSummary,
    cpu: f64,
    start: Instant,
    /// When the scenario's change reached the origin.
    swap: Option<Duration>,
    /// `DownloadSession::prepare`: resolving and probing the source, before
    /// the transfer (and the rest of this report's clock) starts.
    prepare: Duration,
}

async fn run(tag: &str, sc: &Scenario, arm: Arm) -> Run {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(sc.size as usize));
    if let Some(path) = sc.path {
        path.shape(&mut b);
    }
    (sc.extra)(&mut b);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile(std::env::temp_dir().join(format!("voltget-s1-{tag}-{}.bin", std::process::id())));
    let cfg = if sc.quick {
        quick(arm.stream)
    } else {
        SessionConfig {
            boost: BoostMode::Auto,
            telemetry_interval: Duration::from_millis(250),
            continuous_streams: arm.stream,
            ..SessionConfig::default()
        }
    };
    let mut cfg = cfg;
    if let Some(age) = arm.max_age {
        cfg.client.max_connection_age = age;
    }
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    // What the user waits for after pressing Download. With `preflight` the
    // dialog's probe ran before, while the address was being typed.
    let warm = if arm.preflight {
        let transport = voltget_core::session::Transport::new(&(sc.links)(), &cfg.client).unwrap();
        let ctx = voltget_core::net::context::RequestContext::default();
        let (outcome, answered, _) = voltget_core::session::probe_http_at_once(transport.clients(), &origin.file_url(), &ctx).await.unwrap();
        // The dialog's prefetch, as the app makes it: one ranged request
        // over the probe's connection, into memory.
        let prefix = if arm.prefetch {
            let mut buf = Vec::new();
            let uri: http::Uri = origin.file_url().parse().unwrap();
            let client = transport.clients()[answered].clone();
            voltget_core::net::fetch::fetch_prefix(&client, &ctx, &uri, (4 * MIB).min(sc.size), Duration::from_secs(10), |_| true, |d| buf.extend_from_slice(d)).await.unwrap();
            Some((buf, outcome.identity.size, outcome.identity.validator.clone()))
        } else {
            None
        };
        Some((transport, prefix))
    } else {
        None
    };
    let prepared = Instant::now();
    let (session, adopted) = match warm {
        Some((transport, prefix)) => {
            let mut s = DownloadSession::prepare_over(req, cfg, (sc.links)(), transport).await.unwrap();
            let n = match prefix {
                Some((bytes, size, validator)) => s.adopt_prefix(&bytes, size, &validator).await.unwrap(),
                None => 0,
            };
            (s, n)
        }
        None => (DownloadSession::prepare(req, cfg, (sc.links)()).await.unwrap(), 0),
    };
    let prepare = prepared.elapsed();
    let spans0 = origin.stats().spans().len();
    let snaps: Arc<Mutex<Vec<Sample>>> = Arc::default();
    let sink = snaps.clone();
    let cpu0 = cpu_seconds();
    let start = Instant::now();
    let event = async {
        let (after, change) = sc.event?;
        tokio::time::sleep(after).await;
        origin.set(change);
        Some(start.elapsed())
    };
    let download = session.run(move |s| {
        let (mut link_committed, mut link_active) = ([0u64; 2], [0usize; 2]);
        for l in &s.links {
            if let Some(i) = link_slot(InterfaceId::new(l.interface_id)) {
                link_committed[i] = l.bytes_committed;
                link_active[i] = l.active_connections;
            }
        }
        sink.lock().unwrap().push(Sample {
            at: start.elapsed(),
            committed: s.committed_bytes,
            target: s.boost.target_connections,
            active: s.boost.active_connections,
            link_committed,
            link_active,
        })
    });
    let (summary, swap) = tokio::join!(download, event);
    let summary = summary.expect("download completes");
    let elapsed = start.elapsed();
    let cpu = cpu_seconds() - cpu0;
    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "exact file");
    // What the download already has when it starts: the dialog's prefetch.
    let mut samples = vec![Sample { committed: adopted, ..Sample::default() }];
    samples.extend(snaps.lock().unwrap().iter().copied());
    let last = *samples.last().unwrap();
    samples.push(Sample { at: elapsed, committed: sc.size, ..last });
    let spans = origin
        .stats()
        .spans()
        .into_iter()
        .skip(spans0)
        .filter_map(|s| {
            Some(Span {
                conn: s.conn,
                source: s.source,
                bytes: s.end - s.start,
                requested: s.requested.map(|q| q.saturating_duration_since(start)),
                first: s.first_byte?.saturating_duration_since(start),
                last: s.last_byte?.saturating_duration_since(start),
            })
        })
        .collect();
    Run { samples, spans, elapsed, size: sc.size, summary, cpu, start, swap, prepare }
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

fn tail_at(r: &Run) -> Duration {
    r.samples.iter().find(|x| x.committed as f64 >= 0.9 * r.size as f64).map(|x| x.at).unwrap_or(r.elapsed)
}

fn spread(s: &Spread) -> String {
    format!("{:.1}/{:.1}/{:.1}", s.mean_ms, s.p50_ms, s.p95_ms)
}

/// One `RUN` line.
fn report(scen: &str, arm: &str, trial: usize, sc: &Scenario, r: &Run) -> String {
    let s = &r.samples;
    let tail = tail_at(r);
    let mut kv: Vec<(String, String)> = Vec::new();
    let mut put = |k: &str, v: String| kv.push((k.into(), v));
    put("scen", scen.into());
    put("arm", arm.into());
    put("trial", trial.to_string());
    put("completion", format!("{:.3}", r.elapsed.as_secs_f64()));
    put("avg", format!("{:.3}", r.size as f64 / MB / r.elapsed.as_secs_f64()));
    // Endgame (Stage 6): from 90 % and 95 % of the file committed to done,
    // and what that share would take at the rate the download had reached it
    // with. Their ratio is how much the end drags.
    for (name, share) in [("tail90", 0.90), ("tail95", 0.95)] {
        let reached = s.iter().find(|x| x.committed as f64 >= share * r.size as f64).map(|x| x.at);
        let (took, ideal) = match reached {
            Some(t) if !t.is_zero() => {
                let rate = share * r.size as f64 / t.as_secs_f64();
                (r.elapsed.saturating_sub(t).as_secs_f64(), (1.0 - share) * r.size as f64 / rate)
            }
            _ => (0.0, 0.0),
        };
        put(name, format!("{took:.2}"));
        put(&format!("{name}_ideal"), format!("{ideal:.2}"));
    }
    let ttfb = r.spans.iter().map(|x| x.first.as_secs_f64()).fold(f64::INFINITY, f64::min);
    put("ttfb", format!("{:.3}", if ttfb.is_finite() { ttfb } else { 0.0 }));
    put("prepare_s", format!("{:.3}", r.prepare.as_secs_f64()));
    // What the user waits for after pressing Download (ENG-017): to the
    // first MiB committed, and to done, preparation included.
    let first_mib = s.iter().find(|x| x.committed >= MIB.min(r.size)).map(|x| x.at).unwrap_or(r.elapsed);
    put("to_first_mib", format!("{:.3}", (r.prepare + first_mib).as_secs_f64()));
    put("to_done", format!("{:.3}", (r.prepare + r.elapsed).as_secs_f64()));
    for secs in [5u64, 10, 20] {
        put(&format!("first{secs}"), format!("{:.2}", committed_at(s, Duration::from_secs(secs)) / MB));
    }
    // Time to X % of the ceiling: the 2 s trailing rate crossing it.
    let w = Duration::from_secs(2);
    for (name, x) in [("t50", 0.5), ("t80", 0.8), ("t90", 0.9), ("t95", 0.95)] {
        let t = s
            .iter()
            .filter(|p| p.at >= w)
            .find(|p| (p.committed as f64 - committed_at(s, p.at - w)) / w.as_secs_f64() / MB >= x * sc.ceiling)
            .map(|p| format!("{:.2}", p.at.as_secs_f64()))
            .unwrap_or_else(|| "-".into());
        put(name, t);
    }
    // Levels: at 20 s, before the tail, the most, and time-weighted.
    let level_at = |t: Duration| s.iter().rev().find(|x| x.at <= t && x.target > 0).map(|x| x.target).unwrap_or(0);
    put("level20", level_at(Duration::from_secs(20)).to_string());
    put("final", level_at(tail).to_string());
    put("max", s.iter().map(|x| x.target).max().unwrap_or(0).to_string());
    put("max_active", s.iter().map(|x| x.active).max().unwrap_or(0).to_string());
    let (mut act_s, mut body_s) = (0.0, 0.0);
    for w2 in s.windows(2).filter(|w2| w2[1].at <= tail) {
        let dt = (w2[1].at - w2[0].at).as_secs_f64();
        act_s += w2[1].active as f64 * dt;
        body_s += dt;
    }
    put("mean_active", format!("{:.2}", if body_s > 0.0 { act_s / body_s } else { 0.0 }));
    let conn_s: f64 = s.windows(2).map(|w2| w2[1].active as f64 * (w2[1].at - w2[0].at).as_secs_f64()).sum();
    put("conn_s", format!("{:.1}", conn_s));
    // Useful rate per active connection in the body (before the tail).
    put("per_conn", format!("{:.4}", if act_s > 0.0 { committed_at(s, tail) / MB / act_s } else { 0.0 }));
    // Useful throughput at each level held in the body (after 3 s, before
    // the tail): level:MB/s:seconds.
    let mut by_level: BTreeMap<usize, (f64, f64)> = BTreeMap::new();
    for w2 in s.windows(2) {
        if w2[0].at < Duration::from_secs(3) || w2[1].at > tail || w2[0].target == 0 {
            continue;
        }
        let e = by_level.entry(w2[0].target).or_default();
        e.0 += (w2[1].committed - w2[0].committed) as f64;
        e.1 += (w2[1].at - w2[0].at).as_secs_f64();
    }
    put(
        "levels",
        by_level
            .iter()
            .filter(|(_, (_, t))| *t >= 1.0)
            .map(|(l, (b, t))| format!("{l}:{:.3}:{:.1}", b / MB / t, t))
            .collect::<Vec<_>>()
            .join("|"),
    );
    let held = |lvl: usize| sc.held_low_applies && lvl > 0 && lvl < 24;
    put("held20", u8::from(held(level_at(Duration::from_secs(20)))).to_string());
    put("held_end", u8::from(held(level_at(tail))).to_string());
    let b = &r.summary.boost;
    let t = &b.transfer;
    put("requests", t.range_requests.to_string());
    put("client_requests", b.requests.to_string());
    put("opened", b.connections_opened.to_string());
    put("sockets", t.sockets_used.to_string());
    put("reused", t.reused_requests.to_string());
    put("exact", t.exact_ends.to_string());
    put("req_per_socket", format!("{:.2}", t.range_requests as f64 / t.sockets_used.max(1) as f64));
    put("max_req_per_socket", t.max_requests_per_socket.to_string());
    put("bytes_per_socket_mb", format!("{:.2}", t.useful_bytes_per_socket / MB));
    put("req_mb", format!("{:.3}", t.request_bytes_mean / MB));
    put("first_byte_ms", spread(&t.first_byte));
    put("end_to_req_ms", spread(&t.end_to_request));
    put("end_to_byte_ms", spread(&t.end_to_useful_byte));
    put("idle_conn_s", format!("{:.2}", t.idle_connection_seconds));
    let p = &t.placements;
    put("placed", format!("{}/{}/{}/{}/{}/{}", p.continued, p.took_over, p.midpoint, p.gap_start, p.earliest_free, p.reclaimed));
    put("took_over_mb", format!("{:.2}", p.took_over_bytes as f64 / MB));
    put("reclaimed_mb", format!("{:.2}", p.reclaimed_bytes as f64 / MB));
    put("released", p.released.to_string());
    put("released_mb", format!("{:.2}", p.released_bytes as f64 / MB));
    put("released_untouched", p.released_untouched.to_string());
    put("retired_aged", t.retired_aged.to_string());
    put("retired_idle", t.retired_idle.to_string());
    put("wakes", format!("{}/{}", t.event_wakes, t.fallback_wakes));
    put("splits", b.wire.lease_splits.to_string());
    put("steals", b.wire.tail_steals.to_string());
    put("changes", b.connection_changes.to_string());
    put("errors", b.errors.to_string());
    // Waste: what the origin sent, and what the engine read, against the file.
    let served: u64 = r.spans.iter().map(|x| x.bytes).sum();
    put("served_mb", format!("{:.2}", served as f64 / MB));
    put("eff_server", format!("{:.4}", r.size as f64 / served.max(1) as f64));
    put("eff_client", format!("{:.4}", b.wire.useful_bytes as f64 / b.wire.received_bytes.max(1) as f64));
    put("abandoned_mb", format!("{:.2}", b.wire.abandoned_estimate_bytes as f64 / MB));
    // The origin's view of reuse: responses per TCP connection, and the time
    // each reused connection sat between one response and the next.
    let mut by_conn: BTreeMap<u64, Vec<Span>> = BTreeMap::new();
    for x in &r.spans {
        by_conn.entry(x.conn).or_default().push(*x);
    }
    let mut gaps = 0.0;
    for v in by_conn.values_mut() {
        v.sort_by_key(|x| x.first);
        for w2 in v.windows(2) {
            gaps += w2[1].first.saturating_sub(w2[0].last).as_secs_f64();
        }
    }
    put("server_conns", by_conn.len().to_string());
    put("server_resp_per_conn", format!("{:.2}", r.spans.len() as f64 / by_conn.len().max(1) as f64));
    put("server_gap_s", format!("{:.2}", gaps));
    put("cpu_s", format!("{:.3}", r.cpu));

    // Per link: what each link carried, held on lease, and for how long.
    let reserved: Vec<(Duration, [u64; 2])> = t
        .reserved
        .iter()
        .map(|x| {
            let mut v = [0u64; 2];
            for (id, bytes) in &x.by_link {
                if let Some(i) = link_slot(*id) {
                    v[i] = *bytes;
                }
            }
            (x.at.saturating_duration_since(r.start), v)
        })
        .collect();
    let two_links = s.iter().any(|x| x.link_active[1] > 0 || x.link_committed[1] > 0)
        || reserved.iter().any(|(_, v)| v[1] > 0);
    if two_links {
        for i in 0..2 {
            let conn_s: f64 =
                s.windows(2).map(|w2| w2[1].link_active[i] as f64 * (w2[1].at - w2[0].at).as_secs_f64()).sum();
            let committed = s.iter().map(|x| x.link_committed[i]).max().unwrap_or(0);
            let secs = |d: Option<Duration>| d.map(|d| format!("{:.2}", d.as_secs_f64())).unwrap_or_else(|| "-".into());
            put(&format!("l{i}_mb"), format!("{:.2}", committed as f64 / MB));
            put(&format!("l{i}_conn_s"), format!("{:.1}", conn_s));
            put(&format!("l{i}_mean_active"), format!("{:.2}", conn_s / r.elapsed.as_secs_f64()));
            put(&format!("l{i}_per_conn"), format!("{:.4}", if conn_s > 0.0 { committed as f64 / MB / conn_s } else { 0.0 }));
            put(&format!("l{i}_last_active_s"), secs(s.iter().rev().find(|x| x.link_active[i] > 0).map(|x| x.at)));
            put(&format!("l{i}_max_res_mb"), format!("{:.2}", reserved.iter().map(|(_, v)| v[i]).max().unwrap_or(0) as f64 / MB));
            let res_s: f64 = reserved.windows(2).map(|w2| w2[0].1[i] as f64 * (w2[1].0 - w2[0].0).as_secs_f64()).sum();
            put(&format!("l{i}_res_mbs"), format!("{:.2}", res_s / MB));
            put(&format!("l{i}_last_res_s"), secs(reserved.iter().rev().find(|(_, v)| v[i] > 0).map(|(t, _)| *t)));
        }
    }

    // Measured request sizing: the rate each used (per connection) and the
    // size it got. A link's rate lags a change in what it delivers, so this
    // shows what the sizing saw, not what the link could do.
    let horizon: Vec<(Duration, usize, u64, f64)> = t
        .sizing
        .iter()
        .filter_map(|x| match x.sizing {
            voltget_core::scheduler::policy::RequestSizing::Horizon { per_connection_bps, .. } => {
                Some((x.at, link_slot(x.iface).unwrap_or(0), x.bytes, per_connection_bps))
            }
            voltget_core::scheduler::policy::RequestSizing::WarmUp | voltget_core::scheduler::policy::RequestSizing::Share { .. } => None,
        })
        .collect();
    let summarise = |v: &[&(Duration, usize, u64, f64)]| {
        if v.is_empty() {
            return "0".to_string();
        }
        let n = v.len() as f64;
        format!(
            "{}/{:.3}/{:.3}",
            v.len(),
            v.iter().map(|x| x.3).sum::<f64>() / n / MB,
            v.iter().map(|x| x.2 as f64).sum::<f64>() / n / MB
        )
    };
    put("sz_all", summarise(&horizon.iter().collect::<Vec<_>>()));

    // The degradation watch.
    if let Some(sw) = r.swap {
        // Ethernet's measured sizing either side of the change: n/rate MB/s/size MB.
        let after: Vec<_> = horizon.iter().filter(|x| x.1 == 0 && x.0 >= sw).collect();
        put("sz_eth_after", summarise(&after));
        let before: Vec<_> = horizon.iter().filter(|x| x.1 == 0 && x.0 < sw).collect();
        put("sz_eth_before", summarise(&before));
        let eth: IpAddr = ETH.parse().unwrap();
        let at = |t: Duration| s.iter().rev().find(|x| x.at <= t).copied().unwrap_or_default();
        let before = at(sw);
        let end = *s.last().unwrap();
        let res = reserved.iter().rev().find(|(t, _)| *t <= sw).map(|(_, v)| *v).unwrap_or([0, 0]);
        put("deg_swap_s", format!("{:.3}", sw.as_secs_f64()));
        put("deg_res_a_mb", format!("{:.2}", res[0] as f64 / MB));
        put("deg_res_b_mb", format!("{:.2}", res[1] as f64 / MB));
        put("deg_active_a", before.link_active[0].to_string());
        put("deg_res_per_conn_a_mb", format!("{:.2}", res[0] as f64 / before.link_active[0].max(1) as f64 / MB));
        // Requests Ethernet sent before the change: their mean size.
        let pre: Vec<&Span> = r.spans.iter().filter(|x| x.source == eth && x.requested.is_some_and(|q| q < sw)).collect();
        put(
            "deg_req_a_mb",
            format!("{:.2}", if pre.is_empty() { 0.0 } else { pre.iter().map(|x| x.bytes).sum::<u64>() as f64 / pre.len() as f64 / MB }),
        );
        // Until Ethernet holds at most a second of its degraded capacity.
        put(
            "deg_leave_s",
            reserved
                .iter()
                .find(|(t, v)| *t >= sw && v[0] <= MIB)
                .map(|(t, _)| format!("{:.2}", (*t - sw).as_secs_f64()))
                .unwrap_or_else(|| "-".into()),
        );
        // What Ethernet carried after the change, against its share.
        let a_after = end.link_committed[0].saturating_sub(before.link_committed[0]) as f64;
        let remaining = r.size.saturating_sub(before.committed) as f64;
        put("deg_a_after_mb", format!("{:.2}", a_after / MB));
        put("deg_a_fair_mb", format!("{:.2}", remaining * DEG_A_SHARE / MB));
        put("deg_a_excess_mb", format!("{:.2}", (a_after - remaining * DEG_A_SHARE) / MB));
        // The watch test's own check, from a second after the change.
        let settle = at(sw + Duration::from_secs(1));
        let after_a = end.link_committed[0].saturating_sub(settle.link_committed[0]) as f64;
        let after_b = end.link_committed[1].saturating_sub(settle.link_committed[1]) as f64;
        put("deg_ab_ratio", format!("{:.2}", after_b / after_a.max(1.0)));
        put("deg_test_pass", u8::from(after_b > after_a * 2.0).to_string());
        put(
            "deg_a_last_s",
            r.spans
                .iter()
                .filter(|x| x.source == eth)
                .map(|x| x.last)
                .max()
                .map(|l| format!("{:.2}", l.saturating_sub(sw).as_secs_f64()))
                .unwrap_or_else(|| "-".into()),
        );
        // Completion against the capacity left after the change.
        let ideal = sw.as_secs_f64() + remaining / DEG_AFTER_BPS;
        put("deg_ideal_s", format!("{:.2}", ideal));
        put("deg_penalty_s", format!("{:.2}", r.elapsed.as_secs_f64() - ideal));
    }
    let mut line = String::from("RUN");
    for (k, v) in kv {
        line.push(' ');
        line.push_str(&k);
        line.push('=');
        line.push_str(&v);
    }
    line
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "diagnostic: run with --release -- --ignored --nocapture --test-threads=1"]
async fn stage1_benchmark() {
    let filter = std::env::var("S1_SCEN").unwrap_or_else(|_| "user-rtt120-ttfb200".into());
    let trials: usize = std::env::var("S1_TRIALS").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    // Numbering for added trials, so the rotation and the pairing carry on.
    let first: usize = std::env::var("S1_FIRST_TRIAL").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let arms = arms();
    let want: Vec<&str> = filter.split(',').map(str::trim).collect();
    for sc in scenarios().into_iter().filter(|s| want.contains(&s.tag)) {
        for trial in first..first + trials {
            for k in 0..arms.len() {
                let arm = arms[(k + trial) % arms.len()];
                let r = run(&format!("{}-{}-{trial}", sc.tag, arm.name), &sc, arm).await;
                println!("{}", report(sc.tag, arm.name, trial, &sc, &r));
                if std::env::var_os("S1_TAIL").is_some() {
                    // The endgame, response by response: everything the origin
                    // was still sending once 90 % was committed, and the level.
                    let t90 = tail_at(&r);
                    let mut spans: Vec<&Span> = r.spans.iter().filter(|x| x.last >= t90).collect();
                    spans.sort_by_key(|x| x.first);
                    for x in spans {
                        println!(
                            "TAILSPAN arm={} conn={} req={:.2} first={:.2} last={:.2} mb={:.2}",
                            arm.name,
                            x.conn,
                            x.requested.map_or(-1.0, |q| q.as_secs_f64()),
                            x.first.as_secs_f64(),
                            x.last.as_secs_f64(),
                            x.bytes as f64 / MB
                        );
                    }
                    for x in r.samples.iter().filter(|x| x.at + Duration::from_millis(250) >= t90) {
                        println!(
                            "TAILSAMPLE arm={} at={:.2} mb={:.2} active={} target={}",
                            arm.name,
                            x.at.as_secs_f64(),
                            x.committed as f64 / MB,
                            x.active,
                            x.target
                        );
                    }
                }
                if std::env::var_os("S1_DECISIONS").is_some() {
                    // Every Volt Boost decision: when, which link, and why.
                    for d in &r.summary.boost.decisions {
                        println!(
                            "DECISION arm={} at={:.2} link={} state={:?} {}->{} why={:?} mean={:.2} active={}",
                            arm.name,
                            d.at.as_secs_f64(),
                            link_slot(d.interface).unwrap_or(9),
                            d.state,
                            d.from,
                            d.to,
                            d.why,
                            d.mean_bps.unwrap_or(0.0) / MB,
                            d.active_connections
                        );
                    }
                }
            }
        }
    }
}
