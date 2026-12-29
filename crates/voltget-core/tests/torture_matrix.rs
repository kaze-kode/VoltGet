// SPDX-License-Identifier: AGPL-3.0-only
//! Torture matrix (MP3 Phase N: N-MX-01, N-MX-02, N-RES-08, N-END-01).
//! Diagnostics, every one `#[ignore]`d.
//!
//! Downloads start together as the app's queue starts them: one origin, the
//! app's one set of connection permits and its origin coordinator, each
//! download its own `DownloadSession`. The origin serves a `virtual_len`
//! resource (bytes computed from their offset), so the harness holds no file
//! in memory and every finished file is checked byte by byte against
//! [`virtual_byte`] (stronger than comparing digests).
//!
//! Factors: HTTP `h1` (plain), `h1tls`, `h2`, `h3` (warm: the offer is known);
//! network `single` (127.0.0.1 at the whole line) or `multi` (127.0.0.1 and
//! 127.0.0.2, half the line each, so the ideal is the same); size `tiny`
//! 256 KiB, `short` 4 MiB, `medium` 64 MiB, `large` 1 GiB, `vlarge` 5 GiB +
//! 3 MiB + 123 (offsets past 4 GiB); 1, 2, 4, 8 or 16 downloads at once. The
//! plan is an all-pairs covering set built greedily (deterministic), plus the
//! N-MX-02 corners; it is printed as `PLAN` lines first.
//!
//! Per cell and trial one `CELL {json}` line: completion, exactness, wall
//! time against a timeout of 3 × ideal (ideal = bytes / line + a setup
//! allowance per batch), errors, refusals, peak connections and sockets,
//! CPU-s (the process's, the in-process origin included), peak private bytes
//! against `base + 16 MiB × peak connections` (HTTP/2's window per
//! connection; the in-process origin's buffers count too, and for HTTP/3
//! its 32 MiB send window per connection is not in the bound), bytes written by the process over file bytes (write
//! amplification, N-RES-06), Jain's index while all run, finish spread. A
//! failure is recorded and the run goes on; the test fails at the end if any
//! cell did.
//!
//! ```text
//! VOLTGET_TM_DIR=D:/tm cargo test --release -p voltget-core --features test-trust-roots --test torture_matrix -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Knobs: `VOLTGET_TM_CELLS` (comma list; a cell runs when its id contains
//! one), `VOLTGET_TM_TRIALS` (3), `VOLTGET_TM_SMOKE=1` (every size 256 KiB;
//! the long tests shrink to seconds), `VOLTGET_TM_DIR` (where files go;
//! a cell that does not fit with 2 GiB to spare is skipped and says so),
//! `VOLTGET_TM_MAX_BATCH_GIB` (24: a larger batch runs fewer downloads at
//! once, said in its `PLAN` line), `VOLTGET_TM_LINE_MBPS` (200), `VOLTGET_TM_SETUP_S` (1.0),
//! `VOLTGET_TM_END_GIB` (50), `VOLTGET_TM_END_MBPS` (100), `VOLTGET_TM_END_ARMS`
//! (`h2,h3`), `VOLTGET_TM_RES8_GIB` (16), `VOLTGET_TM_RES8_N` (8).
#![cfg(all(windows, feature = "test-trust-roots"))]

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::{BoostMode, ConnectionLimits};
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_testserver::{virtual_byte, Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;
const MB: f64 = 1_000_000.0;
/// The engine's HTTP/2 stream and connection window (`net::client`).
const H2_WINDOW: u64 = 16 * MIB;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Proto {
    H1,
    H1Tls,
    H2,
    H3,
}
const PROTOS: [Proto; 4] = [Proto::H1, Proto::H1Tls, Proto::H2, Proto::H3];
const NETS: [bool; 2] = [false, true];
const SIZES: [(&str, u64); 5] = [
    ("tiny", 256 * KIB),
    ("short", 4 * MIB),
    ("medium", 64 * MIB),
    ("large", GIB),
    ("vlarge", 5 * GIB + 3 * MIB + 123),
];
const CONC: [usize; 5] = [1, 2, 4, 8, 16];

impl Proto {
    fn name(self) -> &'static str {
        match self {
            Proto::H1 => "h1",
            Proto::H1Tls => "h1tls",
            Proto::H2 => "h2",
            Proto::H3 => "h3",
        }
    }
    fn parse(s: &str) -> Proto {
        *PROTOS.iter().find(|p| p.name() == s).unwrap_or_else(|| panic!("unknown protocol {s}"))
    }
}

#[derive(Clone)]
struct Cell {
    proto: Proto,
    multi: bool,
    size_name: &'static str,
    size: u64,
    n: usize,
    corner: bool,
    /// The concurrency the covering set chose, when the batch cap lowered it.
    planned: Option<usize>,
}

impl Cell {
    fn id(&self) -> String {
        format!("{}-{}-{}-x{}", self.proto.name(), if self.multi { "multi" } else { "single" }, self.size_name, self.n)
    }
}

/// Every pair of factor levels in at least one cell: greedily the cell that
/// covers most pairs not yet covered, the first such in factor order.
fn covering_set() -> Vec<[usize; 4]> {
    let levels = [PROTOS.len(), NETS.len(), SIZES.len(), CONC.len()];
    let mut all = Vec::new();
    for a in 0..levels[0] {
        for b in 0..levels[1] {
            for c in 0..levels[2] {
                for d in 0..levels[3] {
                    all.push([a, b, c, d]);
                }
            }
        }
    }
    let pairs = |c: &[usize; 4]| {
        let mut v = Vec::new();
        for i in 0..4 {
            for j in i + 1..4 {
                v.push((i, c[i], j, c[j]));
            }
        }
        v
    };
    let mut uncovered: HashSet<(usize, usize, usize, usize)> = all.iter().flat_map(pairs).collect();
    let mut chosen = Vec::new();
    while !uncovered.is_empty() {
        let mut best = (0, all[0]);
        for c in &all {
            let gain = pairs(c).iter().filter(|p| uncovered.contains(p)).count();
            if gain > best.0 {
                best = (gain, *c);
            }
        }
        for p in pairs(&best.1) {
            uncovered.remove(&p);
        }
        chosen.push(best.1);
    }
    chosen
}

fn plan() -> Vec<Cell> {
    let cell = |[p, m, s, n]: [usize; 4], corner| Cell {
        proto: PROTOS[p],
        multi: NETS[m],
        size_name: SIZES[s].0,
        size: SIZES[s].1,
        n: CONC[n],
        corner,
        planned: None,
    };
    let mut cells: Vec<Cell> = covering_set().into_iter().map(|c| cell(c, false)).collect();
    // N-MX-02: very large × 16 × H2 × Multi-WAN; tiny × 16 × H3 × Single.
    for corner in [[2, 1, 4, 4], [3, 0, 0, 4]] {
        let c = cell(corner, true);
        match cells.iter_mut().find(|x| x.id() == c.id()) {
            Some(x) => x.corner = true,
            None => cells.push(c),
        }
    }
    cells
}

fn env<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn smoke() -> bool {
    std::env::var("VOLTGET_TM_SMOKE").as_deref() == Ok("1")
}

fn iface(index: u32, name: &str, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(index),
        ipv6_if_index: index,
        name: name.into(),
        description: format!("synthetic test adapter on {ip}"),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec![ip.parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(10_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

fn links(multi: bool) -> Vec<Arc<NetInterface>> {
    match multi {
        false => vec![iface(9701, "LinkA", "127.0.0.1")],
        true => vec![iface(9701, "LinkA", "127.0.0.1"), iface(9702, "LinkB", "127.0.0.2")],
    }
}

fn alias_available() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

fn cpu_seconds() -> f64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (z, z, z, z);
    // SAFETY: the current process's pseudo-handle and four valid out-pointers.
    if unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) } == 0 {
        return f64::NAN;
    }
    let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
    t(k) + t(u)
}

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

/// Bytes this process has written through I/O calls (`WriteTransferCount`):
/// files, and whatever else Windows counts as a write.
fn bytes_written() -> u64 {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS};
    // SAFETY: a zeroed plain-data out-struct for the current process.
    unsafe {
        let mut c: IO_COUNTERS = std::mem::zeroed();
        if GetProcessIoCounters(GetCurrentProcess(), &mut c) == 0 {
            return 0;
        }
        c.WriteTransferCount
    }
}

fn free_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut avail = 0u64;
    // SAFETY: a NUL-terminated path and one out-pointer; the others may be null.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(avail)
}

fn work_dir() -> PathBuf {
    let base = std::env::var_os("VOLTGET_TM_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("voltget-tm-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct TempFile(PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The file is exactly the origin's generated bytes. `Err` names the first
/// difference.
fn verify(path: &Path, size: u64) -> Result<(), String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("open: {e}"))?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    if len != size {
        return Err(format!("length {len}, expected {size}"));
    }
    let mut buf = vec![0u8; 8 * MIB as usize];
    let mut at = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            break;
        }
        if let Some(i) = buf[..n].iter().enumerate().position(|(i, b)| *b != virtual_byte(at + i as u64)) {
            return Err(format!("byte {} differs", at + i as u64));
        }
        at += n as u64;
    }
    if at != size {
        return Err(format!("read {at} bytes, expected {size}"));
    }
    Ok(())
}

async fn start_origin(proto: Proto, b: Behaviour) -> TestOrigin {
    let tls = |o: (TestOrigin, Vec<u8>)| {
        voltget_core::net::tls::test_roots::add_der(o.1);
        o.0
    };
    match proto {
        Proto::H1 => TestOrigin::start(b).await.unwrap(),
        Proto::H1Tls => tls(TestOrigin::start_tls_offering(b, vec![b"http/1.1".to_vec()]).await.unwrap()),
        Proto::H2 => tls(TestOrigin::start_tls(b).await.unwrap()),
        Proto::H3 => tls(TestOrigin::start_tls_h3(b).await.unwrap()),
    }
}

/// A `virtual_len` origin behind a line of `line` bytes/s: all of it on
/// 127.0.0.1, or half on each link.
fn line_behaviour(size: u64, line: u64, multi: bool) -> Behaviour {
    let mut b = Behaviour::serving(Vec::<u8>::new());
    b.virtual_len = Some(size);
    b.link_capacity_by_source = match multi {
        false => vec![("127.0.0.1".parse().unwrap(), line)],
        true => vec![("127.0.0.1".parse().unwrap(), line / 2), ("127.0.0.2".parse().unwrap(), line / 2)],
    };
    b.live_link_capacity = true;
    b
}

fn session_cfg(proto: Proto, permits: &ConnectionPermits, coordinator: &Arc<voltget_core::scheduler::coordinator::OriginCoordinator>) -> SessionConfig {
    let mut cfg = SessionConfig {
        boost: BoostMode::Auto,
        telemetry_interval: Duration::from_millis(250),
        permits: permits.clone(),
        coordinator: Some(coordinator.clone()),
        ..SessionConfig::default()
    };
    cfg.client.http3 = proto == Proto::H3;
    cfg
}

/// HTTP/3 as a later download from the origin finds it: the offer known
/// from a small download first.
async fn warm_h3(origin: &TestOrigin, dir: &Path, multi: bool, size: u64) {
    voltget_core::net::quic::forget_all();
    origin.set(|b| b.virtual_len = Some(64 * KIB));
    let warm = TempFile(dir.join("warm.bin"));
    let req = DownloadRequest::new(origin.file_url(), &warm.0).unwrap();
    let mut cfg = SessionConfig::default();
    cfg.client.http3 = true;
    match DownloadSession::prepare(req, cfg, links(multi)).await {
        Ok(s) => {
            if let Err(e) = s.run(|_| {}).await {
                println!("NOTE h3 warm-up failed: {e:?}");
            }
        }
        Err(e) => println!("NOTE h3 warm-up failed: {e:?}"),
    }
    origin.set(|b| b.virtual_len = Some(size));
}

/// Per download: (seconds from the start, committed bytes) at each report.
type Trace = Vec<(f64, u64)>;

fn at(trace: &Trace, t: f64) -> u64 {
    trace.iter().rev().find(|(u, _)| *u <= t).map(|(_, c)| *c).unwrap_or(0)
}

/// What one batch measured; `fails` is empty when every download finished
/// exact within the timeout.
struct Batch {
    row: serde_json::Value,
    fails: Vec<String>,
    traces: Vec<Trace>,
    summaries: Vec<DownloadSummary>,
    memory: Vec<(f64, u64)>,
}

/// `cell.size` as asked; private bytes are recorded once a second.
async fn run_batch(cell: &Cell, trial: usize, line: u64, dir: &Path) -> Batch {
    let id = cell.id();
    let size = cell.size;
    let total = size * cell.n as u64;
    let setup: f64 = env("VOLTGET_TM_SETUP_S", 1.0);
    let ideal = total as f64 / line as f64 + setup;
    let timeout = Duration::from_secs_f64(3.0 * ideal);
    let skip = |why: String| Batch {
        row: serde_json::json!({ "cell": id, "trial": trial, "skipped": why }),
        fails: Vec::new(),
        traces: Vec::new(),
        summaries: Vec::new(),
        memory: Vec::new(),
    };
    if cell.multi && !alias_available() {
        return skip("127.0.0.2 is not available on this host".into());
    }
    if let Some(free) = free_bytes(dir) {
        if free < total + 2 * GIB {
            return skip(format!("needs {:.1} GiB in {}, {:.1} GiB free", (total + 2 * GIB) as f64 / GIB as f64, dir.display(), free as f64 / GIB as f64));
        }
    }

    let origin = start_origin(cell.proto, line_behaviour(size, line, cell.multi)).await;
    if cell.proto == Proto::H3 {
        warm_h3(&origin, dir, cell.multi, size).await;
    }
    let st = origin.shared_stats();
    let (req0, h3req0, refused0) = (
        st.total_requests.load(Ordering::Relaxed),
        st.h3_requests.load(Ordering::Relaxed),
        st.refused_responses.load(Ordering::Relaxed) + st.throttled_responses.load(Ordering::Relaxed),
    );
    // The app's one set of permits and its origin coordinator, shared by every download.
    let permits = ConnectionPermits::new(ConnectionLimits::default());
    let coordinator = voltget_core::scheduler::coordinator::OriginCoordinator::new(Default::default());

    let n = cell.n;
    let traces: Arc<Vec<Mutex<Trace>>> = Arc::new((0..n).map(|_| Mutex::new(Vec::new())).collect());
    let active: Arc<Vec<AtomicUsize>> = Arc::new((0..n).map(|_| AtomicUsize::new(0)).collect());
    let sockets: Arc<Vec<AtomicUsize>> = Arc::new((0..n).map(|_| AtomicUsize::new(0)).collect());
    let (peak_conns, peak_sockets) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let base_private = private_bytes();
    let peak_private = Arc::new(AtomicU64::new(base_private));
    let memory: Arc<Mutex<Vec<(f64, u64)>>> = Arc::default();
    let sampling = Arc::new(AtomicBool::new(true));
    let start = Instant::now();
    {
        let (peak_private, memory, sampling) = (peak_private.clone(), memory.clone(), sampling.clone());
        tokio::spawn(async move {
            let mut next = 0.0;
            while sampling.load(Ordering::Relaxed) {
                let p = private_bytes();
                peak_private.fetch_max(p, Ordering::Relaxed);
                if start.elapsed().as_secs_f64() >= next {
                    memory.lock().unwrap().push((start.elapsed().as_secs_f64(), p));
                    next += 1.0;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
    }
    let (cpu0, written0) = (cpu_seconds(), bytes_written());
    let outs: Vec<TempFile> = (0..n).map(|i| TempFile(dir.join(format!("{id}-{trial}-{i}.bin")))).collect();
    let mut jobs = Vec::new();
    for (i, out) in outs.iter().enumerate() {
        let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
        let cfg = session_cfg(cell.proto, &permits, &coordinator);
        let links = links(cell.multi);
        let (traces, active, sockets, peak_conns, peak_sockets) = (traces.clone(), active.clone(), sockets.clone(), peak_conns.clone(), peak_sockets.clone());
        jobs.push(tokio::spawn(async move {
            let session = DownloadSession::prepare(req, cfg, links).await.map_err(|e| format!("prepare: {e:?}"))?;
            let summary = session
                .run(move |s| {
                    traces[i].lock().unwrap().push((start.elapsed().as_secs_f64(), s.committed_bytes));
                    active[i].store(s.boost.active_connections, Ordering::Relaxed);
                    sockets[i].store(s.boost.transport.open as usize, Ordering::Relaxed);
                    peak_conns.fetch_max(active.iter().map(|a| a.load(Ordering::Relaxed)).sum(), Ordering::Relaxed);
                    peak_sockets.fetch_max(sockets.iter().map(|a| a.load(Ordering::Relaxed)).sum(), Ordering::Relaxed);
                })
                .await
                .map_err(|e| format!("run: {e:?}"))?;
            Ok::<_, String>((start.elapsed().as_secs_f64(), summary))
        }));
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut fails = Vec::new();
    let mut finish = Vec::new();
    let mut summaries = Vec::new();
    let mut done = vec![false; n];
    for (i, mut j) in jobs.into_iter().enumerate() {
        match tokio::time::timeout_at(deadline, &mut j).await {
            Ok(Ok(Ok((t, s)))) => {
                finish.push(t);
                summaries.push(s);
                done[i] = true;
            }
            Ok(Ok(Err(e))) => fails.push(format!("#{i} {e}")),
            Ok(Err(e)) => fails.push(format!("#{i} panicked: {e}")),
            Err(_) => {
                j.abort();
                fails.push(format!("#{i} not done within {:.1} s (3 × ideal)", timeout.as_secs_f64()));
            }
        }
    }
    let wall = start.elapsed().as_secs_f64();
    let cpu = cpu_seconds() - cpu0;
    let written = bytes_written() - written0;
    sampling.store(false, Ordering::Relaxed);

    // C1: every finished file byte-exact, checked in parallel.
    let checks: Vec<_> = outs
        .iter()
        .enumerate()
        .filter(|(i, _)| done[*i])
        .map(|(i, o)| {
            let p = o.0.clone();
            tokio::task::spawn_blocking(move || verify(&p, size).map_err(|e| format!("#{i} not exact: {e}")))
        })
        .collect();
    let mut exact = 0;
    for c in checks {
        match c.await.unwrap() {
            Ok(()) => exact += 1,
            Err(e) => fails.push(e),
        }
    }
    drop(outs);

    let traces: Vec<Trace> = traces.iter().map(|t| t.lock().unwrap().clone()).collect();
    let first_done = finish.iter().cloned().fold(f64::INFINITY, f64::min);
    let last_done = finish.iter().cloned().fold(0.0, f64::max);
    let first_byte = traces.iter().filter_map(|t| t.iter().find(|(_, c)| *c > 0).map(|(u, _)| *u)).fold(f64::INFINITY, f64::min);
    // Rates while every download runs (needs a report from each before the first finished).
    let jain = (finish.len() == n && first_done > first_byte).then(|| {
        let rates: Vec<f64> = traces.iter().map(|tr| (at(tr, first_done) - at(tr, first_byte)) as f64).collect();
        rates.iter().sum::<f64>().powi(2) / (n as f64 * rates.iter().map(|r| r * r).sum::<f64>())
    });
    let sum = |f: &dyn Fn(&DownloadSummary) -> u64| summaries.iter().map(f).sum::<u64>();
    let peak = peak_private.load(Ordering::Relaxed);
    let pc = peak_conns.load(Ordering::Relaxed).max(summaries.iter().map(|s| s.boost.peak_connections).max().unwrap_or(0));
    // A window per open connection, whether or not it is counted active.
    let bound = base_private + H2_WINDOW * pc.max(peak_sockets.load(Ordering::Relaxed)) as u64;
    let mib = |b: u64| (b as f64 / MIB as f64 * 10.0).round() / 10.0;
    let r3 = |x: f64| (x * 1000.0).round() / 1000.0;
    let row = serde_json::json!({
        "cell": id, "trial": trial, "corner": cell.corner,
        "proto": cell.proto.name(), "net": if cell.multi { "multi" } else { "single" },
        "size": size, "n": n,
        "completed": finish.len(), "exact": exact, "failed": fails.len(),
        "wall_s": r3(wall), "ideal_s": r3(ideal), "timeout_s": r3(timeout.as_secs_f64()), "wall_over_ideal": r3(wall / ideal),
        "mb_s": (total as f64 / MB / wall * 10.0).round() / 10.0, "line_mb_s": line as f64 / MB,
        "jain": jain.map(r3), "finish_spread_s": (finish.len() > 1).then(|| r3(last_done - first_done)),
        "errors": sum(&|s| s.boost.errors), "throttle_events": sum(&|s| s.boost.throttle_events),
        "refusals": st.refused_responses.load(Ordering::Relaxed) + st.throttled_responses.load(Ordering::Relaxed) - refused0,
        "requests": st.total_requests.load(Ordering::Relaxed) - req0,
        "h3_requests": st.h3_requests.load(Ordering::Relaxed) - h3req0,
        "peak_connections": pc, "peak_sockets": peak_sockets.load(Ordering::Relaxed),
        "connections_opened": sum(&|s| s.boost.connections_opened),
        "redundant_mib": mib(sum(&|s| s.boost.redundant_bytes)),
        "cpu_s": r3(cpu), "cpu_s_per_gib": r3(cpu / (total as f64 / GIB as f64)),
        "base_private_mib": mib(base_private), "peak_private_mib": mib(peak),
        "mem_bound_mib": mib(bound), "within_mem_bound": peak <= bound,
        "written_mib": mib(written), "write_amplification": r3(written as f64 / total as f64),
        "fails": fails,
    });
    let memory = memory.lock().unwrap().clone();
    Batch { row, fails, traces, summaries, memory }
}

fn wanted(id: &str) -> bool {
    match std::env::var("VOLTGET_TM_CELLS") {
        Ok(f) if !f.trim().is_empty() => f.split(',').map(str::trim).any(|w| id.contains(w)),
        _ => true,
    }
}

/// N-MX-01 / N-MX-02: the covering set and its corners, `VOLTGET_TM_TRIALS`
/// times over (trial by trial, so slow drift in the machine spreads over
/// every cell).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "torture matrix: run with --release --features test-trust-roots -- --ignored --nocapture --test-threads=1"]
async fn torture_matrix() {
    let trials: usize = env("VOLTGET_TM_TRIALS", 3);
    let line = (env("VOLTGET_TM_LINE_MBPS", 200.0) * MB) as u64;
    let mut all = plan();
    if smoke() {
        all.iter_mut().for_each(|c| c.size = c.size.min(256 * KIB));
    }
    // A batch over the cap keeps its protocol, network and size and runs
    // fewer downloads at once: the 5 GiB files still cross 4 GiB, and 16 at
    // once is proven on the sizes that fit. Sixteen 5 GiB files would be an
    // 86 GB batch, ~300 GB a trial, and on a hard disk a disk benchmark.
    let cap = (env("VOLTGET_TM_MAX_BATCH_GIB", 24.0) * GIB as f64) as u64;
    for c in all.iter_mut() {
        while c.n > 1 && c.size * c.n as u64 > cap {
            c.planned.get_or_insert(c.n);
            c.n /= 2;
        }
    }
    // Two cells resized into one run once (a corner stays a corner).
    let mut seen: Vec<String> = Vec::new();
    all.retain(|c| {
        let new = !seen.contains(&c.id());
        seen.push(c.id());
        new
    });
    let cells: Vec<&Cell> = all.iter().filter(|c| wanted(&c.id())).collect();
    println!("PLAN {} cells ({} corners), {trials} trials, line {} MB/s, smoke {}", all.len(), all.iter().filter(|c| c.corner).count(), line as f64 / MB, smoke());
    for c in &all {
        let bytes = c.size * c.n as u64;
        let resized = c.planned.map(|p| format!(" (resized from x{p}: batch cap)")).unwrap_or_default();
        println!("PLAN {}{}{resized} ideal {:.1} s{}", c.id(), if c.corner { " (corner)" } else { "" }, bytes as f64 / line as f64 + env("VOLTGET_TM_SETUP_S", 1.0), if wanted(&c.id()) { "" } else { " (filtered out)" });
    }
    let dir = work_dir();
    let mut failed = Vec::new();
    for trial in 1..=trials {
        for cell in &cells {
            let b = run_batch(cell, trial, line, &dir).await;
            println!("CELL {}", b.row);
            failed.extend(b.fails.iter().map(|f| format!("{} trial {trial}: {f}", cell.id())));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failed.is_empty(), "{} failures:\n{}", failed.len(), failed.join("\n"));
}

/// N-RES-08: very large downloads × 8 over HTTP/2 (16 MiB windows); peak
/// private bytes against `base + 16 MiB × peak connections`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "memory under load: run with --release --features test-trust-roots -- --ignored --nocapture --test-threads=1"]
async fn memory_under_load() {
    let size = if smoke() { 64 * MIB } else { env("VOLTGET_TM_RES8_GIB", 16) * GIB };
    let n = env("VOLTGET_TM_RES8_N", 8);
    let line = (env("VOLTGET_TM_LINE_MBPS", 200.0) * MB) as u64;
    let cell = Cell { proto: Proto::H2, multi: false, size_name: "res8", size, n, corner: false, planned: None };
    let dir = work_dir();
    let b = run_batch(&cell, 1, line, &dir).await;
    println!("RES8 {}", b.row);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(b.fails.is_empty(), "{:?}", b.fails);
    assert!(b.row["skipped"].is_null(), "skipped: {}", b.row["skipped"]);
}

/// N-END-01: one long download at a fixed line, HTTP/2 and HTTP/3: rate
/// steadiness (CV of per-second rates after the first seconds), Volt Boost
/// level changes and reversals, and the slope of private bytes sampled each
/// second.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "endurance: run with --release --features test-trust-roots -- --ignored --nocapture --test-threads=1"]
async fn long_single_download() {
    let quick = smoke();
    let size = if quick { 512 * MIB } else { env("VOLTGET_TM_END_GIB", 50) * GIB };
    let line = (env("VOLTGET_TM_END_MBPS", 100.0) * MB) as u64;
    let arms = std::env::var("VOLTGET_TM_END_ARMS").unwrap_or_else(|_| "h2,h3".into());
    let (skip_s, warm_s) = if quick { (1.0, 0.0) } else { (5.0, 30.0) };
    let dir = work_dir();
    let mut failed = Vec::new();
    for arm in arms.split(',').map(str::trim) {
        let cell = Cell { proto: Proto::parse(arm), multi: false, size_name: "end", size, n: 1, corner: false, planned: None };
        let b = run_batch(&cell, 1, line, &dir).await;
        let mut row = b.row;
        if let Some(trace) = b.traces.first() {
            let end = trace.last().map_or(0.0, |(t, _)| *t);
            let rates: Vec<f64> = (skip_s as usize..(end - 1.0).max(0.0) as usize).map(|s| (at(trace, s as f64 + 1.0) - at(trace, s as f64)) as f64).collect();
            let mean = rates.iter().sum::<f64>() / rates.len().max(1) as f64;
            let sd = (rates.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / rates.len().max(1) as f64).sqrt();
            row["rate_seconds"] = rates.len().into();
            row["rate_mean_mb_s"] = ((mean / MB * 10.0).round() / 10.0).into();
            row["rate_cv"] = (rates.len() > 1).then(|| (sd / mean * 1000.0).round() / 1000.0).into();
        }
        if let Some(s) = b.summaries.first() {
            let steps: Vec<i64> = s.boost.decisions.iter().filter(|d| d.to != d.from).map(|d| d.to as i64 - d.from as i64).collect();
            row["level_changes"] = s.boost.connection_changes.into();
            row["level_reversals"] = steps.windows(2).filter(|w| (w[0] > 0) != (w[1] > 0)).count().into();
            row["decisions_logged"] = s.boost.decisions.len().into();
            row["levels"] = s.boost.decisions.iter().filter(|d| d.to != d.from).map(|d| format!("{:.1}s:{}->{}", d.at.as_secs_f64(), d.from, d.to)).collect::<Vec<_>>().join(",").into();
        }
        // Least squares over (seconds, MiB) after the warm-up, per minute.
        let pts: Vec<(f64, f64)> = b.memory.iter().filter(|(t, _)| *t >= warm_s).map(|(t, p)| (*t, *p as f64 / MIB as f64)).collect();
        if pts.len() >= 2 {
            let k = pts.len() as f64;
            let (mx, my) = (pts.iter().map(|p| p.0).sum::<f64>() / k, pts.iter().map(|p| p.1).sum::<f64>() / k);
            let sxx: f64 = pts.iter().map(|p| (p.0 - mx).powi(2)).sum();
            let sxy: f64 = pts.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
            row["memory_samples"] = pts.len().into();
            row["memory_slope_mib_per_min"] = ((sxy / sxx * 60.0 * 1000.0).round() / 1000.0).into();
            row["memory_first_mib"] = ((pts[0].1 * 10.0).round() / 10.0).into();
            row["memory_last_mib"] = ((pts[pts.len() - 1].1 * 10.0).round() / 10.0).into();
        }
        println!("END {row}");
        failed.extend(b.fails.iter().map(|f| format!("{arm}: {f}")));
        if !row["skipped"].is_null() {
            failed.push(format!("{arm}: skipped: {}", row["skipped"]));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failed.is_empty(), "{failed:?}");
}

/// N-RES-08 with the origin in another process: the same eight HTTP/2
/// downloads, so the client's private bytes are measured alone. In
/// `memory_under_load` the test origin shares the process, and its buffers
/// are counted with the client's.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "memory under load, origin apart: run with --release --features test-trust-roots -- --ignored --nocapture --test-threads=1"]
async fn memory_under_load_origin_apart() {
    let size = env("VOLTGET_TM_RES8_GIB", 2) * GIB;
    let n = env("VOLTGET_TM_RES8_N", 8);
    let line = (env("VOLTGET_TM_LINE_MBPS", 200.0) * MB) as u64;
    let dir = work_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let handoff = dir.join("origin.json");
    let _ = std::fs::remove_file(&handoff);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["origin_for_memory_under_load", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
        .env("VOLTGET_TM_ORIGIN_HANDOFF", &handoff)
        .env("VOLTGET_TM_ORIGIN_SIZE", size.to_string())
        .env("VOLTGET_TM_ORIGIN_LINE", line.to_string())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let origin: serde_json::Value = loop {
        if let Some(v) = std::fs::read_to_string(&handoff).ok().and_then(|s| serde_json::from_str(&s).ok()) {
            break v;
        }
        assert!(Instant::now() < deadline, "the origin process never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let url = origin["url"].as_str().unwrap().to_string();
    let cert: Vec<u8> = origin["cert"].as_array().unwrap().iter().map(|b| b.as_u64().unwrap() as u8).collect();
    voltget_core::net::tls::test_roots::add_der(cert);

    let base = private_bytes();
    let peak = Arc::new(AtomicU64::new(base));
    let sampling = Arc::new(AtomicBool::new(true));
    {
        let (peak, sampling) = (peak.clone(), sampling.clone());
        tokio::spawn(async move {
            while sampling.load(Ordering::Relaxed) {
                peak.fetch_max(private_bytes(), Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
    }
    let permits = ConnectionPermits::new(ConnectionLimits::default());
    let coordinator = voltget_core::scheduler::coordinator::OriginCoordinator::new(Default::default());
    let peak_conns = Arc::new(AtomicUsize::new(0));
    let active: Arc<Vec<AtomicUsize>> = Arc::new((0..n).map(|_| AtomicUsize::new(0)).collect());
    let outs: Vec<TempFile> = (0..n).map(|i| TempFile(dir.join(format!("apart-{i}.bin")))).collect();
    let started = Instant::now();
    let mut jobs = Vec::new();
    for (i, out) in outs.iter().enumerate() {
        let req = DownloadRequest::new(&url, &out.0).unwrap();
        let cfg = session_cfg(Proto::H2, &permits, &coordinator);
        let (active, peak_conns) = (active.clone(), peak_conns.clone());
        jobs.push(tokio::spawn(async move {
            DownloadSession::prepare(req, cfg, links(false))
                .await?
                .run(move |s| {
                    active[i].store(s.boost.active_connections, Ordering::Relaxed);
                    peak_conns.fetch_max(active.iter().map(|a| a.load(Ordering::Relaxed)).sum(), Ordering::Relaxed);
                })
                .await
        }));
    }
    for j in jobs {
        j.await.unwrap().expect("download completes");
    }
    let wall = started.elapsed().as_secs_f64();
    sampling.store(false, Ordering::Relaxed);
    let _ = child.kill();
    let _ = child.wait();
    let origin_peak: u64 = std::fs::read_to_string(handoff.with_extension("peak")).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    for o in &outs {
        verify(&o.0, size).unwrap();
    }
    drop(outs);
    let _ = std::fs::remove_dir_all(&dir);
    let (client, pc) = (peak.load(Ordering::Relaxed), peak_conns.load(Ordering::Relaxed));
    let bound = base + H2_WINDOW * pc as u64;
    println!(
        "RES8APART {}",
        serde_json::json!({
            "n": n, "size": size, "wall_s": wall, "mb_s": (size * n as u64) as f64 / wall / MB,
            "client_base_mib": base as f64 / MIB as f64, "client_peak_mib": client as f64 / MIB as f64,
            "origin_peak_mib": origin_peak as f64 / MIB as f64, "peak_connections": pc,
            "client_bound_mib": bound as f64 / MIB as f64, "client_within_bound": client <= bound,
        })
    );
}

/// The origin for [`memory_under_load_origin_apart`], in its own process:
/// says where it is, then records its own peak private bytes until killed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "started by memory_under_load_origin_apart"]
async fn origin_for_memory_under_load() {
    let Ok(handoff) = std::env::var("VOLTGET_TM_ORIGIN_HANDOFF") else { return };
    let size: u64 = std::env::var("VOLTGET_TM_ORIGIN_SIZE").unwrap().parse().unwrap();
    let line: u64 = std::env::var("VOLTGET_TM_ORIGIN_LINE").unwrap().parse().unwrap();
    let (origin, cert) = TestOrigin::start_tls(line_behaviour(size, line, false)).await.unwrap();
    let handoff = PathBuf::from(handoff);
    let tmp = handoff.with_extension("tmp");
    std::fs::write(&tmp, serde_json::json!({ "url": origin.file_url(), "cert": cert }).to_string()).unwrap();
    std::fs::rename(&tmp, &handoff).unwrap();
    let mut peak = 0;
    loop {
        peak = peak.max(private_bytes());
        let _ = std::fs::write(handoff.with_extension("peak"), peak.to_string());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
