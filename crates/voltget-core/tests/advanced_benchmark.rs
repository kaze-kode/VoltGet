// SPDX-License-Identifier: AGPL-3.0-only
//! Advanced performance program: the finished transfer engine under a real
//! round trip, over HTTP/1.1 or HTTP/2, with its disk and memory costs. A
//! diagnostic, `#[ignore]`d.
//!
//! ```text
//! AB_SCEN=a-cdn100-rtt250 AB_TRIALS=5 AB_ARMS=h1,h2 \
//! cargo test --release -p voltget-core --features test-trust-roots --test advanced_benchmark -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The round trip is real ([`LatencyProxy`]): TLS handshakes and HTTP/2's
//! `WINDOW_UPDATE` cross it, which the origin's fixed delays cannot model.
//! The origin still models what a loopback path lacks: the line, the
//! per-connection cap, TCP slow start and jitter.
//!
//! Arms: `h1` (the origin agrees to HTTP/1.1 only), `h2` (it agrees to h2, as
//! the engine offers first), and `plain` (no TLS). An arm may set environment
//! variables for an experiment build. The arms of a trial run back to back,
//! in an order that rotates from trial to trial. One `RUN` line per download;
//! all throughput is useful committed bytes.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_testserver::{Behaviour, LatencyProxy, TestOrigin};

const MB: f64 = 1_000_000.0;
const MIB: u64 = 1024 * 1024;
const ETH: &str = "127.0.0.1";
const WIFI: &str = "127.0.0.2";
/// The most a path keeps unacknowledged: a Windows receive window at its
/// usual autotuned largest.
const TCP_WINDOW: usize = 16 * MIB as usize;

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

struct TempFile(std::path::PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

/// The path, as the origin models it over a real round trip: `line` shared
/// (0: none), `per_conn` per connection (0: none), ±30 % jitter every 250 ms,
/// `ttfb` of server time per request, and TCP slow start from ten segments
/// per round trip. The round trip itself, and so the handshakes, is the
/// proxy's.
#[derive(Clone, Copy)]
struct Path {
    line: u64,
    per_conn: u64,
    ttfb: Duration,
}

impl Path {
    fn shape(self, b: &mut Behaviour, rtt: Duration) {
        b.origin_capacity_bps = (self.line > 0).then_some(self.line);
        b.throttle_bps = (self.per_conn > 0).then_some(self.per_conn);
        b.rate_jitter = Some((0.3, ms(250)));
        b.response_delay = (!self.ttfb.is_zero()).then_some(self.ttfb);
        if !rtt.is_zero() {
            b.slow_start = Some(((14_600.0 / rtt.as_secs_f64()) as u64, rtt));
        }
    }
}

struct Scenario {
    tag: &'static str,
    size: u64,
    /// What the path sustains, MB/s: the reference for time-to-X %.
    ceiling: f64,
    rtt: Duration,
    path: Path,
    links: fn() -> Vec<Arc<NetInterface>>,
    extra: fn(&mut Behaviour),
    /// Serve [`voltget_testserver::virtual_byte`]s instead of a body held in
    /// memory: files larger than the harness should hold twice.
    generated: bool,
}

fn nothing(_: &mut Behaviour) {}

fn scenarios() -> Vec<Scenario> {
    let sc = |tag, size, ceiling, rtt, path, links, extra| Scenario { tag, size, ceiling, rtt: ms(rtt), path, links, extra, generated: false };
    let big = |tag, size, ceiling, line| Scenario {
        tag,
        size,
        ceiling,
        rtt: Duration::ZERO,
        path: Path { line, per_conn: 0, ttfb: Duration::ZERO },
        links: one_link,
        extra: nothing,
        generated: true,
    };
    let cdn = |line| Path { line, per_conn: 0, ttfb: ms(50) };
    let user = Path { line: 10_500_000, per_conn: 650_000, ttfb: ms(200) };
    vec![
        // A fast line and an origin that caps nothing per connection: a CDN.
        sc("a-cdn100-rtt120", 512 * MIB, 100.0, 120, cdn(100_000_000), one_link, nothing),
        sc("a-cdn100-rtt250", 512 * MIB, 100.0, 250, cdn(100_000_000), one_link, nothing),
        sc("a-cdn30-rtt250", 256 * MIB, 30.0, 250, cdn(30_000_000), one_link, nothing),
        // The user's measured path: every connection capped well below the
        // line. The control.
        sc("a-user-rtt120", 200 * MIB, 10.5, 120, user, one_link, nothing),
        sc("a-short16-rtt120", 16 * MIB, 10.5, 120, user, one_link, nothing),
        sc("a-short4-cdn-rtt120", 4 * MIB, 100.0, 120, cdn(100_000_000), one_link, nothing),
        // Advanced E: short files, where the start is most of the download.
        sc("e-short2-rtt120", 2 * MIB, 10.5, 120, user, one_link, nothing),
        sc("e-short4-rtt120", 4 * MIB, 10.5, 120, user, one_link, nothing),
        sc("e-short8-rtt120", 8 * MIB, 10.5, 120, user, one_link, nothing),
        sc("e-short32-rtt120", 32 * MIB, 10.5, 120, user, one_link, nothing),
        sc("e-short16-cdn-rtt120", 16 * MIB, 100.0, 120, cdn(100_000_000), one_link, nothing),
        sc("e-128-rtt120", 128 * MIB, 10.5, 120, user, one_link, nothing),
        sc("e-128-cdn-rtt120", 128 * MIB, 100.0, 120, cdn(100_000_000), one_link, nothing),
        sc("e-short8-c429-rtt120", 8 * MIB, 12.0, 120, Path { line: 0, per_conn: 3 * MIB, ttfb: ms(50) }, one_link, |b| {
            b.max_concurrent = Some(4);
        }),
        sc("e-short8-c429x2-rtt120", 8 * MIB, 6.0, 120, Path { line: 0, per_conn: 3 * MIB, ttfb: ms(50) }, one_link, |b| {
            b.max_concurrent = Some(2);
        }),
        sc("e-short8-mw-rtt120", 8 * MIB, 21.0, 120, user, two_links, |b| {
            b.origin_capacity_bps = None;
            b.link_capacity_by_source = vec![(ETH.parse().unwrap(), 10_500_000), (WIFI.parse().unwrap(), 10_500_000)];
        }),
        // Advanced F: origins with a behaviour worth remembering.
        sc("f-user64-rtt120", 64 * MIB, 10.5, 120, user, one_link, nothing),
        sc("f-contention-rtt120", 64 * MIB, 10.5, 120, Path { line: 10_500_000, per_conn: 1_400_000, ttfb: ms(100) }, one_link, |b| {
            b.contention = Some((6, 0.15));
        }),
        sc("f-c503-rtt120", 48 * MIB, 12.0, 120, Path { line: 0, per_conn: 3 * MIB, ttfb: ms(50) }, one_link, |b| {
            b.max_concurrent = Some(4);
            b.busy_status = 503;
            b.retry_after_secs = Some(1);
        }),
        sc("f-hc-rtt120", 400 * MIB, 64.0, 120, Path { line: 0, per_conn: 1_000_000, ttfb: ms(100) }, one_link, nothing),
        // An origin that takes four and asks for 5 s when refused.
        sc("f-c429-ra5-rtt120", 48 * MIB, 12.0, 120, Path { line: 0, per_conn: 3 * MIB, ttfb: ms(50) }, one_link, |b| {
            b.max_concurrent = Some(4);
            b.retry_after_secs = Some(5);
        }),
        sc("f-short8-c429-ra5-rtt120", 8 * MIB, 12.0, 120, Path { line: 0, per_conn: 3 * MIB, ttfb: ms(50) }, one_link, |b| {
            b.max_concurrent = Some(4);
            b.retry_after_secs = Some(5);
        }),
        // 429 (Retry-After: 1) above four concurrent, 3 MiB/s each.
        sc("a-c429-rtt120", 48 * MIB, 12.0, 120, Path { line: 0, per_conn: 3 * MIB, ttfb: ms(50) }, one_link, |b| {
            b.max_concurrent = Some(4);
        }),
        // Two links, 30 MB/s each, nothing shared.
        sc("a-mw30-rtt250", 300 * MIB, 60.0, 250, cdn(0), two_links, |b| {
            b.link_capacity_by_source = vec![(ETH.parse().unwrap(), 30_000_000), (WIFI.parse().unwrap(), 30_000_000)];
        }),
        // No round trip and no caps: as fast as this machine goes. Where the
        // engine's own costs (CPU, disk) show.
        sc("c-loopback-1g", 1024 * MIB, 0.0, 0, Path { line: 0, per_conn: 0, ttfb: Duration::ZERO }, one_link, nothing),
        sc("c-line200-1g", 1024 * MIB, 200.0, 0, Path { line: 200_000_000, per_conn: 0, ttfb: Duration::ZERO }, one_link, nothing),
        // A large download, where the file's own size is a cost.
        big("c-loopback-4g", 4096 * MIB, 0.0, 0),
        big("c-line100-4g", 4096 * MIB, 100.0, 100_000_000),
    ]
}

#[derive(Clone)]
struct Arm {
    name: String,
    /// `None`: plain HTTP. Otherwise the protocols the origin agrees to.
    alpn: Option<Vec<Vec<u8>>>,
    env: Vec<(String, String)>,
}

/// `AB_ARMS`: `h1`, `h2`, `plain`, or `<base>+VAR=value[+VAR=value]` for an
/// experiment build's variables, named as written.
fn arms() -> Vec<Arm> {
    let want = std::env::var("AB_ARMS").unwrap_or_else(|_| "h1,h2".into());
    want.split(',')
        .map(|w| {
            let mut parts = w.trim().split('+');
            let base = parts.next().unwrap();
            let alpn = match base {
                "h1" => Some(vec![b"http/1.1".to_vec()]),
                "h2" => Some(vec![b"h2".to_vec(), b"http/1.1".to_vec()]),
                "plain" => None,
                other => panic!("unknown arm {other}"),
            };
            let env = parts
                .map(|kv| {
                    let (k, v) = kv.split_once('=').expect("VAR=value");
                    (k.to_string(), v.to_string())
                })
                .collect();
            Arm { name: w.trim().to_string(), alpn, env }
        })
        .collect()
}

#[derive(Clone, Copy, Default)]
struct Sample {
    at: Duration,
    committed: u64,
    target: usize,
    active: usize,
    sockets: u64,
    /// The longest single write since the previous sample, microseconds.
    worst_write_us: u64,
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

/// The process's working set, bytes.
#[cfg(windows)]
fn working_set() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a zeroed plain-data struct, sized and `cb` set as the API
    // requires, filled for the current process's pseudo-handle.
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        pmc.cb = size;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, size) == 0 {
            return 0;
        }
        pmc.WorkingSetSize as u64
    }
}

#[cfg(not(windows))]
fn working_set() -> u64 {
    0
}

/// The origin and the relay run here, on threads of their own, so that what
/// the engine costs can be told apart from what serving it costs.
struct ServerSide {
    rt: tokio::runtime::Runtime,
    #[cfg(windows)]
    threads: Arc<Mutex<Vec<usize>>>,
}

fn server_side() -> &'static ServerSide {
    static SIDE: std::sync::OnceLock<ServerSide> = std::sync::OnceLock::new();
    SIDE.get_or_init(|| {
        #[cfg(windows)]
        let threads: Arc<Mutex<Vec<usize>>> = Arc::default();
        let mut b = tokio::runtime::Builder::new_multi_thread();
        b.worker_threads(4).thread_name("ab-server").enable_all();
        #[cfg(windows)]
        {
            let t = threads.clone();
            b.on_thread_start(move || {
                use windows_sys::Win32::System::Threading::{GetCurrentThreadId, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
                // SAFETY: opening this thread's own id for a query; the
                // handle is kept for the life of the process.
                let h = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, GetCurrentThreadId()) };
                if !h.is_null() {
                    t.lock().unwrap().push(h as usize);
                }
            });
        }
        ServerSide {
            rt: b.build().unwrap(),
            #[cfg(windows)]
            threads,
        }
    })
}

/// CPU time of every thread the server side has had, seconds.
#[cfg(windows)]
fn server_cpu_seconds() -> f64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetThreadTimes;
    let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let mut sum = 0.0;
    for &h in server_side().threads.lock().unwrap().iter() {
        let (mut c, mut e, mut k, mut u) = (z, z, z, z);
        // SAFETY: a thread handle opened with query rights and never closed.
        if unsafe { GetThreadTimes(h as _, &mut c, &mut e, &mut k, &mut u) } != 0 {
            sum += t(k) + t(u);
        }
    }
    sum
}

#[cfg(not(windows))]
fn server_cpu_seconds() -> f64 {
    f64::NAN
}

#[cfg(feature = "test-trust-roots")]
fn trust_for_test(ca: Vec<u8>) {
    voltget_core::net::tls::test_roots::add_der(ca);
}

#[cfg(not(feature = "test-trust-roots"))]
fn trust_for_test(_: Vec<u8>) {
    panic!("TLS arms need --features test-trust-roots");
}

struct Run {
    samples: Vec<Sample>,
    elapsed: Duration,
    prepare: Duration,
    summary: DownloadSummary,
    cpu: f64,
    /// Of `cpu`, the origin's and the relay's.
    server_cpu: f64,
    /// The origin's first body byte after the transfer started (the probe's
    /// came before).
    ttfb: Option<Duration>,
    h2: u64,
    ws_base: u64,
    ws_peak: u64,
    disk: voltget_core::disk::DiskTiming,
    worst_write_us: u64,
    disk_pressure_samples: usize,
    hints: String,
}

async fn run(tag: &str, sc: &Scenario, arm: &Arm) -> Run {
    let mut b = match sc.generated {
        true => Behaviour { virtual_len: Some(sc.size), ..Behaviour::serving(bytes::Bytes::new()) },
        false => Behaviour::serving(Behaviour::pseudo_random(sc.size as usize)),
    };
    sc.path.shape(&mut b, sc.rtt);
    (sc.extra)(&mut b);
    let server = &server_side().rt;
    let origin = match arm.alpn.clone() {
        Some(protocols) => {
            let (o, ca) = server.spawn(TestOrigin::start_tls_offering(b, protocols)).await.unwrap().unwrap();
            trust_for_test(ca);
            o
        }
        None => server.spawn(TestOrigin::start(b)).await.unwrap().unwrap(),
    };
    let proxy = match sc.rtt.is_zero() {
        true => None,
        false => Some(server.spawn(LatencyProxy::start(origin.addr(), sc.rtt, TCP_WINDOW)).await.unwrap().unwrap()),
    };
    let url = match &proxy {
        Some(p) => origin.file_url().replace(&format!(":{}/", origin.addr().port()), &format!(":{}/", p.port())),
        None => origin.file_url(),
    };
    for (k, v) in &arm.env {
        std::env::set_var(k, v);
    }
    let out = TempFile(std::env::temp_dir().join(format!("voltget-ab-{tag}-{}.bin", std::process::id())));
    let mut cfg = SessionConfig { boost: BoostMode::Auto, telemetry_interval: ms(250), ..SessionConfig::default() };
    // Advanced F: an earlier download from this origin, and what the app
    // would remember of it (`perf_history::record`): a start level when two
    // levels were judged, and the level the origin refused above.
    let mut hints = String::new();
    if arm.env.iter().any(|(k, _)| k == "AB_LEARN") {
        let prime = TempFile(std::env::temp_dir().join(format!("voltget-ab-{tag}-prime-{}.bin", std::process::id())));
        let req = DownloadRequest::new(url.clone(), &prime.0).unwrap();
        let first = DownloadSession::prepare(req, cfg.clone(), (sc.links)()).await.unwrap().run(|_| {}).await.unwrap();
        let ceilings = arm.env.iter().any(|(k, _)| k == "AB_CEILING");
        for (id, l) in &first.boost.learned {
            if l.levels_judged >= 2 && l.best_bps > 0.0 {
                cfg.start_hints.insert(*id, l.connections);
                hints.push_str(&format!("{}:{}/{} ", id.if_index, l.connections, l.levels_judged));
            }
            if let Some(r) = l.refused_above.filter(|_| ceilings) {
                cfg.start_ceilings.insert(*id, r);
                hints.push_str(&format!("{}:ceiling{} ", id.if_index, r));
            }
        }
    }
    let req = DownloadRequest::new(url, &out.0).unwrap();
    let ws_base = working_set();
    let prepared = Instant::now();
    let session = DownloadSession::prepare(req, cfg, (sc.links)()).await.unwrap();
    let prepare = prepared.elapsed();
    let snaps: Arc<Mutex<Vec<Sample>>> = Arc::default();
    let peaks: Arc<Mutex<(u64, u64, usize, voltget_core::disk::DiskTiming)>> = Arc::default();
    let (sink, peak_sink) = (snaps.clone(), peaks.clone());
    let (cpu0, server0) = (cpu_seconds(), server_cpu_seconds());
    let start = Instant::now();
    let summary = session
        .run(move |s| {
            sink.lock().unwrap().push(Sample {
                at: start.elapsed(),
                committed: s.committed_bytes,
                target: s.boost.target_connections,
                active: s.boost.active_connections,
                sockets: s.boost.transport.open,
                worst_write_us: s.boost.disk.worst_write_micros,
            });
            let mut p = peak_sink.lock().unwrap();
            p.0 = p.0.max(working_set());
            p.1 = p.1.max(s.boost.disk.worst_write_micros);
            if !matches!(s.boost.disk_pressure, voltget_core::scheduler::boost::DiskPressure::Normal) {
                p.2 += 1;
            }
            p.3 = s.boost.disk;
        })
        .await
        .expect("download completes");
    let elapsed = start.elapsed();
    let cpu = cpu_seconds() - cpu0;
    let server_cpu = server_cpu_seconds() - server0;
    for (k, _) in &arm.env {
        std::env::remove_var(k);
    }
    match sc.generated {
        true => assert_generated(&out.0, sc.size),
        false => assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "exact file"),
    }
    let mut samples = vec![Sample::default()];
    samples.extend(snaps.lock().unwrap().iter().copied());
    let last = *samples.last().unwrap();
    samples.push(Sample { at: elapsed, committed: sc.size, ..last });
    let ttfb = origin
        .stats()
        .spans()
        .iter()
        .filter_map(|s| s.first_byte.filter(|t| *t >= start))
        .min()
        .map(|t| t - start);
    let h2 = origin.stats().h2_connections.load(std::sync::atomic::Ordering::Relaxed);
    let (ws_peak, worst_write_us, disk_pressure_samples, disk) = *peaks.lock().unwrap();
    Run {
        samples,
        elapsed,
        prepare,
        summary,
        cpu,
        server_cpu,
        ttfb,
        h2,
        ws_base,
        ws_peak,
        disk,
        worst_write_us,
        disk_pressure_samples,
        hints,
    }
}

/// The file is exactly the origin's generated bytes, read in pieces.
fn assert_generated(path: &std::path::Path, size: u64) {
    use std::io::Read;
    let mut f = std::fs::File::open(path).unwrap();
    assert_eq!(f.metadata().unwrap().len(), size, "file length");
    let mut buf = vec![0u8; 8 * MIB as usize];
    let mut at = 0u64;
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        for (i, b) in buf[..n].iter().enumerate() {
            assert_eq!(*b, voltget_testserver::virtual_byte(at + i as u64), "byte {}", at + i as u64);
        }
        at += n as u64;
    }
    assert_eq!(at, size, "bytes read");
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

fn report(scen: &str, arm: &str, trial: usize, sc: &Scenario, r: &Run) -> String {
    let s = &r.samples;
    let size = sc.size as f64;
    let mut kv: Vec<(String, String)> = Vec::new();
    let mut put = |k: &str, v: String| kv.push((k.into(), v));
    put("scen", scen.into());
    put("arm", arm.into());
    put("trial", trial.to_string());
    put("wait", format!("{:.3}", (r.prepare + r.elapsed).as_secs_f64()));
    put("prepare_s", format!("{:.3}", r.prepare.as_secs_f64()));
    put("completion", format!("{:.3}", r.elapsed.as_secs_f64()));
    put("avg", format!("{:.2}", size / MB / r.elapsed.as_secs_f64()));
    put("ttfb", r.ttfb.map_or("-".into(), |t| format!("{:.3}", t.as_secs_f64())));
    for secs in [1u64, 2, 5, 10] {
        put(&format!("first{secs}"), format!("{:.2}", committed_at(s, Duration::from_secs(secs)) / MB));
    }
    // Share of the file committed: T90/T95.
    for (name, share) in [("done90", 0.90), ("done95", 0.95)] {
        let t = s.iter().find(|x| x.committed as f64 >= share * size).map_or(r.elapsed, |x| x.at);
        put(name, format!("{:.2}", t.as_secs_f64()));
    }
    // Time to 90 % of the ceiling: the 1 s trailing rate crossing it.
    let w = Duration::from_secs(1);
    if sc.ceiling > 0.0 {
        let t = s
            .iter()
            .filter(|p| p.at >= w)
            .find(|p| (p.committed as f64 - committed_at(s, p.at - w)) / w.as_secs_f64() / MB >= 0.9 * sc.ceiling)
            .map_or("-".into(), |p| format!("{:.2}", p.at.as_secs_f64()));
        put("rate90", t);
    }
    let boost = &r.summary.boost;
    put("peak_active", s.iter().map(|x| x.active).max().unwrap_or(0).to_string());
    put("peak_target", s.iter().map(|x| x.target).max().unwrap_or(0).to_string());
    let (mut act_s, mut body_s) = (0.0, 0.0);
    for w2 in s.windows(2) {
        let dt = (w2[1].at - w2[0].at).as_secs_f64();
        act_s += w2[1].active as f64 * dt;
        body_s += dt;
    }
    put("mean_active", format!("{:.2}", if body_s > 0.0 { act_s / body_s } else { 0.0 }));
    put("peak_sockets", s.iter().map(|x| x.sockets).max().unwrap_or(0).to_string());
    put("sockets", boost.connections_opened.to_string());
    put("requests", boost.requests.to_string());
    put("errors", boost.errors.to_string());
    // What the wire carried beyond the useful bytes: read twice past a split
    // seam, and estimated in flight when a response was cut.
    put("redundant_mb", format!("{:.3}", boost.wire.redundant_bytes as f64 / MB));
    put("abandoned_mb", format!("{:.3}", boost.wire.abandoned_estimate_bytes as f64 / MB));
    put("splits", (boost.wire.lease_splits + boost.wire.tail_steals).to_string());
    put("h2", r.h2.to_string());
    put("throttle_events", boost.throttle_events.to_string());
    put("hint", if r.hints.is_empty() { "-".into() } else { r.hints.trim().replace(' ', ",") });
    put("learned", boost.learned.values().map(|l| format!("{}/{}", l.connections, l.levels_judged)).collect::<Vec<_>>().join(","));
    put("cpu_s", format!("{:.3}", r.cpu));
    put("cpu_server_s", format!("{:.3}", r.server_cpu));
    // The engine's own: everything but the origin and the relay.
    put("cpu_engine_s", format!("{:.3}", r.cpu - r.server_cpu));
    put("cpu_engine_per_gb", format!("{:.3}", (r.cpu - r.server_cpu) / (size / 1e9)));
    put("ws_peak_mib", format!("{:.1}", r.ws_peak as f64 / MIB as f64));
    put("ws_growth_mib", format!("{:.1}", r.ws_peak.saturating_sub(r.ws_base) as f64 / MIB as f64));
    put("disk_writes", r.disk.writes.to_string());
    put("disk_write_ms", format!("{:.1}", r.disk.write_micros as f64 / 1e3));
    put("disk_worst_ms", format!("{:.1}", r.worst_write_us as f64 / 1e3));
    put("disk_syncs", r.disk.syncs.to_string());
    put("disk_sync_ms", format!("{:.1}", r.disk.sync_micros as f64 / 1e3));
    put("pressure_samples", r.disk_pressure_samples.to_string());
    // Writes that held the writer 50 ms or more: when, and the longest.
    put(
        "stalls",
        s.iter()
            .filter(|x| x.worst_write_us >= 50_000)
            .map(|x| format!("{:.2}:{}", x.at.as_secs_f64(), x.worst_write_us / 1000))
            .collect::<Vec<_>>()
            .join("|"),
    );
    put("ckpt_busy_ms", format!("{:.1}", r.summary.checkpoints.busy_micros as f64 / 1e3));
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
async fn advanced_benchmark() {
    let filter = std::env::var("AB_SCEN").unwrap_or_else(|_| "a-cdn100-rtt250".into());
    let trials: usize = std::env::var("AB_TRIALS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let first: usize = std::env::var("AB_FIRST_TRIAL").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let arms = arms();
    let want: Vec<&str> = filter.split(',').map(str::trim).collect();
    for sc in scenarios().into_iter().filter(|s| want.contains(&s.tag)) {
        for trial in first..first + trials {
            for k in 0..arms.len() {
                let arm = &arms[(k + trial) % arms.len()];
                let r = run(&format!("{}-{trial}-{k}", sc.tag), &sc, arm).await;
                println!("{}", report(sc.tag, &arm.name, trial, &sc, &r));
                if std::env::var_os("AB_DECISIONS").is_some() {
                    for d in &r.summary.boost.decisions {
                        println!("  D {:>6.2} s {:?} {} -> {} {:?} mean {:?}", d.at.as_secs_f64(), d.state, d.from, d.to, d.why, d.mean_bps.map(|b| (b / 1e5).round() / 10.0));
                    }
                }
            }
        }
    }
}

// ── several downloads at once (Advanced G) ─────────────────────────────────
//
// `AG_N` downloads of the scenario's file start together, as the app's queue
// would start them, sharing one origin, one line and the app's connection
// permits. One `CRUN` line per batch.

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "diagnostic: run with --release -- --ignored --nocapture --test-threads=1"]
async fn advanced_concurrent() {
    use voltget_core::scheduler::boost::ConnectionLimits;
    use voltget_core::session::ConnectionPermits;
    let filter = std::env::var("AB_SCEN").unwrap_or_else(|_| "a-user-rtt120".into());
    let trials: usize = std::env::var("AB_TRIALS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let first: usize = std::env::var("AB_FIRST_TRIAL").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let n: usize = std::env::var("AG_N").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
    let arms = arms();
    let want: Vec<&str> = filter.split(',').map(str::trim).collect();
    for sc in scenarios().into_iter().filter(|s| want.contains(&s.tag)) {
        for trial in first..first + trials {
            for k in 0..arms.len() {
                let arm = &arms[(k + trial) % arms.len()];
                let mut b = Behaviour::serving(Behaviour::pseudo_random(sc.size as usize));
                sc.path.shape(&mut b, sc.rtt);
                (sc.extra)(&mut b);
                let server = &server_side().rt;
                let origin = match arm.alpn.clone() {
                    Some(protocols) => {
                        let (o, ca) = server.spawn(TestOrigin::start_tls_offering(b, protocols)).await.unwrap().unwrap();
                        trust_for_test(ca);
                        o
                    }
                    None => server.spawn(TestOrigin::start(b)).await.unwrap().unwrap(),
                };
                let proxy = match sc.rtt.is_zero() {
                    true => None,
                    false => Some(server.spawn(LatencyProxy::start(origin.addr(), sc.rtt, TCP_WINDOW)).await.unwrap().unwrap()),
                };
                let url = match &proxy {
                    Some(p) => origin.file_url().replace(&format!(":{}/", origin.addr().port()), &format!(":{}/", p.port())),
                    None => origin.file_url(),
                };
                for (k, v) in &arm.env {
                    std::env::set_var(k, v);
                }
                // The app's budget: one set of permits for every download.
                let permits = ConnectionPermits::new(ConnectionLimits::default());
                let outs: Vec<TempFile> = (0..n)
                    .map(|i| TempFile(std::env::temp_dir().join(format!("voltget-ag-{}-{trial}-{k}-{i}-{}.bin", sc.tag, std::process::id()))))
                    .collect();
                let (cpu0, server0) = (cpu_seconds(), server_cpu_seconds());
                let start = Instant::now();
                let active: Arc<Vec<std::sync::atomic::AtomicUsize>> =
                    Arc::new((0..n).map(|_| std::sync::atomic::AtomicUsize::new(0)).collect());
                let peak_total = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let mut jobs = Vec::new();
                for (i, out) in outs.iter().enumerate() {
                    let cfg = SessionConfig {
                        boost: BoostMode::Auto,
                        telemetry_interval: ms(250),
                        permits: permits.clone(),
                        ..SessionConfig::default()
                    };
                    let req = DownloadRequest::new(url.clone(), &out.0).unwrap();
                    let links = (sc.links)();
                    let (active, peak_total) = (active.clone(), peak_total.clone());
                    jobs.push(tokio::spawn(async move {
                        let session = DownloadSession::prepare(req, cfg, links).await.unwrap();
                        let summary = session
                            .run(move |s| {
                                active[i].store(s.boost.active_connections, std::sync::atomic::Ordering::Relaxed);
                                let total: usize = active.iter().map(|a| a.load(std::sync::atomic::Ordering::Relaxed)).sum();
                                peak_total.fetch_max(total, std::sync::atomic::Ordering::Relaxed);
                            })
                            .await
                            .expect("download completes");
                        (start.elapsed(), summary)
                    }));
                }
                let mut done = Vec::new();
                for j in jobs {
                    done.push(j.await.unwrap());
                }
                let all = start.elapsed();
                let cpu = cpu_seconds() - cpu0;
                let server_cpu = server_cpu_seconds() - server0;
                for (k, _) in &arm.env {
                    std::env::remove_var(k);
                }
                for out in &outs {
                    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "exact file");
                }
                let times: Vec<f64> = done.iter().map(|(t, _)| t.as_secs_f64()).collect();
                let first_done = times.iter().copied().fold(f64::INFINITY, f64::min);
                let stats = origin.stats();
                let sum = |f: &dyn Fn(&DownloadSummary) -> u64| done.iter().map(|(_, s)| f(s)).sum::<u64>();
                println!(
                    "CRUN scen={} arm={} trial={trial} n={n} all={:.3} first_done={:.3} spread={:.3} agg={:.2} peak_conns={} peak_flowing={} sockets={} requests={} errors={} throttle_events={} busy_answers={} permit_waits={} cpu_engine_s={:.3} times={} learned={}",
                    sc.tag,
                    arm.name,
                    all.as_secs_f64(),
                    first_done,
                    all.as_secs_f64() - first_done,
                    n as f64 * sc.size as f64 / MB / all.as_secs_f64(),
                    peak_total.load(std::sync::atomic::Ordering::Relaxed),
                    stats.peak_flowing(),
                    sum(&|s| s.boost.connections_opened),
                    sum(&|s| s.boost.requests),
                    sum(&|s| s.boost.errors),
                    sum(&|s| s.boost.throttle_events),
                    stats.throttled_responses.load(std::sync::atomic::Ordering::Relaxed),
                    sum(&|s| s.boost.permit_waits),
                    cpu - server_cpu,
                    times.iter().map(|t| format!("{t:.2}")).collect::<Vec<_>>().join("|"),
                    // What each download would hand the next one from this
                    // origin as its start: polluted if starved of permits.
                    done.iter()
                        .map(|(_, s)| s.boost.learned.values().map(|l| l.connections.to_string()).collect::<Vec<_>>().join("+"))
                        .collect::<Vec<_>>()
                        .join("|"),
                );
            }
        }
    }
}
