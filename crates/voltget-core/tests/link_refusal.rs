// SPDX-License-Identifier: AGPL-3.0-only
//! A server that refuses one network: the link is benched, stays visible with
//! why, the other link finishes, and a network let back in rejoins.
//!
//! The shape of a real case: a MediaFire download link is issued for the
//! address that opened the page, and the same link requested over a second
//! network (another public address) is redirected to the site's landing page.
//! Over Ethernet the one-byte probe got `206`; over Wi-Fi, `302` to
//! `www.mediafire.com` and then a `200` HTML page. VoltGet benched Wi-Fi, which
//! is right, and then showed nothing, which looked like Multi-WAN never used it.
//!
//! Its own test binary, because the log is captured by a process-wide
//! subscriber: what these downloads log is checked for URLs and addresses.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::scheduler::policy::LinkHealth;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::telemetry::ProgressSnapshot;
use voltget_core::LinkFailure;
use voltget_testserver::{Behaviour, TestOrigin, REFUSED_LOCATION};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const A: &str = "127.0.0.1";
const B: &str = "127.0.0.2";

// ── the log, captured ──────────────────────────────────────────────────────

fn log_buffer() -> &'static Arc<Mutex<Vec<u8>>> {
    static BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = buf.clone();
        // INFO and up: what the app's log file keeps.
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || Capture(sink.clone()))
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one subscriber per test binary");
        buf
    })
}

struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn log_text() -> String {
    String::from_utf8_lossy(&log_buffer().lock().unwrap()).into_owned()
}

/// Lines of the log about one interface. By its number, which every line
/// about a link carries: the two tests share this log.
fn lines_about(log: &str, if_index: u32) -> Vec<String> {
    let iface = format!("iface=if#{if_index} ");
    log.lines().filter(|l| l.contains(&iface)).map(str::to_string).collect()
}

/// Nothing that identifies the resource, the link issued for it or the
/// machine: no URL, no token from the redirect, no address.
fn assert_log_is_clean(log: &str, origin: &TestOrigin) {
    let url = origin.file_url();
    let port = url.rsplit(':').next().unwrap().split('/').next().unwrap().to_string();
    for needle in [url.as_str(), REFUSED_LOCATION, "SECRET-TOKEN", "landing", A, B, &format!(":{port}")] {
        assert!(!log.contains(needle), "the log contains {needle:?}:\n{log}");
    }
}

// ── fixtures ───────────────────────────────────────────────────────────────

fn iface(if_index: u32, name: &str, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: name.to_string(),
        description: "synthetic test adapter".to_string(),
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

fn aliases_available() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

/// The accepted network first, as the probe tries adapters in order.
fn links(tag: u32) -> Vec<Arc<NetInterface>> {
    vec![iface(tag, "RefusalEthernet", A), iface(tag + 1, "RefusalWiFi", B)]
}

/// Production rules on shorter clocks (as `volt_boost.rs` runs them).
fn quick(rejoin_after: Duration) -> SessionConfig {
    let mut c = SessionConfig {
        boost: BoostMode::Auto,
        telemetry_interval: Duration::from_millis(100),
        checkpoint_interval: Duration::from_millis(500),
        link_rejoin_after: rejoin_after,
        ..SessionConfig::default()
    };
    c.controller.observation_window = Duration::from_millis(900);
    c.controller.settle = Duration::from_millis(300);
    c.controller.min_segment = 256 * KIB;
    c.chunk_policy.min_chunk = 256 * KIB;
    c.chunk_policy.max_chunk = 8 * MIB;
    c.chunk_policy.target_chunk_duration = Duration::from_millis(500);
    c.chunk_policy.tail_threshold = 4 * MIB;
    c.min_steal_bytes = 128 * KIB;
    c.permits = ConnectionPermits::new(c.limits);
    c
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        Self(std::env::temp_dir().join(format!("voltget-refusal-{tag}-{}.bin", std::process::id())))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

struct Run {
    snapshots: Vec<ProgressSnapshot>,
    per_link: Vec<u64>,
    exact: bool,
}

async fn download(
    origin: &TestOrigin,
    links: Vec<Arc<NetInterface>>,
    cfg: SessionConfig,
    tag: &str,
    watch: impl Fn(&ProgressSnapshot) + Send + Sync + 'static,
) -> Run {
    let ids: Vec<InterfaceId> = links.iter().map(|l| l.id).collect();
    let out = TempFile::new(tag);
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, links).await.unwrap();
    let snapshots: Arc<Mutex<Vec<ProgressSnapshot>>> = Arc::default();
    let sink = snapshots.clone();
    let summary = session
        .run(move |s| {
            watch(&s);
            sink.lock().unwrap().push(s);
        })
        .await
        .expect("the accepted network finishes the download");
    let per_link = ids.iter().map(|id| summary.per_interface_bytes.get(id).copied().unwrap_or(0)).collect();
    let exact = std::fs::read(&out.0).unwrap() == origin.body().as_ref();
    let snapshots = std::mem::take(&mut *snapshots.lock().unwrap());
    Run { snapshots, per_link, exact }
}

/// What one progress reading said about a link.
type Seen = (LinkHealth, Option<LinkFailure>);

fn origin_behaviour(size: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.link_capacity_by_source = vec![(ip(A), 3 * MIB), (ip(B), 3 * MIB)];
    b
}

// ── the tests ──────────────────────────────────────────────────────────────

/// One network redirected to a landing page for every range (MediaFire's
/// answer to an address its link was not issued for): benched after its run
/// of failures, never given the file's bytes, and still in every progress
/// reading with why — refused, HTTP 302 — while the other network finishes
/// the file exactly. The log says so without the URL, the token or an address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_the_server_refuses_is_benched_and_shown_with_why() {
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    log_buffer();
    let mut b = origin_behaviour(24 * MIB);
    b.refuse_sources = vec![(ip(B), 302)];
    let origin = TestOrigin::start(b).await.unwrap();

    // No rejoin during this test: it is about the bench, not the way back.
    let run = download(&origin, links(931), quick(Duration::from_secs(600)), "refused", |_| {}).await;

    assert!(run.exact, "the file is exactly the origin's");
    assert_eq!(run.per_link[1], 0, "no byte came from the refused network");
    assert_eq!(run.per_link[0], 24 * MIB, "the accepted network carried the whole file");
    assert!(origin.stats().refused_responses.load(std::sync::atomic::Ordering::Relaxed) >= 5);

    // Benched, and visible as benched with its reason, from then on.
    let first_offline = run
        .snapshots
        .iter()
        .position(|s| s.links.iter().any(|l| l.interface_id == 932 && l.health == LinkHealth::Offline))
        .expect("the refused network was benched");
    for s in &run.snapshots[first_offline..] {
        assert_eq!(s.links.len(), 2, "the benched network is still in the progress reading");
        let wifi = s.links.iter().find(|l| l.interface_id == 932).unwrap();
        assert_eq!(wifi.health, LinkHealth::Offline);
        assert_eq!(wifi.failure, Some(LinkFailure::Refused), "{wifi:?}");
        assert_eq!(wifi.http_status, Some(302));
        assert!(wifi.consecutive_errors >= 5, "{wifi:?}");
        assert_eq!(wifi.active_connections, 0);
        let eth = s.links.iter().find(|l| l.interface_id == 931).unwrap();
        assert_eq!(eth.failure, None, "the accepted network has no failure to show");
    }

    let log = log_text();
    let benched: Vec<String> = lines_about(&log, 932)
        .into_iter()
        .filter(|l| l.contains("a link was benched"))
        .collect();
    assert_eq!(benched.len(), 1, "benched once, and logged once:\n{log}");
    let line = &benched[0];
    for want in ["INFO", "failure=\"refused\"", "status=302", "on_probation=false", "failed_in_a_row=5"] {
        assert!(line.contains(want), "{want} missing from {line}");
    }
    assert!(lines_about(&log, 931).iter().all(|l| !l.contains("benched")), "{log}");
    assert_log_is_clean(&log, &origin);
}

/// On probation while still refused: benched again at the first failure
/// (said as on probation, and the wait doubles), then let back in: its next
/// probation delivers, its failure clears, and it carries bytes again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_network_let_back_in_rejoins_on_probation() {
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    log_buffer();
    let mut b = origin_behaviour(64 * MIB);
    b.refuse_sources = vec![(ip(B), 403)];
    let origin = Arc::new(TestOrigin::start(b).await.unwrap());

    // Let the network back in once a probation has failed: known from the
    // log, not from a guessed moment, so a busy machine tests the same thing.
    let states: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let watcher = {
        let origin = origin.clone();
        let states = states.clone();
        let let_in = std::sync::atomic::AtomicBool::new(false);
        let started = Instant::now();
        move |s: &ProgressSnapshot| {
            if let Some(l) = s.links.iter().find(|l| l.interface_id == 942) {
                states.lock().unwrap().push((l.health, l.failure));
            }
            if !let_in.load(std::sync::atomic::Ordering::Relaxed) {
                let failed_probation = lines_about(&log_text(), 942)
                    .iter()
                    .any(|l| l.contains("a link was benched") && l.contains("on_probation=true"));
                if failed_probation || started.elapsed() > Duration::from_secs(12) {
                    let_in.store(true, std::sync::atomic::Ordering::Relaxed);
                    origin.set(|b| b.refuse_sources.clear());
                }
            }
        }
    };
    let run = download(&origin, links(941), quick(Duration::from_millis(700)), "rejoin", watcher).await;

    assert!(run.exact, "the file is exactly the origin's");
    assert!(run.per_link[1] > 0, "the network let back in carried bytes again: {:?}", run.per_link);

    let log = log_text();
    let about = lines_about(&log, 942);
    let benched: Vec<&String> = about.iter().filter(|l| l.contains("a link was benched")).collect();
    assert!(benched.len() >= 2, "benched, then benched again on probation:\n{log}");
    assert!(benched[0].contains("on_probation=false") && benched[0].contains("status=403"), "{}", benched[0]);
    assert!(benched[1].contains("on_probation=true") && benched[1].contains("failed_in_a_row=1"), "{}", benched[1]);
    // The wait doubles after a failed probation (0.7 s → 1.4 s, whole seconds in the log).
    assert!(benched[1].contains("retry_in_s=1"), "{}", benched[1]);
    let probations: Vec<&String> = about.iter().filter(|l| l.contains("on probation")).collect();
    assert!(probations.iter().any(|l| l.contains("failure=\"refused\"") && l.contains("status=403")), "{log}");
    assert!(about.iter().any(|l| l.contains("rejoined the download")), "{log}");

    // What the progress readings said, in order: benched with its reason,
    // retried on probation, and back with nothing left to explain.
    let states = states.lock().unwrap();
    let offline = states.iter().position(|(h, f)| *h == LinkHealth::Offline && *f == Some(LinkFailure::Refused));
    let offline = offline.expect("benched as refused");
    let back = states[offline..]
        .iter()
        .position(|(h, _)| matches!(h, LinkHealth::Warming | LinkHealth::Healthy))
        .expect("back in the download");
    assert_eq!(states[offline + back].1, None, "a network that delivers has no failure to show");
    assert_log_is_clean(&log, &origin);
}
