// SPDX-License-Identifier: AGPL-3.0-only
//! HTTP/3 connections (RC2): how QUIC connections are made and used.
//!
//! The V2 campaign's S5 (`dl.google.com`, HTTP/3 on) found two things the
//! existing HTTP/3 tests did not cover:
//!
//! * every connection waited out a QUIC handshake to each address in turn,
//!   3 s each, before trying the next: 3–6 s of nothing when the first
//!   addresses did not answer over UDP;
//! * all QUIC connections of an adapter shared one UDP socket, and once
//!   eight were streaming no new handshake completed: Volt Boost's 16, 24 and
//!   36 "connections" were workers waiting on handshakes beside the same
//!   eight QUIC connections.
//!
//! These tests hold the engine to: one QUIC connection per concurrent
//! request (never streams riding another connection), new handshakes that
//! complete while others stream, and an exact file.
#![cfg(feature = "test-trust-roots")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn link(id: u32) -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: id,
        name: format!("Link{id}"),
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
impl TempFile {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-h3c-{tag}-{}-{nanos}.bin", std::process::id())))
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

async fn h3_origin(b: Behaviour) -> TestOrigin {
    let (origin, ca) = TestOrigin::start_tls_h3(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    origin
}

fn cfg() -> SessionConfig {
    let mut c = SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(100), ..SessionConfig::default() };
    c.client.http3 = true;
    c
}

fn count(a: &AtomicU64) -> u64 {
    a.load(Ordering::Relaxed)
}

async fn download(origin: &TestOrigin, cfg: SessionConfig, id: u32, tag: &str) -> (DownloadSummary, Duration, bool) {
    let out = TempFile::new(tag);
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, link(id)).await.unwrap();
    let started = Instant::now();
    let summary = session.run(|_| {}).await.expect("download completes");
    let elapsed = started.elapsed();
    let exact = std::fs::read(&out.0).unwrap() == origin.body().as_ref();
    (summary, elapsed, exact)
}

/// One test at a time: a QUIC handshake gets 300 ms before the connection goes
/// over TCP, and tests racing each other for a slow processor lose that race.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Each response is held to 1.5 MB/s, so Volt Boost climbs past eight
/// connections. Every concurrent request must have had its own QUIC
/// connection, and the connections made after the first eight must have
/// carried requests too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_connection_above_eight_is_its_own_working_quic_connection() {
    let _one = ONE.lock().await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random((96 * MIB) as usize));
    b.throttle_bps = Some(3 * MIB / 2);
    let origin = h3_origin(b).await;
    let (summary, elapsed, exact) = download(&origin, cfg(), 9501, "above-eight").await;
    let st = origin.stats();
    let (h3_conns, h3_reqs, all) = (count(&st.h3_connections), count(&st.h3_requests), count(&st.total_requests));
    let peak = st.peak_concurrency();
    let peak_level = summary.boost.decisions.iter().map(|d| d.to).max().unwrap_or(0);
    println!(
        "h3: {:.2} s, QUIC connections {h3_conns}, h3 requests {h3_reqs} of {all}, server peak concurrency {peak}, peak level {peak_level}",
        elapsed.as_secs_f64()
    );
    assert!(exact, "exact file over HTTP/3");
    assert!(peak_level > 8, "the scenario needs Volt Boost above eight: {:?}", summary.boost.decisions);
    assert!(peak > 8, "more than eight responses at once over HTTP/3: peak {peak}");
    assert!(h3_conns > 8, "the connections made after the first eight: {h3_conns} QUIC connections");
    // Never two responses flowing together on one connection, by the
    // origin's own record of each body (RC1 on V2's S5 path ran 36 requests
    // over 8 connections). A connection whose response the client cut is
    // asked again at once, and the origin writes the cut one until it sees
    // the cancel: 11-13 ms here (81). Two requests sharing one connection
    // flow together for whole responses, seconds at 1.5 MB/s. Until 81 this
    // was the peak against the QUIC connections plus one, which counts every
    // protocol (the start of the file goes over TCP before HTTP/3 is known)
    // and every cut body until the origin drops it: 17 over 15 with no
    // stream ever sharing a connection.
    const CANCEL_SEEN: Duration = Duration::from_millis(100);
    let mut on_conn: std::collections::BTreeMap<u64, Vec<(Instant, Instant)>> = Default::default();
    for s in st.spans() {
        if let (Some(first), Some(last)) = (s.first_byte, s.last_byte) {
            on_conn.entry(s.conn).or_default().push((first, last));
        }
    }
    for (conn, bodies) in &on_conn {
        for (i, a) in bodies.iter().enumerate() {
            for b in &bodies[i + 1..] {
                let together = a.1.min(b.1).saturating_duration_since(a.0.max(b.0));
                assert!(together < CANCEL_SEEN, "two responses flowed together for {together:?} on connection {conn}: streams shared it");
            }
        }
    }
}

/// When the first MiB was committed, from the snapshots.
async fn time_to_first_mib(origin: &TestOrigin, cfg: SessionConfig, id: u32, tag: &str) -> (Duration, Duration, bool) {
    let out = TempFile::new(tag);
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, link(id)).await.unwrap();
    let started = Instant::now();
    let first: Arc<std::sync::Mutex<Option<Duration>>> = Arc::default();
    let seen = first.clone();
    session
        .run(move |s| {
            let mut f = seen.lock().unwrap();
            if f.is_none() && s.committed_bytes >= MIB {
                *f = Some(started.elapsed());
            }
        })
        .await
        .expect("download completes");
    let total = started.elapsed();
    let exact = std::fs::read(&out.0).unwrap() == origin.body().as_ref();
    let first = first.lock().unwrap().unwrap_or(total);
    (first, total, exact)
}

/// The origin offers HTTP/3 on a port where nothing ever answers (UDP
/// dropped silently, no ICMP): every new connection's handshake would hang.
/// The download must not wait a handshake timeout per connection: TCP after
/// the head start, and HTTP/3 given up for the origin once the one probe
/// failed. RC1: no byte for 3 s (every first-wave connection waited
/// `H3_CONNECT_TIMEOUT`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quic_port_that_never_answers_costs_a_head_start_not_a_timeout() {
    let _one = ONE.lock().await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random((24 * MIB) as usize));
    b.throttle_bps = Some(4 * MIB);
    let origin = h3_origin(b).await;
    let hole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    origin.advertise_h3_port(Some(hole.local_addr().unwrap().port()));
    let (first, total, exact) = time_to_first_mib(&origin, cfg(), 9502, "blackhole").await;
    println!("blackhole: first MiB at {:.2} s, done in {:.2} s", first.as_secs_f64(), total.as_secs_f64());
    assert!(exact);
    assert_eq!(count(&origin.stats().h3_requests), 0, "nothing answered over HTTP/3");
    assert!(first < Duration::from_millis(1500), "waited {first:?} for the first MiB: a handshake timeout, not a head start");
    // Given up for the origin: the next download does not try again.
    let (first, _, exact) = time_to_first_mib(&origin, cfg(), 9502, "blackhole-again").await;
    assert!(exact);
    assert!(first < Duration::from_millis(1500), "{first:?}");
    drop(hole);
}

/// A UDP relay that delays the first [`SLOW_DATAGRAMS`] datagrams of every
/// client flow `delay` each way (its handshake) and then forwards at once,
/// with a socket of its own towards the origin for each flow, and a count of
/// those flows: each is one QUIC handshake attempt from the client. A slow
/// handshake on an otherwise fast path: the transfer that follows is not
/// what is under test.
async fn delay_relay(origin: std::net::SocketAddr, delay: Duration) -> (u16, Arc<AtomicU64>) {
    let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let port = front.local_addr().unwrap().port();
    let flows = Arc::new(AtomicU64::new(0));
    let counted = flows.clone();
    tokio::spawn(async move {
        let mut peers: std::collections::HashMap<std::net::SocketAddr, tokio::sync::mpsc::UnboundedSender<Vec<u8>>> = Default::default();
        let mut buf = vec![0u8; 65_536];
        loop {
            let Ok((n, peer)) = front.recv_from(&mut buf).await else { continue };
            let up = peers.entry(peer).or_insert_with(|| {
                counted.fetch_add(1, Ordering::Relaxed);
                let back = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").and_then(|s| {
                    s.set_nonblocking(true)?;
                    s.connect(origin)?;
                    tokio::net::UdpSocket::from_std(s)
                }).unwrap());
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
                let to_origin = back.clone();
                tokio::spawn(async move {
                    let mut sent = 0;
                    while let Some(d) = rx.recv().await {
                        sent += 1;
                        if sent > SLOW_DATAGRAMS {
                            let _ = to_origin.send(&d).await;
                            continue;
                        }
                        let b = to_origin.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(delay).await;
                            let _ = b.send(&d).await;
                        });
                    }
                });
                let f = front.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65_536];
                    let mut sent = 0;
                    while let Ok(n) = back.recv(&mut buf).await {
                        sent += 1;
                        if sent > SLOW_DATAGRAMS {
                            let _ = f.send_to(&buf[..n], peer).await;
                            continue;
                        }
                        let (f, d) = (f.clone(), buf[..n].to_vec());
                        tokio::spawn(async move {
                            tokio::time::sleep(delay).await;
                            let _ = f.send_to(&d, peer).await;
                        });
                    }
                });
                tx
            });
            let _ = up.send(buf[..n].to_vec());
        }
    });
    (port, flows)
}

/// How many datagrams of each flow, each way, the relay delays.
const SLOW_DATAGRAMS: u32 = 12;

/// QUIC answers, but its handshake takes longer than the head start (its
/// datagrams 250 ms late each way). The first connections go over TCP; the
/// handshakes carry on in the background and are adopted as they complete,
/// and the download moves to HTTP/3 from there. Never a wave of handshakes
/// abandoned: RC1 had every waiting connection wait its own out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_quic_handshake_starts_on_tcp_and_moves_to_http3() {
    let _one = ONE.lock().await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random((64 * MIB) as usize));
    b.throttle_bps = Some(2 * MIB);
    let origin = h3_origin(b).await;
    let h3 = std::net::SocketAddr::from(([127, 0, 0, 1], origin.h3_port().unwrap()));
    let (port, flows) = delay_relay(h3, Duration::from_millis(250)).await;
    origin.advertise_h3_port(Some(port));
    let (first, total, exact) = time_to_first_mib(&origin, cfg(), 9503, "slow-handshake").await;
    let st = origin.stats();
    let (h3_reqs, all, attempts) = (count(&st.h3_requests), count(&st.total_requests), flows.load(Ordering::Relaxed));
    println!(
        "slow handshake: first MiB at {:.2} s, done in {:.2} s, h3 requests {h3_reqs} of {all}, QUIC handshakes started {attempts}, QUIC connections {}",
        first.as_secs_f64(),
        total.as_secs_f64(),
        count(&st.h3_connections)
    );
    assert!(exact);
    assert!(first < Duration::from_millis(1500), "the start waited on QUIC: {first:?}");
    // The first wave of eight is over TCP. A file that ends before it needs a
    // further request has none to move; every one it does make goes over QUIC.
    assert!(h3_reqs > 0 || all <= 8, "QUIC answered: the download must have moved to HTTP/3 ({h3_reqs} of {all})");
    // One handshake at a time in the background, each one adopted: never
    // a wave of handshakes abandoned by the connections that waited on them.
    let made = count(&st.h3_connections);
    assert!(made >= 1, "the handshake carried on in the background must complete");
    assert!(attempts <= made + 3, "{attempts} QUIC handshakes started for {made} connections made");
}
