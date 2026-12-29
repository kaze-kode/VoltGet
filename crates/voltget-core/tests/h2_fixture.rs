// SPDX-License-Identifier: AGPL-3.0-only
//! 74 controlled local HTTP/2 fixture (ignored; a benchmark, not a gate).
//!
//! Each scenario is one TLS origin speaking HTTP/2 (`TestOrigin::start_tls`,
//! ALPN h2) with the test server's shaping: a line all streams share, a rate
//! per stream that wanders (`flow_jitter`), stragglers (`more_collapses`),
//! bytes already in flight that a cancelled stream throws away
//! (`send_ahead`), delayed heads, stream resets (`reset_every`) and a
//! request-rate limit naming `Retry-After`. v2: every origin sits behind a
//! TCP delay relay (`delay_relay`, TLS end to end through it), so the path
//! has a real round trip and a real pipe: when the engine cancels a stream,
//! what the origin sent before the cancel reached it still arrives and is
//! thrown away on the client's side, where the engine's cut meter can see it
//! (v1, without the relay, booked `send_ahead` bytes as sent without sending
//! them: the meter could never see a cut's cost). The same file runs on several
//! engines (the c15, c16 and fixed c16 engine sources swapped into one
//! worktree, `c16b-h2-ab.sh`), so the conditions are identical.
//!
//! Per run one JSON line goes to `$H2_FIXTURE_OUT` (or stdout): wall time,
//! byte-exact result and its SHA-256, what the origin sent against the file
//! (useful vs wasted bytes), requests, HTTP/2 connections, the engine's cut
//! counts and its own measure of what cuts threw away, tail, refusals.
//!
//!   cargo test -p voltget-core --features test-trust-roots --test h2_fixture -- --ignored --nocapture --test-threads 1
//!   H2_TRIALS=n (default 3), H2_ENGINE=<label>, H2_ONLY=<scenario,...>
//!
//! v7 (77) `pause-h2-ramp-<D>`: a Pause while a level step is opening
//! connections ([`ramp_pause_run`]).

// It needs the test CA (`net::tls::test_roots`), which exists only with the feature.
#![cfg(feature = "test-trust-roots")]

use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use voltget_testserver::{Behaviour, LimitReqRule, TestOrigin};

/// A TCP relay in front of `origin` that delays every byte by `one_way` in
/// each direction: a path with a round trip of twice that, and a pipe that
/// holds what was sent in the last `one_way`. TLS and HTTP/2 pass through it
/// untouched; flow control still works end to end (its updates are delayed
/// too).
async fn delay_relay(origin: SocketAddr, one_way: Duration) -> (SocketAddr, Arc<Legs>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let legs = Arc::new(Legs::default());
    let seen = legs.clone();
    tokio::spawn(async move {
        loop {
            let Ok((c, _)) = l.accept().await else { return };
            let Ok(s) = tokio::net::TcpStream::connect(origin).await else { continue };
            let _ = c.set_nodelay(true);
            let _ = s.set_nodelay(true);
            seen.accepted();
            let (cr, cw) = c.into_split();
            let (sr, sw) = s.into_split();
            tokio::spawn(pipe(cr, sw, one_way, false, seen.clone()));
            tokio::spawn(pipe(sr, cw, one_way, true, seen.clone()));
        }
    });
    (addr, legs)
}

/// v7 (77): what one relay saw of its client's TCP connections (its legs):
/// how many it accepted and still holds, how each one ended (the client's
/// FIN, the client's reset, or the origin's side going first), and the
/// server-to-client bytes it handed over. The client's sockets themselves,
/// where `SessionHandle::open_connections` counts the engine's connection
/// tasks (over HTTP/2 a task that does not own the socket: 77 understand §2).
#[derive(Default)]
struct Legs {
    accepted: AtomicU64,
    open: AtomicU64,
    fin: AtomicU64,
    rst: AtomicU64,
    by_origin: AtomicU64,
    delivered: AtomicU64,
    /// Woken on every leg accepted (a ramp pause run's trigger).
    accept: tokio::sync::Notify,
}

impl Legs {
    fn accepted(&self) {
        self.accepted.fetch_add(1, Ordering::Relaxed);
        self.open.fetch_add(1, Ordering::Relaxed);
        self.accept.notify_waiters();
    }
}

async fn pipe(mut r: OwnedReadHalf, mut w: OwnedWriteHalf, delay: Duration, to_client: bool, legs: Arc<Legs>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let counted = legs.clone();
    let writer = tokio::spawn(async move {
        while let Some((at, buf)) = rx.recv().await {
            tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
            if w.write_all(&buf).await.is_err() {
                break;
            }
            if to_client {
                DELIVERED.fetch_add(buf.len() as u64, Ordering::Relaxed);
                counted.delivered.fetch_add(buf.len() as u64, Ordering::Relaxed);
            }
        }
        let _ = w.shutdown().await;
    });
    let mut buf = vec![0u8; 64 * 1024];
    // Reading the client's side: how it ended is how the leg ended.
    let ended = loop {
        match r.read(&mut buf).await {
            Ok(0) => break &legs.fin,
            Err(_) => break &legs.rst,
            Ok(n) => {
                if tx.send((Instant::now() + delay, buf[..n].to_vec())).is_err() {
                    break &legs.by_origin;
                }
            }
        }
    };
    if !to_client {
        ended.fetch_add(1, Ordering::Relaxed);
        legs.open.fetch_sub(1, Ordering::Relaxed);
    }
    drop(tx);
    let _ = writer.await;
}

/// v3 bottleneck: the relay carries the rate limit instead of the origin.
/// Every connection's server-to-client bytes leave the relay at most at
/// `per_conn` bytes/s and all of them together at `line` bytes/s, queued in
/// front of that bottleneck up to `queue` bytes per connection (beyond it the
/// relay stops reading and TCP pushes back on the origin), then delayed by
/// the one-way time. The origin itself sends as fast as HTTP/2 flow control
/// lets it (the client's 16 MiB window), so a stream is always a queue ahead
/// of what the client has read, as on a real path where the origin fills the
/// window at its congestion window's pace and the bottleneck's buffer holds
/// it: a cut throws that away (n72a measured 2-3.5x the engine's estimate).
#[derive(Clone, Copy)]
struct Bottleneck {
    per_conn: f64,
    line: f64,
    queue: usize,
}

fn bottleneck(name: &str) -> Option<Bottleneck> {
    match name {
        "h2-bneck" | "h2-bneck-straggle" => Some(Bottleneck { per_conn: 2.0 * MIB as f64, line: 12.0 * MIB as f64, queue: MIB as usize }),
        "h2-bneck-deep" => Some(Bottleneck { per_conn: 2.0 * MIB as f64, line: 12.0 * MIB as f64, queue: 2 * MIB as usize }),
        // v4 pause on a bufferbloated path: 48 connections at 1 MiB/s, a
        // 24 MiB/s line, 512 KiB queued per connection (24 MiB in all, a
        // second of the line) ahead of the client.
        "pause-h2-48-bneck" | "pause-h1-48-bneck" => Some(Bottleneck { per_conn: MIB as f64, line: 24.0 * MIB as f64, queue: (MIB / 2) as usize }),
        _ => None,
    }
}

async fn shaped_relay(origin: SocketAddr, one_way: Duration, bn: Bottleneck) -> (SocketAddr, Arc<Legs>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let line = Arc::new(std::sync::Mutex::new(Instant::now()));
    let legs = Arc::new(Legs::default());
    let seen = legs.clone();
    tokio::spawn(async move {
        loop {
            let Ok((c, _)) = l.accept().await else { return };
            let Ok(s) = tokio::net::TcpStream::connect(origin).await else { continue };
            let _ = c.set_nodelay(true);
            let _ = s.set_nodelay(true);
            seen.accepted();
            let (cr, cw) = c.into_split();
            let (sr, sw) = s.into_split();
            tokio::spawn(pipe(cr, sw, one_way, false, seen.clone()));
            tokio::spawn(shaped_pipe(sr, cw, one_way, bn, line.clone(), seen.clone()));
        }
    });
    (addr, legs)
}

async fn shaped_pipe(mut r: OwnedReadHalf, mut w: OwnedWriteHalf, delay: Duration, bn: Bottleneck, line: Arc<std::sync::Mutex<Instant>>, legs: Arc<Legs>) {
    let room = Arc::new(tokio::sync::Semaphore::new(bn.queue / 1024));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>, u32)>();
    let freed = room.clone();
    let writer = tokio::spawn(async move {
        let mut conn_next = Instant::now();
        while let Some((queued, buf, kib)) = rx.recv().await {
            // Leaves the bottleneck when both the connection's rate and the
            // shared line have room, then crosses the path's one-way time.
            let now = Instant::now();
            let leave = {
                let mut ln = line.lock().unwrap();
                let at = now.max(conn_next).max(*ln);
                *ln = at + Duration::from_secs_f64(buf.len() as f64 / bn.line);
                conn_next = at + Duration::from_secs_f64(buf.len() as f64 / bn.per_conn);
                conn_next
            };
            tokio::time::sleep_until(tokio::time::Instant::from_std(leave)).await;
            freed.add_permits(kib as usize);
            tokio::time::sleep_until(tokio::time::Instant::from_std(leave.max(queued) + delay)).await;
            if w.write_all(&buf).await.is_err() {
                break;
            }
            DELIVERED.fetch_add(buf.len() as u64, Ordering::Relaxed);
            legs.delivered.fetch_add(buf.len() as u64, Ordering::Relaxed);
        }
        let _ = w.shutdown().await;
    });
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let kib = n.div_ceil(1024) as u32;
                let Ok(p) = room.acquire_many(kib).await else { break };
                p.forget();
                if tx.send((Instant::now(), buf[..n].to_vec(), kib)).is_err() {
                    break;
                }
            }
        }
    }
    drop(tx);
    let _ = writer.await;
}

/// One-way delay of the relay per scenario: 40 ms (an 80 ms round trip, a
/// stream at 2 MiB/s has ~80 KiB in the pipe), and 150 ms for the expensive
/// cancellations (~300 KiB per stream in flight when a cut is decided, more
/// with the stream's own queue).
fn one_way(name: &str) -> Duration {
    Duration::from_millis(if name == "h2-cutcost" { 150 } else { 40 })
}

const MIB: u64 = 1024 * 1024;

/// Server-to-client bytes the relays have handed to the client (v4 pause runs).
static DELIVERED: AtomicU64 = AtomicU64::new(0);
const LINK: u32 = 974;

fn iface() -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(LINK),
        ipv6_if_index: LINK,
        name: "H2Ethernet".to_string(),
        description: "synthetic test adapter".to_string(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-h2fx-{tag}-{}-{nanos}.bin", std::process::id())))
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

fn production() -> SessionConfig {
    let mut c = SessionConfig { boost: BoostMode::Auto, ..SessionConfig::default() };
    c.permits = ConnectionPermits::new(c.limits);
    c
}

/// The base line: 48 MiB of pseudo-random data, a 24 MiB/s line shared by all
/// streams, each stream at most 2 MiB/s and wandering ±75 % every 2 s (so
/// streams of one connection run at different rates), 25 ms to the head,
/// 30 ms to connect.
fn base() -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random((48 * MIB) as usize));
    b.throttle_bps = Some(2 * MIB);
    b.origin_capacity_bps = Some(24 * MIB);
    b.response_delay = Some(Duration::from_millis(25));
    b.connection_setup = Some(Duration::from_millis(30));
    b.flow_jitter = Some((0.75, Duration::from_secs(2)));
    b
}

/// The scenarios, by name.
fn scenario(name: &str) -> Behaviour {
    let mut b = base();
    match name {
        // Jittered streams on the relay's 80 ms path (B5-like line); a cut
        // throws away what is in the pipe.
        "h2-jitter" => {}
        // Expensive cancellations: a 300 ms path, so a cut throws away
        // about three times as much.
        "h2-cutcost" => {}
        // Stragglers: three streams collapse to 64 KiB/s at 30 %, 60 % and
        // 85 % of the file; the tail must be split away from them.
        "h2-straggle" => {
            b.more_collapses = vec![(48 * MIB * 3 / 10, 64 * 1024), (48 * MIB * 6 / 10, 64 * 1024), (48 * MIB * 85 / 100, 64 * 1024)];
        }
        // Delayed heads: 400 ms to every response's head.
        "h2-delay" => b.response_delay = Some(Duration::from_millis(400)),
        // Stream resets: every fifth response is reset after 1 MiB; the
        // connection's other streams go on.
        "h2-reset" => b.reset_every = Some((5, MIB)),
        // Server-side rate limiting: four requests at once from an idle
        // bucket, then one per second; the excess gets 429 + Retry-After 2.
        "h2-429" => b.limit_req = Some(LimitReqRule { rate_per_sec: 1.0, burst: 4, status: 429, retry_after_secs: Some(2), per_source: false }),
        // v3: the relay is the bottleneck (see [`Bottleneck`]); the origin
        // sends unthrottled, its streams a queue ahead of the client.
        "h2-bneck" | "h2-bneck-deep" => {
            b.throttle_bps = None;
            b.origin_capacity_bps = None;
            b.flow_jitter = None;
        }
        // ... and three streams that slow to 64 KiB/s at the origin itself.
        "h2-bneck-straggle" => {
            b.throttle_bps = None;
            b.origin_capacity_bps = None;
            b.flow_jitter = None;
            b.more_collapses = vec![(48 * MIB * 3 / 10, 64 * 1024), (48 * MIB * 6 / 10, 64 * 1024), (48 * MIB * 85 / 100, 64 * 1024)];
        }
        // n74b B2-like: each stream held to 384 KiB/s by the origin, no
        // shared line to speak of and a 100 MiB file, so the useful level
        // is far above 16 (IDM took 25-31 connections there).
        "h2-perconn" => {
            b = Behaviour::serving(Behaviour::pseudo_random((100 * MIB) as usize));
            b.throttle_bps = Some(384 * 1024);
            b.response_delay = Some(Duration::from_millis(25));
            b.connection_setup = Some(Duration::from_millis(30));
        }
        // v5 (75): the same per-connection limit, but each connection earns
        // its speed as TCP does (24 KiB/s doubling every 250 ms, ~1 s to the
        // cap): a step's new connections are still slow when it is judged.
        // `-knee`: the origin's line binds at 16 connections (6 MiB/s).
        // `-cap`: more than 20 responses at once answer 429, Retry-After 10.
        "h2-perconn-ss" | "h1-perconn-ss" | "h2-knee-ss" | "h2-cap-ss" | "b2-open" => {
            b = Behaviour::serving(Behaviour::pseudo_random((100 * MIB) as usize));
            b.throttle_bps = Some(384 * 1024);
            b.slow_start = Some((24 * 1024, Duration::from_millis(250)));
            b.response_delay = Some(Duration::from_millis(25));
            b.connection_setup = Some(Duration::from_millis(30));
            if name == "h2-knee-ss" {
                b.origin_capacity_bps = Some(6 * MIB);
            }
            if name == "h2-cap-ss" {
                b.max_concurrent = Some(20);
                b.busy_status = 429;
                b.retry_after_secs = Some(10);
            }
        }
        // v6 (76): B6-like short download: the base line with a 28 MiB file,
        // over in about 2 s at the line's rate, so start and tail are most of it.
        "b6-short" => b = Behaviour { body: Behaviour::pseudo_random((28 * MIB) as usize), ..b },
        // v6: `b2-open` (the `h2-perconn-ss` origin, useful far above 16,
        // started from a learned 16): where holding a learned level costs.
        // v6: B2-like origins seen a second time: the per-connection limit of
        // `h2-perconn-ss`, and the download starts from a learned 16
        // (`start_hints`, as the app seeds it from history). `-cap24`: more
        // than 24 responses at once answer 429, Retry-After 10 (a concurrency
        // cap). `-rate`: requests limited to a burst of 12 then 2/s, 429 +
        // Retry-After 10 beyond (a request-rate limit, as hexaqa's "rate").
        "b2-cap24" | "b2-rate" => {
            b = Behaviour::serving(Behaviour::pseudo_random((100 * MIB) as usize));
            b.throttle_bps = Some(384 * 1024);
            b.slow_start = Some((24 * 1024, Duration::from_millis(250)));
            b.response_delay = Some(Duration::from_millis(25));
            b.connection_setup = Some(Duration::from_millis(30));
            if name == "b2-cap24" {
                b.max_concurrent = Some(24);
                b.busy_status = 429;
                b.retry_after_secs = Some(10);
            } else {
                b.limit_req = Some(LimitReqRule { rate_per_sec: 2.0, burst: 12, status: 429, retry_after_secs: Some(10), per_source: false });
            }
        }
        // v7 (77) pause mid-ramp: the `h2-perconn-ss` origin (more
        // connections keep paying, each earning its speed as TCP does) with
        // 64 MiB, so the paused download is resumed to its end in seconds.
        n if n.starts_with("pause-h2-ramp-") => {
            b = Behaviour::serving(Behaviour::pseudo_random((64 * MIB) as usize));
            b.throttle_bps = Some(384 * 1024);
            b.slow_start = Some((24 * 1024, Duration::from_millis(250)));
            b.response_delay = Some(Duration::from_millis(25));
            b.connection_setup = Some(Duration::from_millis(30));
        }
        // v4 pause: 256 MiB at 1 MiB/s a stream behind the relay, a fixed
        // number of connections (`pin`), cancelled 4 s in.
        n if n.starts_with("pause-") => {
            b = Behaviour::serving(Behaviour::pseudo_random((256 * MIB) as usize));
            b.throttle_bps = if bottleneck(n).is_some() { None } else { Some(MIB) };
            b.response_delay = Some(Duration::from_millis(25));
            b.connection_setup = Some(Duration::from_millis(30));
        }
        other => panic!("unknown scenario {other}"),
    }
    b
}

const SCENARIOS: [&str; 28] = [
    "h2-jitter", "h2-cutcost", "h2-straggle", "h2-delay", "h2-reset", "h2-429", "h2-bneck", "h2-bneck-deep", "h2-bneck-straggle", "h2-perconn",
    "h2-perconn-ss", "h1-perconn-ss", "h2-knee-ss", "h2-cap-ss", "b6-short", "b2-cap24", "b2-rate", "b2-open",
    "pause-h2-16", "pause-h2-48", "pause-h1-16", "pause-h1-48", "pause-h2-48-bneck", "pause-h1-48-bneck",
    "pause-h2-ramp-0", "pause-h2-ramp-100", "pause-h2-ramp-300", "pause-h2-ramp-800",
];

/// Pinned connections for a pause run, from its name.
fn pin(name: &str) -> Option<usize> {
    name.strip_prefix("pause-").and_then(|r| r.split('-').nth(1)).and_then(|n| n.parse().ok())
}

fn emit(line: &str) {
    match std::env::var("H2_FIXTURE_OUT") {
        Ok(p) => {
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap();
            writeln!(f, "{line}").unwrap();
        }
        Err(_) => println!("{line}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "74 HTTP/2 benchmark fixture; run with --ignored and the test-trust-roots feature"]
async fn h2_fixture_runs() {
    let trials: u32 = std::env::var("H2_TRIALS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let engine = std::env::var("H2_ENGINE").unwrap_or_else(|_| "?".to_string());
    let only: Vec<String> = std::env::var("H2_ONLY").map(|v| v.split(',').map(str::to_string).collect()).unwrap_or_default();
    // v6 (76): engine arms in one binary, `H2_ARMS=name:K=V;K=V,name2:...`: each
    // arm's variables are set before its run (and the others' cleared); every
    // trial runs each arm once, in an order that rotates by trial.
    let arms: Vec<(String, Vec<(String, String)>)> = std::env::var("H2_ARMS")
        .map(|v| {
            v.split(',')
                .map(|a| {
                    let (n, kv) = a.split_once(':').unwrap_or((a, ""));
                    let kv = kv.split(';').filter(|s| !s.is_empty()).map(|p| p.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).unwrap()).collect();
                    (n.to_string(), kv)
                })
                .collect()
        })
        .unwrap_or_else(|_| vec![(engine.clone(), Vec::new())]);
    let arm_keys: Vec<String> = arms.iter().flat_map(|(_, kv)| kv.iter().map(|(k, _)| k.clone())).collect();
    for name in SCENARIOS.iter().filter(|n| only.is_empty() || only.iter().any(|o| o == *n)) {
        for trial in 1..=trials {
          for i in 0..arms.len() {
            let (arm, kv) = &arms[(i + trial as usize - 1) % arms.len()];
            for k in &arm_keys {
                std::env::remove_var(k);
            }
            for (k, v) in kv {
                std::env::set_var(k, v);
            }
            let engine = arm.clone();
            if name.starts_with("pause-h2-ramp-") {
                ramp_pause_run(name, trial, &engine).await;
                continue;
            }
            if name.starts_with("pause-") {
                pause_run(name, trial, &engine).await;
                continue;
            }
            let origin = if name.starts_with("h1-") {
                TestOrigin::start(scenario(name)).await.unwrap()
            } else {
                let (origin, ca) = TestOrigin::start_tls(scenario(name)).await.unwrap();
                voltget_core::net::tls::test_roots::add_der(ca);
                origin
            };
            let (relay, _) = match bottleneck(name) {
                Some(bn) => shaped_relay(origin.addr(), one_way(name), bn).await,
                None => delay_relay(origin.addr(), one_way(name)).await,
            };
            let url = origin.file_url().replace(&format!(":{}/", origin.addr().port()), &format!(":{}/", relay.port()));
            assert_ne!(url, origin.file_url(), "the download goes through the relay");
            let out = TempFile::new(name);
            let req = DownloadRequest::new(url, &out.0).unwrap();
            let mut cfg = production();
            if name.starts_with("b2-") {
                cfg.start_hints.insert(InterfaceId::new(LINK), 16);
                // `-cap24`/`-rate` were refused before, as the app's history
                // says (`start_held`); `b2-open` never was. `H2_NO_HELD=1`
                // drops it: c17's ramp from the learned level, as a baseline.
                if *name != "b2-open" && std::env::var("H2_NO_HELD").as_deref() != Ok("1") {
                    cfg.start_held.insert(InterfaceId::new(LINK));
                }
            }
            let session = DownloadSession::prepare(req, cfg, vec![iface()]).await.unwrap();
            let start = Instant::now();
            let result = session.run(|_| {}).await;
            let elapsed = start.elapsed();
            let st = origin.stats();
            let size = origin.body().len() as u64;
            let sent = st.body_bytes_sent.load(Ordering::Relaxed);
            let (exact, sha, json) = match &result {
                Ok(s) => {
                    let got = std::fs::read(&out.0).unwrap_or_default();
                    let exact = got == origin.body().as_ref();
                    let sha = hex::encode(Sha256::digest(&got));
                    let b = &s.boost;
                    let w = &b.wire;
                    let j = format!(
                        r#""peak_connections":{},"requests":{},"connections_opened":{},"tail_ms":{},"cuts":{},"cuts_measured":{},"cut_measured_bytes":{},"abandoned_estimate_bytes":{},"redundant_bytes":{},"received_bytes":{},"lease_splits":{},"tail_steals":{},"pace_waits":{},"pace_wait_ms":{},"rate_refusals":{},"conn_refusals":{},"cooldown_refusals":{},"errors":{},"decisions":{:?}"#,
                        b.peak_connections,
                        b.requests,
                        b.connections_opened,
                        b.tail.map_or(-1, |d| d.as_millis() as i64),
                        w.cuts,
                        w.cuts_measured,
                        w.cut_measured_bytes,
                        w.abandoned_estimate_bytes,
                        b.redundant_bytes,
                        w.received_bytes,
                        w.lease_splits,
                        w.tail_steals,
                        b.pace_waits,
                        b.pace_wait_total.as_millis(),
                        b.rate_refusals,
                        b.conn_refusals,
                        b.cooldown_refusals,
                        b.errors,
                        b.decisions.iter().map(|d| format!("{:.2}s {}->{} {:?} {:.1}MB/s", d.at.as_secs_f64(), d.from, d.to, d.why, d.mean_bps.unwrap_or(0.0) / 1e6)).collect::<Vec<_>>().join(" | ")
                    );
                    (exact, sha, j)
                }
                Err(e) => (false, String::new(), format!(r#""error":{:?}"#, e.to_string())),
            };
            let line = format!(
                r#"{{"engine":{engine:?},"scenario":{name:?},"fixture":{:?},"one_way_ms":{},"trial":{trial},"ok":{},"exact":{exact},"sha256":{sha:?},"wall_s":{:.3},"size":{size},"origin_sent":{sent},"origin_wasted":{},"origin_requests":{},"h2_connections":{},"origin_peak":{},"throttled":{},"limit_req_refused":{},"collapsed":{},{json}}}"#,
                if bottleneck(name).is_some() { "v3-bottleneck" } else { "v2-relay" },
                one_way(name).as_millis(),
                result.is_ok(),
                elapsed.as_secs_f64(),
                sent.saturating_sub(size),
                st.total_requests.load(Ordering::Relaxed),
                st.h2_connections.load(Ordering::Relaxed),
                st.peak_concurrency(),
                st.throttled_responses.load(Ordering::Relaxed),
                st.limit_req_refused.load(Ordering::Relaxed),
                st.collapsed_responses.load(Ordering::Relaxed),
            );
            println!("{line}");
            emit(&line);
            tokio::time::sleep(Duration::from_millis(300)).await;
          }
        }
    }
}

/// v4: one pause run. A fixed number of connections (`pin`) download 256 MiB
/// through the relay; 4 s in the run is cancelled, as the app's Pause does
/// (`SessionHandle::cancel`), and every 10 ms for up to 10 s afterwards the
/// origin's sent bytes, the bytes the relay handed to the client, the
/// download's open sockets and whether `run` has returned are sampled. The
/// origin stopping is the requests ending; bytes still handed over after it
/// are what was already queued on the path (`*-bneck`: a 512 KiB queue per
/// connection in front of the client, as a bufferbloated line holds).
async fn pause_run(name: &str, trial: u32, engine: &str) {
    let h2 = name.starts_with("pause-h2");
    let (origin, url) = if h2 {
        let (origin, ca) = TestOrigin::start_tls(scenario(name)).await.unwrap();
        voltget_core::net::tls::test_roots::add_der(ca);
        let url = origin.file_url();
        (origin, url)
    } else {
        let origin = TestOrigin::start(scenario(name)).await.unwrap();
        let url = origin.file_url();
        (origin, url)
    };
    let (relay, _) = match bottleneck(name) {
        Some(bn) => shaped_relay(origin.addr(), one_way(name), bn).await,
        None => delay_relay(origin.addr(), one_way(name)).await,
    };
    let url = url.replace(&format!(":{}/", origin.addr().port()), &format!(":{}/", relay.port()));
    let out = TempFile::new(name);
    let req = DownloadRequest::new(url, &out.0).unwrap();
    let mut cfg = production();
    cfg.pin_connections = pin(name);
    let session = DownloadSession::prepare(req, cfg, vec![iface()]).await.unwrap();
    let handle = session.handle();
    let running = tokio::spawn(session.run(|_| {}));
    tokio::time::sleep(Duration::from_secs(4)).await;
    let st = origin.stats();
    let sent = || st.body_bytes_sent.load(Ordering::Relaxed);
    let delivered = || DELIVERED.load(Ordering::Relaxed);
    let open_before = handle.open_connections();
    let (sent0, del0) = (sent(), delivered());
    let asked = Instant::now();
    handle.cancel();
    let (mut last_sent, mut last_del) = (sent0, del0);
    let (mut sent_stop, mut del_stop) = (Duration::ZERO, Duration::ZERO);
    let (mut returned, mut closed, mut origin_closed) = (None, None, None);
    let mut origin_open_1s = None;
    while asked.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let (s, d) = (sent(), delivered());
        if s > last_sent {
            last_sent = s;
            sent_stop = asked.elapsed();
        }
        if d > last_del {
            last_del = d;
            del_stop = asked.elapsed();
        }
        if returned.is_none() && running.is_finished() {
            returned = Some(asked.elapsed());
        }
        if closed.is_none() && handle.open_connections() == 0 {
            closed = Some(asked.elapsed());
        }
        let origin_open = st.open_connections.load(Ordering::Relaxed);
        if origin_closed.is_none() && origin_open == 0 {
            origin_closed = Some(asked.elapsed());
        }
        if origin_open_1s.is_none() && asked.elapsed() >= Duration::from_secs(1) {
            origin_open_1s = Some(origin_open);
        }
        if returned.is_some() && closed.is_some() && origin_closed.is_some() && asked.elapsed() > del_stop + Duration::from_secs(1) && asked.elapsed() > sent_stop + Duration::from_secs(1) {
            break;
        }
    }
    let result = running.await.unwrap();
    let ms = |d: Option<Duration>| d.map_or(-1, |d| d.as_millis() as i64);
    let line = format!(
        r#"{{"engine":{engine:?},"scenario":{name:?},"fixture":"v4-pause","trial":{trial},"h2":{h2},"pin":{},"open_before":{open_before},"sent_before":{sent0},"cancelled":{},"origin_stop_ms":{},"origin_sent_after":{},"delivered_stop_ms":{},"delivered_after":{},"run_return_ms":{},"sockets_closed_ms":{},"origin_closed_ms":{},"origin_open_at_1s":{},"h2_connections":{},"origin_requests":{}}}"#,
        pin(name).unwrap_or(0),
        matches!(result, Err(voltget_core::error::Error::Cancelled)),
        sent_stop.as_millis(),
        last_sent - sent0,
        del_stop.as_millis(),
        last_del - del0,
        ms(returned),
        ms(closed),
        ms(origin_closed),
        origin_open_1s.map_or(-1, |n| n as i64),
        st.h2_connections.load(Ordering::Relaxed),
        st.total_requests.load(Ordering::Relaxed),
    );
    println!("{line}");
    emit(&line);
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// Range attempts that failed, counted from the engine's own debug event
/// ("range attempt failed", which every failure a worker retries or that
/// ends the download passes through), before and after a pause run's
/// cancel: a Pause must not be charged to the link as failures.
static FAILED_BEFORE: AtomicU64 = AtomicU64::new(0);
static FAILED_AFTER: AtomicU64 = AtomicU64::new(0);
static CANCELLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct CountFailures;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CountFailures {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Message(bool);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}") == "range attempt failed";
                }
            }
        }
        let mut m = Message(false);
        event.record(&mut m);
        if m.0 {
            let n = if CANCELLED.load(Ordering::Relaxed) { &FAILED_AFTER } else { &FAILED_BEFORE };
            n.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn count_failures() {
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::Layer as _;
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let only = tracing_subscriber::filter::Targets::new().with_target("voltget_core::session", tracing::Level::DEBUG);
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(CountFailures.with_filter(only)));
    });
}

/// v7 (77): a Pause while a level step is opening connections. The two slow
/// pauses of the VF4 sittings (n76a r2, n74b r2) both came early, just after
/// the level had doubled (77 understand §1.2). The `h2-perconn-ss` origin
/// behind the 40 ms relay, the download started from a learned 32 without
/// `start_held` (an origin that never refused), so the ramp doubles it to 64
/// about 2 s in. `D` (the name's last part) ms after the relay accepts the
/// leg that brings the client's open connections to 33, the step's first,
/// the run is cancelled as the app's Pause does; then, every 10 ms for up to
/// 10 s: requests reaching the origin (late: after the cancel plus the
/// one-way time and 30 ms, so sent after the cancel), the bytes the origin
/// sent and the relay handed over, the client's connections still open at
/// the relay and how each one ended (FIN or reset). Then the same download is
/// resumed to its end and compared byte for byte.
async fn ramp_pause_run(name: &str, trial: u32, engine: &str) {
    use voltget_core::session::DownloadSummary;
    count_failures();
    let after = Duration::from_millis(name.rsplit('-').next().and_then(|d| d.parse().ok()).expect("pause-h2-ramp-<ms>"));
    let (origin, ca) = TestOrigin::start_tls(scenario(name)).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let way = one_way(name);
    let (relay, legs) = delay_relay(origin.addr(), way).await;
    let url = origin.file_url().replace(&format!(":{}/", origin.addr().port()), &format!(":{}/", relay.port()));
    let out = TempFile::new(name);
    let cfg = || {
        let mut c = production();
        c.start_hints.insert(InterfaceId::new(LINK), 32);
        // The app's progress interval (`CoreConfig::progress_interval`).
        c.telemetry_interval = Duration::from_millis(250);
        c
    };
    CANCELLED.store(false, Ordering::Relaxed);
    let (failed_before0, failed_after0) = (FAILED_BEFORE.load(Ordering::Relaxed), FAILED_AFTER.load(Ordering::Relaxed));
    let session = DownloadSession::prepare(DownloadRequest::new(url.clone(), &out.0).unwrap(), cfg(), vec![iface()]).await.unwrap();
    let handle = session.handle();
    let start = Instant::now();
    // When the link's target first went above 32, as the run reported it
    // (a tick late at most): a cross-check that the trigger was the step's.
    let step_at = Arc::new(AtomicU64::new(0));
    let seen = step_at.clone();
    let running = tokio::spawn(session.run(move |s| {
        if s.boost.target_connections > 32 && seen.load(Ordering::Relaxed) == 0 {
            seen.store(start.elapsed().as_millis() as u64 + 1, Ordering::Relaxed);
        }
    }));
    let trigger = loop {
        let accepted = legs.accept.notified();
        tokio::pin!(accepted);
        accepted.as_mut().enable();
        if legs.open.load(Ordering::Relaxed) > 32 {
            break Some(start.elapsed());
        }
        if start.elapsed() > Duration::from_secs(20) || running.is_finished() {
            break None;
        }
        let _ = tokio::time::timeout(Duration::from_millis(50), accepted).await;
    };
    if !after.is_zero() {
        tokio::time::sleep(after).await;
    }
    let st = origin.stats();
    let sent = || st.body_bytes_sent.load(Ordering::Relaxed);
    let delivered = || legs.delivered.load(Ordering::Relaxed);
    let requests = || st.total_requests.load(Ordering::Relaxed);
    let ended = || (legs.fin.load(Ordering::Relaxed), legs.rst.load(Ordering::Relaxed), legs.by_origin.load(Ordering::Relaxed));
    let (open_before, legs_before, accepted0) = (handle.open_connections(), legs.open.load(Ordering::Relaxed), legs.accepted.load(Ordering::Relaxed));
    let (sent0, del0, req0, ended0) = (sent(), delivered(), requests(), ended());
    let asked = Instant::now();
    let cancel_at = start.elapsed();
    CANCELLED.store(true, Ordering::Relaxed);
    handle.cancel();
    let settle = way + Duration::from_millis(30);
    let (mut last_sent, mut last_del, mut last_req) = (sent0, del0, req0);
    let (mut sent_stop, mut del_stop, mut req_stop) = (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    let mut req_settled = None;
    let (mut returned, mut closed, mut legs_closed, mut origin_closed) = (None, None, None, None);
    while asked.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let (s, d, r) = (sent(), delivered(), requests());
        let now = asked.elapsed();
        if s > last_sent {
            (last_sent, sent_stop) = (s, now);
        }
        if d > last_del {
            (last_del, del_stop) = (d, now);
        }
        if r > last_req {
            (last_req, req_stop) = (r, now);
        }
        if req_settled.is_none() && now >= settle {
            req_settled = Some(r);
        }
        if returned.is_none() && running.is_finished() {
            returned = Some(now);
        }
        if closed.is_none() && handle.open_connections() == 0 {
            closed = Some(now);
        }
        if legs_closed.is_none() && legs.open.load(Ordering::Relaxed) == 0 {
            legs_closed = Some(now);
        }
        if origin_closed.is_none() && st.open_connections.load(Ordering::Relaxed) == 0 {
            origin_closed = Some(now);
        }
        let quiet = now > del_stop + Duration::from_secs(1) && now > sent_stop + Duration::from_secs(1);
        if returned.is_some() && closed.is_some() && legs_closed.is_some() && origin_closed.is_some() && quiet {
            break;
        }
    }
    let result = running.await.unwrap();
    let (failed_before, failed_after) = (FAILED_BEFORE.load(Ordering::Relaxed) - failed_before0, FAILED_AFTER.load(Ordering::Relaxed) - failed_after0);
    let learned = handle.learned();
    let level = learned.as_ref().and_then(|l| l.levels.get(&InterfaceId::new(LINK)));
    let (fin, rst, by_origin) = ended();
    let legs_open_left = legs.open.load(Ordering::Relaxed);
    let accepted_after = legs.accepted.load(Ordering::Relaxed) - accepted0;
    let req_end = requests();
    CANCELLED.store(false, Ordering::Relaxed);

    // Resumed to its end, from what the paused run left.
    let session = DownloadSession::prepare(DownloadRequest::new(url, &out.0).unwrap(), cfg(), vec![iface()]).await.unwrap();
    let restored = session.restored_bytes();
    let began = Instant::now();
    let resumed: Option<voltget_core::Result<DownloadSummary>> = tokio::time::timeout(Duration::from_secs(90), session.run(|_| {})).await.ok();
    let resume_s = began.elapsed().as_secs_f64();
    let got = std::fs::read(&out.0).unwrap_or_default();
    let exact = matches!(resumed, Some(Ok(_))) && got == origin.body().as_ref();
    let sha = hex::encode(Sha256::digest(&got));
    let resume_error = match &resumed {
        Some(Err(e)) => e.to_string(),
        None => "timed out".to_string(),
        Some(Ok(_)) => String::new(),
    };

    let ms = |d: Option<Duration>| d.map_or(-1, |d| d.as_millis() as i64);
    let line = format!(
        r#"{{"engine":{engine:?},"scenario":{name:?},"fixture":"v7-ramp-pause","trial":{trial},"one_way_ms":{},"after_ms":{},"trigger_ms":{},"cancel_ms":{},"step_seen_ms":{},"open_before":{open_before},"legs_before":{legs_before},"sent_before":{sent0},"requests_before":{req0},"cancelled":{},"requests_after":{},"requests_late":{},"last_request_ms":{},"origin_stop_ms":{},"origin_sent_after":{},"delivered_stop_ms":{},"delivered_after":{},"run_return_ms":{},"sockets_closed_ms":{},"legs_closed_ms":{},"legs_open_left":{legs_open_left},"legs_fin":{},"legs_rst":{},"legs_by_origin":{},"legs_accepted_after":{accepted_after},"origin_closed_ms":{},"failed_before":{failed_before},"failed_after":{failed_after},"learned_connections":{},"learned_judged":{},"learned_refused_above":{},"learned_throttled":{},"restored":{restored},"resume_s":{resume_s:.3},"exact":{exact},"sha256":{sha:?},"resume_error":{resume_error:?},"h2_connections":{},"origin_requests":{}}}"#,
        way.as_millis(),
        after.as_millis(),
        ms(trigger),
        cancel_at.as_millis(),
        step_at.load(Ordering::Relaxed) as i64 - 1,
        matches!(result, Err(voltget_core::error::Error::Cancelled)),
        req_end - req0,
        req_end - req_settled.unwrap_or(req0),
        if req_end > req0 { req_stop.as_millis() as i64 } else { -1 },
        sent_stop.as_millis(),
        last_sent - sent0,
        del_stop.as_millis(),
        last_del - del0,
        ms(returned),
        ms(closed),
        ms(legs_closed),
        fin - ended0.0,
        rst - ended0.1,
        by_origin - ended0.2,
        ms(origin_closed),
        level.map_or(-1, |l| l.connections as i64),
        level.map_or(-1, |l| l.levels_judged as i64),
        level.and_then(|l| l.refused_above).map_or(-1, |n| n as i64),
        learned.as_ref().is_some_and(|l| l.throttled),
        st.h2_connections.load(Ordering::Relaxed),
        st.total_requests.load(Ordering::Relaxed),
    );
    println!("{line}");
    emit(&line);
    tokio::time::sleep(Duration::from_millis(300)).await;
}
