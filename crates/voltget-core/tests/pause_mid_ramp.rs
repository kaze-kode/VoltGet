// SPDX-License-Identifier: AGPL-3.0-only
//! A Pause while Volt Boost is opening a level step's connections (77).
//!
//! The two slow pauses of the VF4 sittings (n76a r2, n74b r2) both came just
//! after the level had doubled. While a step opens its connections, a Pause
//! used to let every connection whose handshake finished in the next 200 ms
//! (the workers' tick) send its request anyway: nothing checked the stop
//! between the handshake and the request. `h2_fixture`'s `pause-h2-ramp-0`
//! measured 28-29 requests reaching the origin after the cancel, the last
//! 160-166 ms after it. And the connections a Pause closed were HTTP/2 dispatchers:
//! hyper's task that owns the socket closed only when h2 found nothing left
//! on it, gracefully.
//!
//! The origin of `h2_fixture`'s `h2-perconn-ss` (more connections keep paying,
//! each earning its speed as TCP does) behind a 40 ms relay that counts the
//! client's TCP connections, the download started from a learned 32 (an
//! origin that never refused), so the ramp doubles it to 64 about 2 s in. The
//! run is cancelled as the app's Pause does, 0 and 300 ms after the step's
//! first connection reaches the relay. Then:
//! - no request reaches the origin later than the cancel plus the one-way
//!   time and a margin (a request sent before the cancel is still crossing);
//! - every connection of the client's is closed, the origin stops sending
//!   and nothing more is handed to the client within a bound;
//! - no range attempt is counted as failed after the cancel, and the level
//!   the paused run leaves to learn from is not lowered or marked refused;
//! - the download resumes to its end, byte-exact.
//!
//! Bounds are generous (a loaded machine), the measured values far inside
//! them are printed. About 17 s.

// TLS with the test CA (`net::tls::test_roots`), which exists only with the feature.
#![cfg(feature = "test-trust-roots")]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
const LINK: u32 = 977;
const ONE_WAY: Duration = Duration::from_millis(40);

/// The client's TCP connections as the relay sees them, and what it handed
/// the client.
#[derive(Default)]
struct Legs {
    open: AtomicU64,
    fin: AtomicU64,
    rst: AtomicU64,
    delivered: AtomicU64,
    accept: tokio::sync::Notify,
}

/// A relay delaying every byte by [`ONE_WAY`] each way (an 80 ms round
/// trip), TLS end to end through it.
async fn relay(origin: SocketAddr) -> (SocketAddr, Arc<Legs>) {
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
            seen.open.fetch_add(1, Ordering::Relaxed);
            seen.accept.notify_waiters();
            let (cr, cw) = c.into_split();
            let (sr, sw) = s.into_split();
            tokio::spawn(pipe(cr, sw, false, seen.clone()));
            tokio::spawn(pipe(sr, cw, true, seen.clone()));
        }
    });
    (addr, legs)
}

async fn pipe(mut r: OwnedReadHalf, mut w: OwnedWriteHalf, to_client: bool, legs: Arc<Legs>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let counted = legs.clone();
    let writer = tokio::spawn(async move {
        while let Some((at, buf)) = rx.recv().await {
            tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
            if w.write_all(&buf).await.is_err() {
                break;
            }
            if to_client {
                counted.delivered.fetch_add(buf.len() as u64, Ordering::Relaxed);
            }
        }
        let _ = w.shutdown().await;
    });
    let mut buf = vec![0u8; 64 * 1024];
    // Reading the client's side: how it ended is how its connection ended.
    let ended = loop {
        match r.read(&mut buf).await {
            Ok(0) => break Some(&legs.fin),
            Err(_) => break Some(&legs.rst),
            Ok(n) => {
                if tx.send((Instant::now() + ONE_WAY, buf[..n].to_vec())).is_err() {
                    break None;
                }
            }
        }
    };
    if !to_client {
        if let Some(n) = ended {
            n.fetch_add(1, Ordering::Relaxed);
        }
        legs.open.fetch_sub(1, Ordering::Relaxed);
    }
    drop(tx);
    let _ = writer.await;
}

/// Range attempts that failed after the cancel, from the engine's own debug
/// event ("range attempt failed", which every failure a worker retries or
/// that ends the download passes through).
static CANCELLED: AtomicBool = AtomicBool::new(false);
static FAILED_AFTER: AtomicU64 = AtomicU64::new(0);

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
        if m.0 && CANCELLED.load(Ordering::Relaxed) {
            FAILED_AFTER.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn iface() -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(LINK),
        ipv6_if_index: LINK,
        name: "RampLink".to_string(),
        description: "synthetic test adapter on 127.0.0.1".to_string(),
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
        Self(std::env::temp_dir().join(format!("voltget-midramp-{tag}-{}.bin", std::process::id())))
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

/// The app's: Volt Boost Auto, from a learned 32 for this link (an origin
/// that never refused, so no `start_held`), progress every 250 ms.
fn config() -> SessionConfig {
    let mut c = SessionConfig { boost: BoostMode::Auto, ..SessionConfig::default() };
    c.permits = ConnectionPermits::new(c.limits);
    c.start_hints.insert(InterfaceId::new(LINK), 32);
    c.telemetry_interval = Duration::from_millis(250);
    c
}

async fn pause_after_step(after: Duration) {
    let mut b = Behaviour::serving(Behaviour::pseudo_random((64 * MIB) as usize));
    b.throttle_bps = Some(384 * 1024);
    b.slow_start = Some((24 * 1024, Duration::from_millis(250)));
    b.response_delay = Some(Duration::from_millis(25));
    b.connection_setup = Some(Duration::from_millis(30));
    let (origin, ca) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let (relay, legs) = relay(origin.addr()).await;
    let url = origin.file_url().replace(&format!(":{}/", origin.addr().port()), &format!(":{}/", relay.port()));
    let out = TempFile::new(&after.as_millis().to_string());

    let session = DownloadSession::prepare(DownloadRequest::new(url.clone(), &out.0).unwrap(), config(), vec![iface()]).await.unwrap();
    let handle = session.handle();
    let running = tokio::spawn(session.run(|_| {}));
    // The step's first connection: the one that brings the client's open
    // connections above the learned 32.
    let start = Instant::now();
    loop {
        let accepted = legs.accept.notified();
        tokio::pin!(accepted);
        accepted.as_mut().enable();
        if legs.open.load(Ordering::Relaxed) > 32 {
            break;
        }
        assert!(!running.is_finished(), "the download ended before its level stepped above 32");
        assert!(start.elapsed() < Duration::from_secs(15), "the level never stepped above 32");
        let _ = tokio::time::timeout(Duration::from_millis(50), accepted).await;
    }
    let stepped = start.elapsed();
    if !after.is_zero() {
        tokio::time::sleep(after).await;
    }

    let st = origin.stats();
    let requests = || st.total_requests.load(Ordering::Relaxed);
    let sent = || st.body_bytes_sent.load(Ordering::Relaxed);
    let delivered = || legs.delivered.load(Ordering::Relaxed);
    let open_at_cancel = legs.open.load(Ordering::Relaxed);
    let (fin0, rst0) = (legs.fin.load(Ordering::Relaxed), legs.rst.load(Ordering::Relaxed));
    let req0 = requests();
    CANCELLED.store(true, Ordering::Relaxed);
    let asked = Instant::now();
    handle.cancel();

    // A request sent before the cancel reaches the origin within the
    // one-way time; the margin is for a loaded machine's timers.
    let crossing = ONE_WAY + Duration::from_millis(80);
    let (mut req_crossed, mut last_req, mut req_at) = (None, req0, None);
    let (mut last_sent, mut sent_at) = (sent(), None);
    let (mut last_del, mut del_at) = (delivered(), None);
    let (mut closed_at, mut returned_at) = (None, None);
    while asked.elapsed() < Duration::from_millis(1500) {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let now = asked.elapsed();
        let (r, s, d) = (requests(), sent(), delivered());
        if req_crossed.is_none() && now >= crossing {
            req_crossed = Some(r);
        }
        if r > last_req {
            (last_req, req_at) = (r, Some(now));
        }
        if s > last_sent {
            (last_sent, sent_at) = (s, Some(now));
        }
        if d > last_del {
            (last_del, del_at) = (d, Some(now));
        }
        if closed_at.is_none() && legs.open.load(Ordering::Relaxed) == 0 {
            closed_at = Some(now);
        }
        if returned_at.is_none() && running.is_finished() {
            returned_at = Some(now);
        }
    }
    let result = running.await.unwrap();
    CANCELLED.store(false, Ordering::Relaxed);
    let late = last_req - req_crossed.unwrap_or(req0);
    let learned = handle.learned();
    let level = learned.as_ref().and_then(|l| l.levels.get(&InterfaceId::new(LINK)).cloned());
    eprintln!(
        "pause {} ms after the step (at {:.2} s, {open_at_cancel} connections open): {} requests after the cancel, {late} later than {} ms, last at {:?}; \
         origin stopped at {:?}, delivered until {:?}; connections closed at {:?} ({} FIN, {} RST); run returned at {:?}; \
         {} range attempts failed after it; learned {:?}",
        after.as_millis(),
        stepped.as_secs_f64(),
        last_req - req0,
        crossing.as_millis(),
        req_at,
        sent_at,
        del_at,
        closed_at,
        legs.fin.load(Ordering::Relaxed) - fin0,
        legs.rst.load(Ordering::Relaxed) - rst0,
        returned_at,
        FAILED_AFTER.load(Ordering::Relaxed),
        level.as_ref().map(|l| (l.connections, l.levels_judged, l.refused_above)),
    );

    assert!(matches!(result, Err(voltget_core::Error::Cancelled)), "the paused run ended {result:?}");
    assert_eq!(late, 0, "{late} requests reached the origin after the cancel had been seen ({} ms in)", crossing.as_millis());
    let bound = Duration::from_millis(1000);
    let closed = closed_at.expect("a connection of the client's outlived the pause by 1.5 s");
    assert!(closed <= bound, "the client's connections closed {closed:?} after the cancel");
    assert!(sent_at.is_none_or(|t| t <= bound), "the origin was still sending {sent_at:?} after the cancel");
    assert!(del_at.is_none_or(|t| t <= bound), "bytes reached the client {del_at:?} after the cancel");
    assert_eq!(FAILED_AFTER.swap(0, Ordering::Relaxed), 0, "the pause was counted as failed range attempts");
    // The paused run's level, for the next download from this origin: not
    // below where it started, and not marked refused.
    let learned = learned.expect("a paused run leaves its learning");
    assert!(!learned.throttled, "the pause marked the origin as having refused");
    if let Some(l) = &level {
        assert!(l.connections >= 32 && l.refused_above.is_none(), "the pause lowered the learned level: {l:?}");
    }

    // Resumed to its end: every byte as the origin has it. Pinned at 64 to
    // be quick; the level has no part in what is checked.
    let mut cfg = config();
    cfg.pin_connections = Some(64);
    let session = DownloadSession::prepare(DownloadRequest::new(url, &out.0).unwrap(), cfg, vec![iface()]).await.unwrap();
    assert!(session.restored_bytes() > 0, "the pause left nothing to resume from");
    tokio::time::timeout(Duration::from_secs(30), session.run(|_| {})).await.expect("the resume finished").expect("the resume succeeded");
    assert!(std::fs::read(&out.0).unwrap() == origin.body().as_ref(), "the resumed file differs from the origin's");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_while_a_step_opens_connections_sends_nothing_more_and_closes_them() {
    {
        use tracing_subscriber::layer::SubscriberExt as _;
        use tracing_subscriber::Layer as _;
        let only = tracing_subscriber::filter::Targets::new().with_target("voltget_core::session", tracing::Level::DEBUG);
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(CountFailures.with_filter(only))).expect("one subscriber per test binary");
    }
    // While the step's connections are still in their handshakes, and once
    // they are carrying requests in slow start.
    for after in [0, 300] {
        pause_after_step(Duration::from_millis(after)).await;
    }
}
