// SPDX-License-Identifier: AGPL-3.0-only
//! Traffic accounting against the truth (104): what a download says it took
//! from the network, beside what crossed a measured link
//! ([`voltget_testserver::wire::WireLink`]).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::net::traffic::Traffic;
use voltget_core::telemetry::WireStats;
use voltget_testserver::wire::{WireLink, WireSpec};
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn iface(if_index: u32, name: &str, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: name.into(),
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

fn one() -> Vec<Arc<NetInterface>> {
    vec![iface(1041, "LinkA", "127.0.0.1")]
}

struct Out(PathBuf);

impl Out {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(std::env::temp_dir().join(format!("voltget-traffic-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))))
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn cfg() -> SessionConfig {
    let mut c = SessionConfig { telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(250), ..SessionConfig::default() };
    c.controller.min_segment = 256 * KIB;
    c.chunk_policy.min_chunk = 256 * KIB;
    c.chunk_policy.target_chunk_duration = Duration::from_millis(500);
    c.chunk_policy.tail_threshold = 4 * MIB;
    c.min_steal_bytes = 128 * KIB;
    c
}

/// One run, its own count beside the truth.
struct Run {
    sent: u64,
    crossed: u64,
    late: u64,
    /// The most the link fell behind its own schedule.
    behind: Duration,
    total: Traffic,
    wire: WireStats,
    useful: u64,
    /// What each adapter's address took: counted, and crossed.
    each: Vec<(u64, u64)>,
}

async fn run(tag: &str, b: Behaviour, spec: WireSpec, links: Vec<Arc<NetInterface>>, stop_at: Option<u64>) -> Run {
    run_on(tag, TestOrigin::start(b).await.unwrap(), spec, links, stop_at).await
}

/// With `VOLTGET_TRAFFIC_LOG` set, each connection's estimate at its close
/// is printed: run one test alone to read them.
fn log_estimates() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("VOLTGET_TRAFFIC_LOG").is_some() {
            let _ = tracing_subscriber::fmt().with_env_filter("voltget::traffic=debug").with_ansi(false).with_writer(std::io::stdout).try_init();
        }
    });
}

async fn run_on(tag: &str, origin: TestOrigin, spec: WireSpec, links: Vec<Arc<NetInterface>>, stop_at: Option<u64>) -> Run {
    log_estimates();
    let link = WireLink::start(origin.addr(), spec).await.unwrap();
    let out = Out::new(tag);
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let mut cfg = cfg();
    cfg.client.proxy = Some(Arc::new(voltget_core::net::proxy::Proxy::new(voltget_core::net::proxy::ProxyKind::Socks5, "127.0.0.1", link.addr().port())));
    let book: Arc<voltget_core::net::traffic::Book> = Arc::default();
    cfg.client.traffic = voltget_core::net::traffic::BookRef(Some(book.clone()));
    let adapters: Vec<(String, std::net::IpAddr)> = links.iter().map(|l| (l.name.clone(), l.ipv4[0].into())).collect();
    let session = DownloadSession::prepare(req, cfg, links).await.unwrap();
    let handle = session.handle();
    let last: Arc<Mutex<WireStats>> = Arc::default();
    let (seen, stop) = (last.clone(), handle.clone());
    let r = session
        .run(move |s| {
            *seen.lock().unwrap() = s.boost.wire;
            if stop_at.is_some_and(|at| s.committed_bytes >= at) {
                stop.cancel();
            }
        })
        .await;
    let wire = match &r {
        Ok(s) => s.boost.wire,
        Err(_) => *last.lock().unwrap(),
    };
    assert_eq!(r.is_ok(), stop_at.is_none(), "{tag}: {:?}", r.err());
    let crossed = link.settled(Duration::from_millis(400)).await;
    drop(handle);
    assert!(book.is_settled(), "{tag}: a connection outlived the run");
    let total = book.total();
    let by = book.by_adapter();
    let each = adapters.iter().map(|(n, ip)| (by.iter().find(|(a, _)| a == n).map_or(0, |(_, t)| t.total()), link.crossed_to(*ip))).collect();
    Run { each, total, sent: origin.stats().body_bytes_sent.load(Ordering::Relaxed), crossed, late: link.crossed_after_close(), behind: link.most_behind(), useful: wire.useful_bytes, wire }
}

fn served(len: u64) -> Behaviour {
    Behaviour::serving(Behaviour::pseudo_random(len as usize))
}

fn near() -> WireSpec {
    WireSpec { rtt: Duration::from_millis(30), bps: 6 * MIB, window: 1024 * 1024, queue: Duration::from_millis(60) }
}

/// Counted is what crossed: never less by more than 5 %, the estimate may
/// add up to 10 % on this line of 30 ms (each plus a little for small runs).
/// Before 104 a paused download counted 10 to 15 % less than crossed.
fn holds(tag: &str, counted: u64, crossed: u64) {
    println!("{tag}: counted {counted}, crossed {crossed} ({:+.2} %)", (counted as f64 / crossed as f64 - 1.0) * 100.0);
    assert!(counted + crossed * 5 / 100 + 64 * KIB >= crossed, "{tag}: counted {counted}, less than the {crossed} that crossed");
    assert!(counted <= crossed * 110 / 100 + 64 * KIB, "{tag}: counted {counted}, more than the {crossed} that crossed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_download_counts_what_crossed_the_link() {
    let r = run("plain", served(16 * MIB), near(), one(), None).await;
    holds("plain", r.total.total(), r.crossed);
    assert!(r.total.measured() >= r.useful && r.useful == 16 * MIB);
    // A server that thinks for 400 ms: no estimate may take that time for
    // time bytes were under way.
    let mut b = served(16 * MIB);
    b.response_delay = Some(Duration::from_millis(400));
    let r = run("slow-server", b, near(), one(), None).await;
    holds("slow-server", r.total.total(), r.crossed);
}

/// What was read, what had arrived and was never read, and what was on its
/// way when the connections closed: a pause leaves all three.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_download_counts_what_still_arrives() {
    for think in [0, 400] {
        let mut b = served(16 * MIB);
        b.response_delay = (think > 0).then(|| Duration::from_millis(think));
        let r = run("paused", b, near(), one(), Some(6 * MIB)).await;
        assert!(r.late > 0, "nothing came after the close: this run shows nothing");
        assert!(r.total.in_air > 0, "{:?}", r.total);
        // Which part is off, where one is: crossed after the close is the
        // truth for unread and in the air together.
        println!("paused, think {think} ms: {:?}, sent {}, crossed {} of it after the close; the link fell up to {:?} behind", r.total, r.sent, r.late, r.behind);
        holds("paused", r.total.total(), r.crossed);
    }
}

/// Responses the server breaks off, and the requests again for the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn broken_responses_and_their_retries_count_as_they_crossed() {
    let mut b = served(12 * MIB);
    b.reset_every = Some((3, 300 * KIB));
    let r = run("broken", b, near(), one(), None).await;
    holds("broken", r.total.total(), r.crossed);
}

/// A connection that crawls near the end and is taken over: what it had
/// under way is thrown away, and counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_takeover_of_a_stalled_tail_counts_as_it_crossed() {
    let mut b = served(12 * MIB);
    b.collapse_at = Some((11 * MIB, 4 * KIB));
    let r = run("stalled-tail", b, near(), one(), None).await;
    assert!(r.wire.cuts + r.wire.tail_steals > 0, "nothing was taken over: {:?}", r.wire);
    holds("stalled-tail", r.total.total(), r.crossed);
}

/// Two adapters, one of which goes silent on the way: each counts what it
/// carried, and the file comes over the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_adapter_counts_its_own_when_one_goes_silent() {
    if std::net::TcpListener::bind("127.0.0.2:0").is_err() {
        eprintln!("skipped: this machine has no second loopback address");
        return;
    }
    let mut b = served(24 * MIB);
    b.stall_sources = vec![("127.0.0.2".parse().unwrap(), MIB)];
    let r = run("switch", b, near(), vec![iface(1041, "LinkA", "127.0.0.1"), iface(1042, "LinkB", "127.0.0.2")], None).await;
    holds("switch", r.total.total(), r.crossed);
    assert!(r.each.iter().all(|(_, crossed)| *crossed > 0), "an adapter carried nothing: {:?}", r.each);
    for (counted, crossed) in &r.each {
        holds("switch, one adapter", *counted, *crossed);
    }
    assert_eq!(r.each.iter().map(|(c, _)| c).sum::<u64>(), r.total.total(), "the adapters' counts are the total's");
}

/// HTTP/2 over TLS: many responses on one connection, records and frames
/// and all.
#[cfg(feature = "test-trust-roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_http2_download_counts_as_it_crossed() {
    for stop in [None, Some(6 * MIB)] {
        let (origin, ca) = TestOrigin::start_tls(served(16 * MIB)).await.unwrap();
        voltget_core::net::tls::test_roots::add_der(ca);
        let r = run_on("http2", origin, near(), one(), stop).await;
        holds("http2", r.total.total(), r.crossed);
    }
}

/// HTTP/3: the datagrams, with QUIC's own framing and no estimate on this
/// computer. The count is what was sent and a few per cent around it.
#[cfg(feature = "test-trust-roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_http3_download_counts_its_datagrams() {
    let (origin, ca) = TestOrigin::start_tls_h3(served(16 * MIB)).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let out = Out::new("http3");
    let book: Arc<voltget_core::net::traffic::Book> = Arc::default();
    let mut cfg = cfg();
    cfg.client.http3 = true;
    cfg.client.traffic = voltget_core::net::traffic::BookRef(Some(book.clone()));
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    DownloadSession::prepare(req, cfg, one()).await.unwrap().run(|_| {}).await.unwrap();
    let (sent, h3, t) = (origin.stats().body_bytes_sent.load(Ordering::Relaxed), origin.stats().h3_requests.load(Ordering::Relaxed), book.total());
    println!("http3: {h3} requests, sent {sent}, counted {t:?}");
    assert!(h3 > 0, "nothing went over HTTP/3: this run shows nothing");
    assert!(t.total() >= 16 * MIB && t.total() <= sent * 110 / 100 + 256 * KIB, "sent {sent}, counted {t:?}");
}

/// FTP: the control connection, and data connections, one broken off and
/// taken up again by the next run, as the app starts one. On this computer there is nothing under way to estimate:
/// the count is the server's, plus its replies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ftp_download_counts_what_the_server_sent() {
    use voltget_testserver::ftp::{FtpBehaviour, TestFtp};
    let mut b = FtpBehaviour::serving("/file.bin", Behaviour::pseudo_random(3 * MIB as usize));
    b.drop_first_after = Some(MIB);
    let server = TestFtp::start(b).await.unwrap();
    let out = Out::new("ftp");
    let book: Arc<voltget_core::net::traffic::Book> = Arc::default();
    let mut finished = false;
    for _ in 0..3 {
        let mut cfg = cfg();
        cfg.client.traffic = voltget_core::net::traffic::BookRef(Some(book.clone()));
        let req = DownloadRequest::new(server.url("ftp", "/file.bin", None), &out.0).unwrap();
        let Ok(session) = DownloadSession::prepare(req, cfg, one()).await else { continue };
        finished = session.run(|_| {}).await.is_ok();
        if finished {
            break;
        }
    }
    assert!(finished && book.is_settled());
    let (sent, t) = (server.stats.bytes_sent.load(Ordering::Relaxed), book.total());
    println!("ftp: sent {sent}, counted {t:?}");
    assert_eq!(t.in_air, 0);
    assert!(t.total() >= 3 * MIB && t.total() <= sent + 16 * KIB, "sent {sent}, counted {t:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement: prints a table"]
async fn the_table() {
    let trials: usize = std::env::var("TRAFFIC_TRIALS").ok().and_then(|s| s.parse().ok()).unwrap_or(3);
    let near = near();
    let deep = WireSpec { rtt: Duration::from_millis(60), bps: 4 * MIB, window: 2 * 1024 * 1024, queue: Duration::from_millis(400) };
    println!("{:<22} {:>9} {:>9} {:>8} {:>9} {:>9} {:>8} {:>8} {:>5} {:>9} {:>7}", "run", "sent", "crossed", "late", "useful", "read", "unread", "air", "cuts", "counted", "error");
    for (tag, think, spec, stop) in [
        ("plain", 0u64, near, None),
        ("slow-server", 400, near, None),
        ("paused", 0, near, Some(6 * MIB)),
        ("slow-server-paused", 400, near, Some(6 * MIB)),
        ("deep-queue", 0, deep, None),
        ("deep-queue-paused", 0, deep, Some(6 * MIB)),
    ] {
        for _ in 0..trials {
            let mut b = served(16 * MIB);
            b.response_delay = (think > 0).then(|| Duration::from_millis(think));
            let r = run(tag, b, spec, one(), stop).await;
            let counted = r.total.total();
            println!(
                "{tag:<22} {:>9} {:>9} {:>8} {:>9} {:>9} {:>8} {:>8} {:>5} {:>9} {:>6.2}%",
                r.sent,
                r.crossed,
                r.late,
                r.useful,
                r.total.read,
                r.total.unread,
                r.total.in_air,
                r.wire.cuts,
                counted,
                (counted as f64 / r.crossed as f64 - 1.0) * 100.0
            );
        }
    }
}
