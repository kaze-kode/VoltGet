// SPDX-License-Identifier: AGPL-3.0-only
//! HTTP/3 proven from VoltGet's own side (ENG-047, D2 H1–H4).
//!
//! Every claim here comes from the client: the protocol log it writes for
//! each QUIC connection (ALPN `h3`, QUIC version 1, the connection's
//! identity), the HTTP/3 request count its clients keep, and the transfer
//! report's per-connection protocol. The origin's own counters are only
//! checked against those, never used as the evidence. Enabling the setting
//! proves nothing: a download that could have used HTTP/3 and did not is a
//! failure here.
#![cfg(feature = "test-trust-roots")]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tracing_subscriber::prelude::*;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::limiter::{RateLimiter, RateLimits};
use voltget_core::net::HttpVersion;
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{ConnectionReport, DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_testserver::{Behaviour, QuicOffer, TestOrigin};

const MIB: usize = 1024 * 1024;

// ---- the client's log --------------------------------------------------------

#[derive(Debug, Clone)]
struct Line {
    message: String,
    fields: Vec<(String, String)>,
}

impl Line {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<Line>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct V<'a>(&'a mut String, &'a mut Vec<(String, String)>);
        impl tracing::field::Visit for V<'_> {
            fn record_debug(&mut self, f: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if f.name() == "message" {
                    *self.0 = format!("{value:?}");
                } else {
                    self.1.push((f.name().to_string(), format!("{value:?}").trim_matches('"').to_string()));
                }
            }
        }
        let mut line = Line { message: String::new(), fields: Vec::new() };
        event.record(&mut V(&mut line.message, &mut line.fields));
        self.0.lock().unwrap().push(line);
    }
}

/// The log of this test binary, from voltget-core's network layer.
fn log() -> &'static Capture {
    static LOG: OnceLock<Capture> = OnceLock::new();
    LOG.get_or_init(|| {
        let capture = Capture::default();
        let only = tracing_subscriber::filter::Targets::new().with_target("voltget_core::net", tracing::Level::DEBUG);
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(capture.clone().with_filter(only))).unwrap();
        capture
    })
}

/// The protocol log's "HTTP/3 connection established" lines for `adapter`.
fn established(adapter: &str) -> Vec<Line> {
    log().0.lock().unwrap().iter().filter(|l| l.message == "HTTP/3 connection established" && l.field("adapter") == Some(adapter)).cloned().collect()
}

// ---- set-up --------------------------------------------------------------------

fn adapter(id: u32, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: id,
        name: format!("Link{id}"),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec![ip.parse().unwrap()],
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
        Self(std::env::temp_dir().join(format!("voltget-h3e-{tag}-{}.bin", std::process::id())))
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

async fn download(origin: &TestOrigin, cfg: SessionConfig, links: Vec<Arc<NetInterface>>, tag: &str) -> (DownloadSummary, bool) {
    let out = TempFile::new(tag);
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let summary = DownloadSession::prepare(req, cfg, links).await.unwrap().run(|_| {}).await.expect("download completes");
    let exact = std::fs::read(&summary.destination).unwrap() == origin.body().as_ref();
    (summary, exact)
}

/// A first, small download over TCP on each adapter: the origin's `Alt-Svc`
/// is learned, so the download under test can use HTTP/3 from its probe on.
async fn learn(origin: &TestOrigin, links: &[Arc<NetInterface>], tag: &str) {
    for l in links {
        let out = TempFile::new(&format!("{tag}-learn-{}", l.id));
        let mut req = DownloadRequest::new(format!("{}?learn", origin.file_url()), &out.0).unwrap();
        req.allow_origin_file_name = false;
        let mut c = cfg();
        c.boost = BoostMode::SingleConnection;
        let _ = DownloadSession::prepare(req, c, vec![l.clone()]).await.unwrap().run(|_| {}).await;
    }
}

fn h3_connections(s: &DownloadSummary) -> Vec<&ConnectionReport> {
    s.boost.transfer.connections.iter().filter(|c| c.protocol == HttpVersion::Http3).collect()
}

// ---- 5c: a QUIC side that cannot agree ----------------------------------------

/// ENG-047 (D2 draft: "ALPN/version mismatch handled and reported"): an
/// origin that advertises HTTP/3 and whose QUIC side cannot agree with this
/// client, offering another application protocol or only another QUIC
/// version, is downloaded over TCP, exact, without waiting out a timeout. The
/// log says HTTP/3 was unavailable and why, no QUIC connection is logged as
/// established, and no range is reported as HTTP/3.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quic_side_that_cannot_agree_falls_back_to_tcp_and_says_why() {
    let cases = [
        ("alpn", QuicOffer { alpn: vec![b"hq-interop".to_vec()], versions: None }),
        // QUIC draft-29 only: this client offers version 1 and follows no
        // version negotiation.
        ("version", QuicOffer { alpn: vec![b"h3".to_vec()], versions: Some(vec![0xff00_001d]) }),
    ];
    for (i, (what, offer)) in cases.into_iter().enumerate() {
        let (origin, ca) = TestOrigin::start_tls_h3_offering(Behaviour::serving(Behaviour::pseudo_random(4 * MIB)), offer).await.unwrap();
        voltget_core::net::tls::test_roots::add_der(ca);
        // Names of their own: the log is one for the whole program, and it is read by adapter name.
        let link = adapter(9610 + i as u32, "127.0.0.1");
        learn(&origin, std::slice::from_ref(&link), &format!("mismatch-{what}")).await;
        let began = Instant::now();
        let (summary, exact) = download(&origin, cfg(), vec![link.clone()], &format!("mismatch-{what}")).await;
        let took = began.elapsed();
        assert!(exact, "{what}: not the origin's bytes");
        assert!(!summary.boost.transfer.connections.is_empty(), "{what}: no connection reported");
        assert!(h3_connections(&summary).is_empty(), "{what}: a range was reported as HTTP/3");
        assert!(established(&link.name).is_empty(), "{what}: a QUIC connection was logged as established");
        let said: Vec<Line> = log()
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.message == "HTTP/3 unavailable; using TCP" && l.field("adapter") == Some(link.name.as_str()))
            .cloned()
            .collect();
        assert!(!said.is_empty(), "{what}: the fallback was not said");
        assert!(said.iter().all(|l| l.field("error").is_some_and(|e| !e.is_empty())), "{what}: the fallback did not say why: {said:?}");
        println!("{what}: {:?} in {took:?}", said[0].field("error"));
        assert!(took < Duration::from_secs(5), "{what}: {took:?}, a wait rather than a fallback");
    }
}

// ---- H1: the protocol log ----------------------------------------------------

/// Every range of the download went over HTTP/3, and every QUIC connection
/// that carried one is in the client's protocol log: ALPN `h3`, QUIC version
/// 1, the same QUIC identity as in the transfer report.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_http3_download_is_proven_from_its_own_connections() {
    let _ = log();
    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * MIB));
    b.throttle_bps = Some(4 * MIB as u64);
    let origin = h3_origin(b).await;
    let link = adapter(9601, "127.0.0.1");
    learn(&origin, std::slice::from_ref(&link), "h1").await;
    let before = count(&origin.stats().h3_connections);

    let (summary, exact) = download(&origin, cfg(), vec![link.clone()], "h1").await;
    assert!(exact, "the file is exact");
    let conns = &summary.boost.transfer.connections;
    assert!(!conns.is_empty(), "the transfer report lists the connections");
    assert!(conns.iter().all(|c| c.protocol == HttpVersion::Http3 && c.quic_id.is_some()), "a range went over another protocol: {conns:?}");
    let logged = established(&link.name);
    for c in conns {
        let line = logged.iter().find(|l| l.field("quic_id") == Some(c.quic_id.unwrap().to_string().as_str())).unwrap_or_else(|| panic!("connection {c:?} is not in the protocol log"));
        assert_eq!(line.field("alpn"), Some("h3"));
        assert_eq!(line.field("quic_version"), Some("1"));
        assert_eq!(line.field("connection_id"), Some(c.connection_id.to_string().as_str()));
    }
    // The origin agrees: no QUIC connection it saw that the client did not say.
    let distinct: BTreeSet<_> = logged.iter().filter_map(|l| l.field("quic_id")).collect();
    assert!(count(&origin.stats().h3_connections) - before <= distinct.len() as u64);
}

// ---- H2: reuse, by QUIC identity ---------------------------------------------

/// One connection's download whose origin serves at most 1 MiB a response:
/// eight range requests, the probe's the first, all on one QUIC connection,
/// proven by its identity: the probe's warm connection carries the ranges
/// after it. Since c12 (a8fe79f) the probe's response is the download's
/// first range, not a request of its own before them (81: this asked for
/// one request more than the ranges, and failed from c12 on unseen, the
/// suite compiling it without `test-trust-roots`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_quic_connection_carries_the_probe_and_every_range() {
    let _ = log();
    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * MIB));
    b.max_range_len = Some(MIB as u64);
    let origin = h3_origin(b).await;
    let link = adapter(9602, "127.0.0.1");
    learn(&origin, std::slice::from_ref(&link), "h2").await;
    let logged_before = established(&link.name).len();
    let before = count(&origin.stats().h3_connections);

    let mut c = cfg();
    c.boost = BoostMode::SingleConnection;
    let asked = std::time::Instant::now();
    // quinn's `stable_id` is unique among live connections only: one of an
    // earlier download, closed since, may have had it (81). Only this
    // download's lines are read.
    let lines_before = log().0.lock().unwrap().len();
    let (summary, exact) = download(&origin, c, vec![link.clone()], "h2").await;
    assert!(exact);
    let conns = &summary.boost.transfer.connections;
    assert_eq!(conns.len(), 1, "one connection: {conns:?}");
    let only = &conns[0];
    assert_eq!(only.protocol, HttpVersion::Http3);
    assert!(only.range_requests >= 8, "the origin's 1 MiB answers take eight requests: {only:?}");
    assert_eq!(only.last_request_on_connection, only.range_requests, "every request on it was a range: {only:?}");
    // The origin agrees: the ranges asked since the warm-up, all on one
    // connection, the first from the start of the file (the probe's).
    let mut spans: Vec<_> = origin.stats().spans().into_iter().filter(|s| s.requested.is_some_and(|t| t >= asked)).collect();
    spans.sort_by_key(|s| s.requested);
    assert_eq!(spans.len() as u64, only.range_requests, "{spans:?}");
    assert!(spans.iter().all(|s| s.conn == spans[0].conn), "{spans:?}");
    assert_eq!(spans[0].start, 0, "the probe's response came first: {spans:?}");
    // One QUIC connection in the client's protocol log, and at the origin.
    let new: Vec<_> = established(&link.name).into_iter().skip(logged_before).collect();
    assert_eq!(new.len(), 1, "{new:?}");
    let quic_id = only.quic_id.unwrap().to_string();
    assert_eq!(new[0].field("quic_id"), Some(quic_id.as_str()));
    assert_eq!(count(&origin.stats().h3_connections) - before, 1);
    // Every request on it, the probe first, numbered 1, 2, 3, … on that one
    // QUIC connection in the client's per-request log.
    let numbers: Vec<u64> = log()
        .0
        .lock()
        .unwrap()
        .iter()
        .skip(lines_before)
        .filter(|l| l.message == "HTTP/3 request" && l.field("quic_id") == Some(quic_id.as_str()))
        .filter_map(|l| l.field("request_on_connection")?.parse().ok())
        .collect();
    assert_eq!(numbers, (1..=only.range_requests).collect::<Vec<_>>(), "the requests the client sent on the QUIC connection");
}

// ---- H3: a QUIC connection lost mid-transfer -----------------------------------

/// The QUIC connection carrying the download is lost mid-body. Its range is
/// carried on, the file is exact, and nothing is waited out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quic_connection_lost_mid_body_is_replaced_and_the_file_is_exact() {
    let _ = log();
    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * MIB));
    b.throttle_bps = Some(4 * MIB as u64);
    let origin = h3_origin(b).await;
    let link = adapter(9603, "127.0.0.1");
    learn(&origin, std::slice::from_ref(&link), "h3").await;
    // Armed after the warm-up: the download under test is the one that loses it.
    origin.behaviour_handle().lock().unwrap().h3_lose_connection_after_bytes = Some(2 * MIB as u64);
    let logged_before = established(&link.name).len();

    let mut c = cfg();
    c.boost = BoostMode::SingleConnection;
    let started = Instant::now();
    let (summary, exact) = download(&origin, c, vec![link.clone()], "h3").await;
    let took = started.elapsed();
    assert_eq!(count(&origin.stats().h3_lost_mid_body), 1, "the loss happened");
    assert!(exact, "the file is exact after the loss");
    // 8 MiB at 4 MiB/s is 2 s; a loss handled at once costs a reconnect, not
    // a timeout.
    assert!(took < Duration::from_secs(8), "took {took:?}");
    let quic: BTreeSet<_> = summary.boost.transfer.connections.iter().filter_map(|c| c.quic_id).collect();
    assert!(quic.len() >= 2, "the lost connection and its replacement: {:?}", summary.boost.transfer.connections);
    assert!(established(&link.name).len() - logged_before >= 2, "the replacement is in the protocol log");
    // HTTP/3 itself was not given up: the replacement is QUIC too.
    assert!(h3_connections(&summary).len() >= 2);
}

// ---- H4: with the limiter, Multi-WAN and Volt Boost ---------------------------

/// A speed limit holds over HTTP/3 as over TCP: it is charged per byte
/// whatever carried it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_speed_limit_holds_over_http3() {
    let _ = log();
    let origin = h3_origin(Behaviour::serving(Behaviour::pseudo_random(6 * MIB))).await;
    let link = adapter(9604, "127.0.0.1");
    learn(&origin, std::slice::from_ref(&link), "h4-limit").await;
    let mut c = cfg();
    let limit = 3 * MIB as u64;
    c.rate = RateLimits::new(vec![RateLimiter::new(Some(limit))]);
    let started = Instant::now();
    let (summary, exact) = download(&origin, c, vec![link.clone()], "h4-limit").await;
    let took = started.elapsed().as_secs_f64();
    assert!(exact);
    assert!(!h3_connections(&summary).is_empty() && summary.boost.transfer.connections.iter().all(|c| c.protocol == HttpVersion::Http3), "{:?}", summary.boost.transfer.connections);
    // 6 MiB at 3 MiB/s: 2 s, less the limiter's first burst.
    let rate = 6.0 * MIB as f64 / took;
    assert!(rate <= limit as f64 * 1.25, "{rate:.0} B/s against a {limit} B/s limit");
}

/// Two adapters, each with its own QUIC connections from its own address:
/// both carry ranges over HTTP/3, and the origin saw both sources.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_adapters_each_carry_their_share_over_their_own_quic_connections() {
    let _ = log();
    let mut b = Behaviour::serving(Behaviour::pseudo_random(32 * MIB));
    b.throttle_bps = Some(2 * MIB as u64);
    let origin = h3_origin(b).await;
    let (a, z) = (adapter(9605, "127.0.0.1"), adapter(9606, "127.0.0.2"));
    learn(&origin, &[a.clone(), z.clone()], "h4-mw").await;
    let (summary, exact) = download(&origin, cfg(), vec![a.clone(), z.clone()], "h4-mw").await;
    assert!(exact);
    for l in [&a, &z] {
        let own: Vec<_> = h3_connections(&summary).into_iter().filter(|c| c.adapter == l.id).collect();
        assert!(!own.is_empty(), "{} carried nothing over HTTP/3: {:?}", l.name, summary.boost.transfer.connections);
        let ip = l.ipv4[0].to_string();
        for c in own {
            let line = established(&l.name).into_iter().find(|x| x.field("quic_id") == Some(c.quic_id.unwrap().to_string().as_str())).expect("in the log");
            assert!(line.field("source").is_some_and(|s| s.starts_with(&ip)), "{}'s QUIC connection is from {:?}", l.name, line.field("source"));
        }
    }
    let sources: BTreeSet<_> = origin.stats().spans().iter().map(|s| s.source).collect();
    assert!(sources.len() >= 2, "the origin saw one source: {sources:?}");
    assert!(summary.boost.transfer.connections.iter().all(|c| c.protocol == HttpVersion::Http3), "a range went over TCP: {:?}", summary.boost.transfer.connections);
}

/// Volt Boost raises the level over HTTP/3, each connection its own QUIC
/// connection: never more ranges at once than QUIC connections.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn volt_boost_levels_ride_their_own_quic_connections() {
    let _ = log();
    let mut b = Behaviour::serving(Behaviour::pseudo_random(24 * MIB));
    b.throttle_bps = Some(MIB as u64);
    let origin = h3_origin(b).await;
    let link = adapter(9607, "127.0.0.1");
    learn(&origin, std::slice::from_ref(&link), "h4-boost").await;
    let (summary, exact) = download(&origin, cfg(), vec![link.clone()], "h4-boost").await;
    assert!(exact);
    let peak_level = summary.boost.decisions.iter().map(|d| d.to).max().unwrap_or(0);
    assert!(peak_level >= 2, "the scenario needs Volt Boost above one: {:?}", summary.boost.decisions);
    let h3 = h3_connections(&summary);
    assert!(summary.boost.transfer.connections.iter().all(|c| c.protocol == HttpVersion::Http3), "{:?}", summary.boost.transfer.connections);
    let quic: BTreeSet<_> = h3.iter().filter_map(|c| c.quic_id).collect();
    assert!(quic.len() >= peak_level, "level {peak_level} over {} QUIC connections", quic.len());
}
