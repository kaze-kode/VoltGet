// SPDX-License-Identifier: AGPL-3.0-only
//! HTTP/2 against HTTP/3 (MP3 Phase D). A diagnostic, `#[ignore]`d.
//!
//! One origin (the test server over TLS, answering HTTP/3 on the same port
//! and advertising it), one adapter, the same session settings; only the
//! client's `http3` differs. Arms, alternated trial by trial:
//!
//! * `h2`: HTTP/3 off (the origin's offer is ignored);
//! * `h3`: HTTP/3 on, the offer already known (a later download from it);
//! * `h3-cold`: HTTP/3 on, nothing known: the first answer comes over TCP.
//!
//! What each kind of scenario can and cannot show:
//!
//! * **loopback** (`lan-*`, `short-*`, `medium-*`, `repeat-*`): real TCP and
//!   real QUIC stacks end to end: throughput, CPU, memory, handshakes,
//!   connection reuse;
//! * **server-shaped** (`rtt-*`, `jitter-*`): the test server's own
//!   per-request delay, per-connection setup delay, per-connection rate and
//!   line model, identical for both protocols. They show the engine works
//!   the same over both; they are not a transport comparison;
//! * **relay** (`relay-*`, HTTP/3 only): QUIC through a UDP relay that
//!   delays, drops or blackholes datagrams. This is faithful for QUIC. TCP
//!   cannot be given the same packet loss from user space on Windows (its
//!   loss recovery is in the kernel), so these are HTTP/3's own behaviour
//!   under loss and outage, not a comparison.
//!
//! CPU is the process's, which here includes the test origin's side of
//! each protocol.
//!
//! ```text
//! cargo test --release -p voltget-core --features test-trust-roots --test http3_benchmark -- --ignored --nocapture --test-threads=1
//! H3B_SCEN=lan-512m,short-1m H3B_TRIALS=3 H3B_ARMS=h2,h3 (same command)
//! ```
#![cfg(feature = "test-trust-roots")]

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
const M: u64 = 1_000_000;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(9401),
        ipv6_if_index: 9401,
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

/// What the UDP relay does to datagrams, each way.
#[derive(Clone, Copy, Default)]
struct Path {
    /// One-way delay.
    delay: Duration,
    /// Extra random delay, up to this (order is kept).
    jitter: Duration,
    /// Chance a datagram is dropped.
    loss: f64,
    /// Everything is dropped from `start` for `len` (seconds from the relay's start).
    outage: Option<(f64, f64)>,
    /// During the outage, hold datagrams until it ends instead of dropping
    /// them (the TCP relay's silence, for comparison).
    hold: bool,
}

/// Where a relay's outage is timed from; reset to start it at a chosen moment.
type Clock = Arc<std::sync::Mutex<Instant>>;

fn clock_now() -> Clock {
    Arc::new(std::sync::Mutex::new(Instant::now()))
}

/// For one direction of one client: `None` drops the next datagram, else
/// how long it waits. `silenced`: the outage applies to this client.
fn shaper(path: Path, clock: Clock, silenced: bool) -> impl FnMut() -> Option<Duration> + Send + 'static {
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15 ^ 2;
    move || {
        let t = clock.lock().unwrap().elapsed().as_secs_f64();
        let out = path.outage.filter(|(s, l)| silenced && t >= *s && t < s + l);
        if !path.hold && out.is_some() {
            return None;
        }
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        if (next() % 1_000_000) as f64 / 1e6 < path.loss {
            return None;
        }
        let held = out.map_or(Duration::ZERO, |(s, l)| Duration::from_secs_f64(s + l - t));
        Some(held + path.delay + path.jitter.mul_f64((next() % 1000) as f64 / 1000.0))
    }
}

type Queue = tokio::sync::mpsc::UnboundedSender<(tokio::time::Instant, Vec<u8>)>;

/// Datagrams wait in order, each until its deadline, then go.
fn queue<F: std::future::Future<Output = ()> + Send + 'static>(send: impl Fn(Vec<u8>) -> F + Send + 'static) -> Queue {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    tokio::spawn(async move {
        while let Some((at, d)) = rx.recv().await {
            tokio::time::sleep_until(at).await;
            send(d).await;
        }
    });
    tx
}

/// A UDP relay for QUIC clients: client → relay port → origin, and back.
/// Each client gets its own socket towards the origin, bound to the client's
/// own address (as a NAT keeps it), so the origin still tells links apart.
/// The outage applies to every client, or only to those from `silent_from`.
async fn relay(origin: SocketAddr, path: Path, clock: Clock, silent_from: Option<IpAddr>) -> (u16, Arc<AtomicBool>) {
    let udp = |ip: IpAddr| -> std::io::Result<Arc<tokio::net::UdpSocket>> {
        let s = std::net::UdpSocket::bind((ip, 0))?;
        voltget_core::net::quic::size_buffers(&s);
        s.set_nonblocking(true)?;
        Ok(Arc::new(tokio::net::UdpSocket::from_std(s)?))
    };
    let front = udp(IpAddr::from([127, 0, 0, 1])).unwrap();
    let port = front.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    tokio::spawn(async move {
        type Up = (Box<dyn FnMut() -> Option<Duration> + Send>, tokio::time::Instant, Queue);
        let mut clients: std::collections::HashMap<SocketAddr, Up> = std::collections::HashMap::new();
        let mut buf = vec![0u8; 65_536];
        while !stopping.load(Ordering::Relaxed) {
            let Ok(Ok((n, peer))) = tokio::time::timeout(Duration::from_millis(200), front.recv_from(&mut buf)).await else { continue };
            if let std::collections::hash_map::Entry::Vacant(slot) = clients.entry(peer) {
                let Ok(back) = udp(peer.ip()) else { continue };
                if back.connect(origin).await.is_err() {
                    continue;
                }
                let silenced = !matches!(silent_from, Some(ip) if ip != peer.ip());
                let b = back.clone();
                let up = queue(move |d| {
                    let b = b.clone();
                    async move {
                        let _ = b.send(&d).await;
                    }
                });
                let f = front.clone();
                let down = queue(move |d| {
                    let f = f.clone();
                    async move {
                        let _ = f.send_to(&d, peer).await;
                    }
                });
                let (mut shape, s) = (shaper(path, clock.clone(), silenced), stopping.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65_536];
                    let mut last = tokio::time::Instant::now();
                    while !s.load(Ordering::Relaxed) {
                        let Ok(Ok(n)) = tokio::time::timeout(Duration::from_millis(200), back.recv(&mut buf)).await else { continue };
                        let Some(wait) = shape() else { continue };
                        last = (tokio::time::Instant::now() + wait).max(last);
                        let _ = down.send((last, buf[..n].to_vec()));
                    }
                });
                slot.insert((Box::new(shaper(path, clock.clone(), silenced)), tokio::time::Instant::now(), up));
            }
            let (shape, last, up) = clients.get_mut(&peer).unwrap();
            let Some(wait) = shape() else { continue };
            *last = (tokio::time::Instant::now() + wait).max(*last);
            let _ = up.send((*last, buf[..n].to_vec()));
        }
    });
    (port, stop)
}

/// A TCP relay that forwards nothing during `outage` (seconds from `clock`):
/// the same silence as the UDP relay's outage, for HTTP/1.1 and HTTP/2.
/// Bytes are held, not lost, so this is an application-level outage only
/// (TCP's own retransmission backoff is not reproduced). Each connection to
/// the origin is made from the client's own address; the outage applies to
/// every client, or only to those from `silent_from`.
async fn tcp_relay(origin: SocketAddr, outage: (f64, f64), clock: Clock, silent_from: Option<IpAddr>) -> (u16, Arc<AtomicBool>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    tokio::spawn(async move {
        while !stopping.load(Ordering::Relaxed) {
            let Ok(Ok((client, peer))) = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await else { continue };
            let Ok(socket) = tokio::net::TcpSocket::new_v4() else { continue };
            if socket.bind(SocketAddr::new(peer.ip(), 0)).is_err() {
                continue;
            }
            let Ok(server) = socket.connect(origin).await else { continue };
            let _ = client.set_nodelay(true);
            let _ = server.set_nodelay(true);
            let silenced = !matches!(silent_from, Some(ip) if ip != peer.ip());
            let (cr, cw) = client.into_split();
            let (sr, sw) = server.into_split();
            let pairs: [(Box<dyn tokio::io::AsyncRead + Unpin + Send>, Box<dyn tokio::io::AsyncWrite + Unpin + Send>); 2] = [(Box::new(cr), Box::new(sw)), (Box::new(sr), Box::new(cw))];
            for (mut r, mut w) in pairs {
                let clock = clock.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        let n = match r.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        let t = clock.lock().unwrap().elapsed().as_secs_f64();
                        if silenced && t >= outage.0 && t < outage.0 + outage.1 {
                            tokio::time::sleep(Duration::from_secs_f64(outage.0 + outage.1 - t)).await;
                        }
                        if w.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                    let _ = w.shutdown().await;
                });
            }
        }
    });
    (port, stop)
}

struct Scenario {
    name: &'static str,
    size: u64,
    /// Downloads in a row (each its own session, as the app runs them).
    repeat: usize,
    shape: fn(&mut Behaviour),
    /// HTTP/3 only, through the relay.
    relay: Option<Path>,
}

fn none(_: &mut Behaviour) {}
fn line100(b: &mut Behaviour) {
    b.link_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), 100 * M)];
    b.live_link_capacity = true;
}
fn rtt80(b: &mut Behaviour) {
    b.response_delay = Some(Duration::from_millis(80));
    b.connection_setup = Some(Duration::from_millis(160));
    b.throttle_bps = Some(4 * M);
    b.link_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), 40 * M)];
    b.live_link_capacity = true;
}
fn jitter(b: &mut Behaviour) {
    rtt80(b);
    b.rate_jitter = Some((0.4, Duration::from_millis(250)));
}

fn scenarios() -> Vec<Scenario> {
    let ms = Duration::from_millis;
    vec![
        Scenario { name: "lan-512m", size: 512 * MIB, repeat: 1, shape: none, relay: None },
        Scenario { name: "line100-128m", size: 128 * MIB, repeat: 1, shape: line100, relay: None },
        Scenario { name: "medium-16m", size: 16 * MIB, repeat: 1, shape: none, relay: None },
        Scenario { name: "short-1m", size: MIB, repeat: 10, shape: none, relay: None },
        Scenario { name: "short-256k", size: 256 * 1024, repeat: 10, shape: none, relay: None },
        Scenario { name: "repeat-4m", size: 4 * MIB, repeat: 20, shape: line100, relay: None },
        Scenario { name: "rtt80-64m", size: 64 * MIB, repeat: 1, shape: rtt80, relay: None },
        Scenario { name: "jitter-64m", size: 64 * MIB, repeat: 1, shape: jitter, relay: None },
        Scenario { name: "relay-clean-64m", size: 64 * MIB, repeat: 1, shape: line100, relay: Some(Path { delay: ms(25), ..Path::default() }) },
        Scenario { name: "relay-loss1-64m", size: 64 * MIB, repeat: 1, shape: line100, relay: Some(Path { delay: ms(25), loss: 0.01, ..Path::default() }) },
        Scenario { name: "relay-loss3-64m", size: 64 * MIB, repeat: 1, shape: line100, relay: Some(Path { delay: ms(25), loss: 0.03, ..Path::default() }) },
        Scenario { name: "relay-jitter-64m", size: 64 * MIB, repeat: 1, shape: line100, relay: Some(Path { delay: ms(25), jitter: ms(20), ..Path::default() }) },
        Scenario { name: "relay-outage-64m", size: 64 * MIB, repeat: 1, shape: line100, relay: Some(Path { delay: ms(25), outage: Some((1.5, 2.0)), ..Path::default() }) },
        // The same silent outage for HTTP/2, through a TCP relay (see `tcp_relay`).
        Scenario { name: "tcp-outage-64m", size: 64 * MIB, repeat: 1, shape: line100, relay: None },
        // How long a silence each survives: an outage of 0.5 / 1 / 2 / 4 s,
        // 0.4 s into the transfer; HTTP/3 with datagrams dropped (a real
        // outage) or held (the TCP relay's kind), HTTP/2 held.
        Scenario { name: "sweep-h3drop-500", size: 64 * MIB, repeat: 1, shape: line100, relay: Some(Path { outage: Some((0.4, 0.5)), ..Path::default() }) },
        Scenario { name: "sweep-h3drop-1000", size: 64 * MIB, repeat: 1, shape: line100, relay: Some(Path { outage: Some((0.4, 1.0)), ..Path::default() }) },
        Scenario { name: "sweep-h3drop-2000", size: 64 * MIB, repeat: 1, shape: line100, relay: Some(Path { outage: Some((0.4, 2.0)), ..Path::default() }) },
        Scenario { name: "sweep-h3hold-2000", size: 64 * MIB, repeat: 1, shape: line100, relay: Some(Path { outage: Some((0.4, 2.0)), hold: true, ..Path::default() }) },
        Scenario { name: "sweep-h3hold-4000", size: 64 * MIB, repeat: 1, shape: line100, relay: Some(Path { outage: Some((0.4, 4.0)), hold: true, ..Path::default() }) },
        Scenario { name: "tcp-outage-4000", size: 64 * MIB, repeat: 1, shape: line100, relay: None },
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run explicitly with --release --features test-trust-roots -- --ignored --nocapture --test-threads=1"]
async fn http3_benchmark() {
    let only: Vec<String> = std::env::var("H3B_SCEN").map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_default();
    let trials: usize = std::env::var("H3B_TRIALS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    let arms_wanted: Vec<String> = std::env::var("H3B_ARMS").map(|s| s.split(',').map(str::to_string).collect()).unwrap_or_else(|_| vec!["h2".into(), "h3".into(), "h3-cold".into()]);
    for sc in scenarios() {
        if !only.is_empty() && !only.iter().any(|o| o == sc.name) {
            continue;
        }
        for trial in 1..=trials {
            let mut arms: Vec<&str> = if sc.relay.is_some() {
                vec!["h3"]
            } else if sc.name.starts_with("tcp-") {
                vec!["h2"]
            } else {
                arms_wanted.iter().map(String::as_str).collect()
            };
            // Alternate the order trial by trial.
            let n = arms.len();
            arms.rotate_left((trial - 1) % n);
            for arm in arms {
                let mut b = Behaviour::serving(Behaviour::pseudo_random(sc.size as usize));
                (sc.shape)(&mut b);
                let (origin, ca) = TestOrigin::start_tls_h3(b).await.unwrap();
                voltget_core::net::tls::test_roots::add_der(ca);
                let relay_stop = match sc.relay {
                    Some(p) => {
                        let (port, stop) = relay(SocketAddr::from(([127, 0, 0, 1], origin.h3_port().unwrap())), p, clock_now(), None).await;
                        origin.advertise_h3_port(Some(port));
                        Some(stop)
                    }
                    None => None,
                };
                let http3 = arm != "h2";
                let via = if sc.name.starts_with("tcp-") {
                    let len = if sc.name.ends_with("-4000") { 4.0 } else { 2.0 };
                    let (port, stop) = tcp_relay(origin.addr(), (0.4, len), clock_now(), None).await;
                    Some((format!("https://localhost:{port}/file"), stop))
                } else {
                    None
                };
                let url = via.as_ref().map_or_else(|| origin.file_url(), |(u, _)| u.clone());
                voltget_core::net::quic::forget_all();
                if arm == "h3" {
                    // A later download from this origin: its offer is known.
                    let warm = TempFile(std::env::temp_dir().join(format!("voltget-h3b-warm-{}.bin", std::process::id())));
                    origin.set(|b| b.body = Behaviour::pseudo_random(64 * 1024));
                    if let Err(e) = one(&origin.file_url(), &warm, http3).await {
                        println!("FAIL {} {arm} trial {trial} warm-up: {e}", sc.name);
                    }
                    let size = sc.size as usize;
                    origin.set(|b| b.body = Behaviour::pseudo_random(size));
                }
                let st = origin.shared_stats();
                let (req0, h3req0) = (st.total_requests.load(Ordering::Relaxed), st.h3_requests.load(Ordering::Relaxed));
                let tcp0: u64 = st.connections_total() - st.h3_connections.load(Ordering::Relaxed);
                let h3c0 = st.h3_connections.load(Ordering::Relaxed);
                let peak = Arc::new(AtomicU64::new(private_bytes()));
                let sampling = Arc::new(AtomicBool::new(true));
                {
                    let (peak, sampling) = (peak.clone(), sampling.clone());
                    tokio::spawn(async move {
                        while sampling.load(Ordering::Relaxed) {
                            peak.fetch_max(private_bytes(), Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    });
                }
                let cpu0 = cpu_seconds();
                let start = Instant::now();
                let mut each = Vec::new();
                let mut failed = 0usize;
                for i in 0..sc.repeat {
                    let out = TempFile(std::env::temp_dir().join(format!("voltget-h3b-{}-{arm}-{trial}-{i}-{}.bin", sc.name, std::process::id())));
                    if arm == "h3-cold" {
                        voltget_core::net::quic::forget_all();
                    }
                    let t = Instant::now();
                    if let Err(e) = one(&url, &out, http3).await {
                        // Recorded and counted, not hidden: the run goes on.
                        println!("FAIL {} {arm} trial {trial} download {i}: {e}", sc.name);
                        failed += 1;
                        continue;
                    }
                    each.push(t.elapsed().as_secs_f64());
                    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "exact file");
                }
                let elapsed = start.elapsed().as_secs_f64();
                let cpu = cpu_seconds() - cpu0;
                sampling.store(false, Ordering::Relaxed);
                if let Some(s) = relay_stop {
                    s.store(true, Ordering::Relaxed);
                }
                if let Some((_, s)) = via {
                    s.store(true, Ordering::Relaxed);
                }
                let bytes = sc.size * sc.repeat as u64;
                let requests = st.total_requests.load(Ordering::Relaxed) - req0;
                let h3req = st.h3_requests.load(Ordering::Relaxed) - h3req0;
                let h3c = st.h3_connections.load(Ordering::Relaxed) - h3c0;
                let tcp = st.connections_total() - st.h3_connections.load(Ordering::Relaxed) - tcp0;
                let mean_each = each.iter().sum::<f64>() / each.len().max(1) as f64;
                let row = serde_json::json!({
                    "scenario": sc.name, "arm": arm, "trial": trial,
                    "elapsed_s": format!("{elapsed:.3}"),
                    "mean_each_s": format!("{mean_each:.4}"),
                    "mb_s": format!("{:.1}", bytes as f64 / elapsed / M as f64),
                    "cpu_s_per_gib": format!("{:.2}", cpu / (bytes as f64 / (1024.0 * MIB as f64))),
                    "peak_private_mib": peak.load(Ordering::Relaxed) / MIB,
                    "requests": requests, "h3_requests": h3req,
                    "tcp_connections": tcp, "quic_connections": h3c,
                    "failed": failed,
                });
                println!("RUN {row}");
            }
        }
    }
}

// ── silent outage (MP3 Phase N, N-NET-05) ──────────────────────────────────
//
// One 64 MiB download at a 100 MB/s line. 0.4 s after it starts (prepare
// included) its path goes silent for each of `OB_LENS` seconds. Arms: `h1`
// (plain HTTP/1.1) and `h2` through the TCP relay (bytes held), `h3` through
// the UDP relay (datagrams dropped), `h3hold` (held). `OB_LINKS`: `1`, the
// only link goes silent; `2`, two links at 50 MB/s each and only 127.0.0.1
// goes silent (the download must not end). One `RUN` line per download, the
// fields above plus: `ended` and `error` (the session ended instead of
// finishing), `longest_stall_s` (longest time between commits, 50 ms
// reports), `resumed_after_s` (path back → next commit), `redundant_mib`
// (body bytes the origin sent beyond the file).
//
//   OB_ARMS=h1,h2,h3 OB_LENS=0.5,1,2,4,8,15,30 OB_LINKS=1,2 OB_TRIALS=10 \
//   cargo test --release -p voltget-core --features test-trust-roots --test http3_benchmark silent_outage -- --ignored --nocapture --test-threads=1

fn two_links() -> Vec<Arc<NetInterface>> {
    let a = link().remove(0);
    let b = NetInterface { id: InterfaceId::new(9402), ipv6_if_index: 9402, name: "LinkB".into(), ipv4: vec!["127.0.0.2".parse().unwrap()], ..(*a).clone() };
    vec![a, Arc::new(b)]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run explicitly with --release --features test-trust-roots -- --ignored --nocapture --test-threads=1"]
async fn silent_outage_benchmark() {
    let list = |k: &str, d: &str| -> Vec<String> { std::env::var(k).unwrap_or_else(|_| d.into()).split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect() };
    let arms = list("OB_ARMS", "h1,h2,h3");
    let lens: Vec<f64> = list("OB_LENS", "0.5,1,2,4,8,15,30").iter().map(|s| s.parse().expect("seconds")).collect();
    let link_counts: Vec<usize> = list("OB_LINKS", "1,2").iter().map(|s| s.parse().expect("1 or 2")).collect();
    let trials: usize = std::env::var("OB_TRIALS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);
    for &links_n in &link_counts {
        if links_n == 2 && std::net::TcpListener::bind("127.0.0.2:0").is_err() {
            println!("SKIP two-link scenarios: 127.0.0.2 is not available on this host");
            continue;
        }
        for &len in &lens {
            for trial in 1..=trials {
                let mut order = arms.clone();
                let n = order.len();
                order.rotate_left((trial - 1) % n);
                for arm in &order {
                    println!("RUN {}", outage_once(arm, len, links_n, trial).await);
                }
            }
        }
    }
}

async fn outage_once(arm: &str, len: f64, links_n: usize, trial: usize) -> serde_json::Value {
    let size = 64 * MIB;
    let name = format!("outage{}-{arm}-{}", if links_n == 2 { "2" } else { "" }, (len * 1000.0) as u64);
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.link_capacity_by_source = match links_n {
        1 => vec![("127.0.0.1".parse().unwrap(), 100 * M)],
        _ => vec![("127.0.0.1".parse().unwrap(), 50 * M), ("127.0.0.2".parse().unwrap(), 50 * M)],
    };
    b.live_link_capacity = true;
    let origin = match arm {
        "h1" => TestOrigin::start(b).await.unwrap(),
        _ => {
            let (o, ca) = TestOrigin::start_tls_h3(b).await.unwrap();
            voltget_core::net::tls::test_roots::add_der(ca);
            o
        }
    };
    let links = if links_n == 2 { two_links() } else { link() };
    let clock = clock_now();
    let silent_from = (links_n == 2).then(|| IpAddr::from([127, 0, 0, 1]));
    let http3 = arm.starts_with("h3");
    let (url, stop) = if http3 {
        let path = Path { outage: Some((0.4, len)), hold: arm == "h3hold", ..Path::default() };
        let (port, stop) = relay(SocketAddr::from(([127, 0, 0, 1], origin.h3_port().unwrap())), path, clock.clone(), silent_from).await;
        origin.advertise_h3_port(Some(port));
        (origin.file_url(), stop)
    } else {
        let (port, stop) = tcp_relay(origin.addr(), (0.4, len), clock.clone(), silent_from).await;
        let scheme = if arm == "h1" { "http://127.0.0.1" } else { "https://localhost" };
        (format!("{scheme}:{port}/file"), stop)
    };
    voltget_core::net::quic::forget_all();
    if http3 {
        // A later download from this origin: its offer is known.
        let warm = TempFile(std::env::temp_dir().join(format!("voltget-ob-warm-{}.bin", std::process::id())));
        origin.set(|b| b.body = Behaviour::pseudo_random(64 * 1024));
        let mut cfg = SessionConfig::default();
        cfg.client.http3 = true;
        let req = DownloadRequest::new(origin.file_url(), &warm.0).unwrap();
        if let Err(e) = async { DownloadSession::prepare(req, cfg, links.clone()).await?.run(|_| {}).await }.await {
            println!("FAIL {name} trial {trial} warm-up: {e:?}");
        }
        origin.set(|b| b.body = Behaviour::pseudo_random(size as usize));
    }
    let st = origin.shared_stats();
    let (req0, h3req0, sent0) = (st.total_requests.load(Ordering::Relaxed), st.h3_requests.load(Ordering::Relaxed), st.body_bytes_sent.load(Ordering::Relaxed));
    let (tcp0, h3c0) = (st.connections_total() - st.h3_connections.load(Ordering::Relaxed), st.h3_connections.load(Ordering::Relaxed));
    let out = TempFile(std::env::temp_dir().join(format!("voltget-ob-{name}-{trial}-{}.bin", std::process::id())));
    let trace: Arc<std::sync::Mutex<Vec<(f64, u64)>>> = Arc::default();
    let mut cfg = SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
    cfg.client.http3 = http3;
    let req = DownloadRequest::new(&url, &out.0).unwrap();
    let sink = trace.clone();
    // The outage is timed from here.
    *clock.lock().unwrap() = Instant::now();
    let start = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs_f64(len + 120.0), async move {
        let session = DownloadSession::prepare(req, cfg, links).await.map_err(|e| format!("{e:?}"))?;
        session.run(move |s| sink.lock().unwrap().push((start.elapsed().as_secs_f64(), s.committed_bytes))).await.map_err(|e| format!("{e:?}"))
    })
    .await;
    let elapsed = start.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    let (summary, error) = match result {
        Ok(Ok(s)) => (Some(s), None),
        Ok(Err(e)) => (None, Some(e)),
        Err(_) => (None, Some(format!("no end within {:.0} s (hang)", len + 120.0))),
    };
    if summary.is_some() {
        assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "exact file");
    }
    let mut tr = trace.lock().unwrap().clone();
    if summary.is_some() {
        tr.push((elapsed, size));
    }
    let (mut stall, mut last_t, mut last_c) = (0.0f64, 0.0, 0);
    for &(t, c) in &tr {
        if c > last_c {
            stall = stall.max(t - last_t);
            (last_t, last_c) = (t, c);
        }
    }
    let back = 0.4 + len;
    let at_back = tr.iter().rev().find(|(t, _)| *t <= back).map_or(0, |(_, c)| *c);
    let resumed = tr.iter().find(|(t, c)| *t > back && *c > at_back).map(|(t, _)| t - back);
    let r3 = |x: f64| (x * 1000.0).round() / 1000.0;
    serde_json::json!({
        "scenario": name, "arm": arm, "trial": trial, "links": links_n, "outage_s": len,
        "elapsed_s": r3(elapsed),
        "mb_s": summary.as_ref().map(|_| (size as f64 / elapsed / M as f64 * 10.0).round() / 10.0),
        "ended": error.is_some(), "error": error,
        "longest_stall_s": r3(stall), "resumed_after_s": resumed.map(r3),
        "requests": st.total_requests.load(Ordering::Relaxed) - req0,
        "h3_requests": st.h3_requests.load(Ordering::Relaxed) - h3req0,
        "tcp_connections": st.connections_total() - st.h3_connections.load(Ordering::Relaxed) - tcp0,
        "quic_connections": st.h3_connections.load(Ordering::Relaxed) - h3c0,
        "errors": summary.as_ref().map(|s| s.boost.errors),
        "redundant_mib": r3(st.body_bytes_sent.load(Ordering::Relaxed).saturating_sub(sent0 + size) as f64 / MIB as f64),
        "mib_by_source": st.bytes_by_source().iter().map(|(ip, b)| format!("{ip}={:.1}", *b as f64 / MIB as f64)).collect::<Vec<_>>().join(","),
        "failed": usize::from(summary.is_none()),
    })
}

async fn one(url: &str, out: &TempFile, http3: bool) -> Result<(), String> {
    let mut cfg = SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(250), ..SessionConfig::default() };
    cfg.client.http3 = http3;
    let req = DownloadRequest::new(url, &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, link()).await.map_err(|e| format!("{e:?}"))?;
    session.run(|_| {}).await.map(|_| ()).map_err(|e| format!("{e:?}"))
}
