// SPDX-License-Identifier: AGPL-3.0-only
//! Recovery on one network while another carries the file (Universal Adaptive
//! Source & Link Recovery, Stage E).
//!
//! A link that stops leading to the file on one network — 404, 410, a page in
//! place of the file, a `Retry-After` longer than a session waits — is that
//! network's problem: it refreshes its link where it can, or stands down, and
//! the other network finishes the file. When no network can carry on, the
//! download ends with the reason the links saw, and the bytes on disk are
//! kept for the next attempt. A restart whose link now refuses is resolved
//! again from the page the download came from, and only from that.
//!
//! Its own test binary: the log is captured process-wide and every test
//! checks it holds no link, token, key or address.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::scheduler::policy::{LinkHealth, SourceState};
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::telemetry::ProgressSnapshot;
use voltget_core::{Error, LinkFailure};
use voltget_testserver::{Behaviour, BoundLinks, TestOrigin, REFUSED_LOCATION};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const A: &str = "127.0.0.1";
const B: &str = "127.0.0.2";
const KEY: &str = "rec0very";

// ── the log, captured ──────────────────────────────────────────────────────

fn log_buffer() -> &'static Arc<Mutex<Vec<u8>>> {
    static BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = buf.clone();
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

/// The log's lines about one interface (the tests share the log).
fn about(if_index: u32) -> Vec<String> {
    let iface = format!("iface=if#{if_index} ");
    log_text().lines().filter(|l| l.contains(&iface)).map(str::to_string).collect()
}

fn count(lines: &[String], what: &str) -> usize {
    lines.iter().filter(|l| l.contains(what)).count()
}

/// No link, token, file key or landing page anywhere in the log. The host
/// may appear: the engine cuts every URL it logs to `scheme://host/…`
/// (`ERRORS.md`), and a probe that fails says so with the host.
fn assert_log_is_clean(_origin: &TestOrigin) {
    let log = log_text();
    for needle in ["SECRET-TOKEN", "/dl/", "/get/", "/file/", KEY, "download_repair", "qkey", REFUSED_LOCATION, "landing page"] {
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

fn one(tag: u32) -> Vec<Arc<NetInterface>> {
    vec![iface(tag, "RecEthernet", A)]
}

/// The first network answers the probe first.
fn two(tag: u32) -> Vec<Arc<NetInterface>> {
    vec![iface(tag, "RecEthernet", A), iface(tag + 1, "RecWiFi", B)]
}

/// Production rules on shorter clocks (as `link_refusal.rs` runs them);
/// probation is not what these tests are about.
fn quick() -> SessionConfig {
    let mut c = SessionConfig {
        boost: BoostMode::Auto,
        telemetry_interval: Duration::from_millis(100),
        checkpoint_interval: Duration::from_millis(300),
        link_rejoin_after: Duration::from_secs(600),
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
        Self(std::env::temp_dir().join(format!("voltget-rec-{tag}-{}.bin", std::process::id())))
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

/// A plain origin: one URL for every network, each at 3 MiB/s.
async fn plain(size: u64) -> Arc<TestOrigin> {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.link_capacity_by_source = vec![(ip(A), 3 * MIB), (ip(B), 3 * MIB)];
    Arc::new(TestOrigin::start(b).await.unwrap())
}

/// A host issuing links per address (`BoundLinks`), each network at 3 MiB/s;
/// without `validator`, sameness rests on the bytes alone. An expired link
/// answers `expired` instead of the usual redirect to the repair page.
async fn bound(size: u64, expired: Option<u16>, validator: bool) -> Arc<TestOrigin> {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.link_capacity_by_source = vec![(ip(A), 3 * MIB), (ip(B), 3 * MIB)];
    if !validator {
        b.etag = None;
        b.last_modified = None;
    }
    let mut links = BoundLinks::new(KEY);
    links.expired_status = expired;
    b.bound_links = Some(links);
    Arc::new(TestOrigin::start(b).await.unwrap())
}

fn origin_url(o: &TestOrigin) -> String {
    format!("http://{}", o.addr())
}

struct Run {
    snapshots: Vec<ProgressSnapshot>,
    per_link: Vec<u64>,
    exact: bool,
}

/// Run a prepared request and expect it to finish.
async fn download(o: &TestOrigin, req: DownloadRequest, links: Vec<Arc<NetInterface>>, watch: impl Fn(&ProgressSnapshot) + Send + Sync + 'static) -> Run {
    let ids: Vec<InterfaceId> = links.iter().map(|l| l.id).collect();
    let dest = req.destination.clone();
    let session = DownloadSession::prepare(req, quick(), links).await.unwrap();
    let snaps: Arc<Mutex<Vec<ProgressSnapshot>>> = Arc::default();
    let sink = snaps.clone();
    let summary = session
        .run(move |s| {
            watch(&s);
            sink.lock().unwrap().push(s);
        })
        .await
        .unwrap_or_else(|e| panic!("the download completes: {e}\n{}", log_text()));
    let per_link = ids.iter().map(|id| summary.per_interface_bytes.get(id).copied().unwrap_or(0)).collect();
    let exact = std::fs::read(&dest).unwrap() == o.body().as_ref();
    let snapshots = std::mem::take(&mut *snaps.lock().unwrap());
    Run { snapshots, per_link, exact }
}

/// Run a prepared request that is expected to end in an error.
async fn fails(req: DownloadRequest, links: Vec<Arc<NetInterface>>, watch: impl Fn(&ProgressSnapshot) + Send + Sync + 'static) -> Error {
    let session = DownloadSession::prepare(req, quick(), links).await.unwrap();
    match session.run(move |s| watch(&s)).await {
        Ok(_) => panic!("the download was expected to end with an error"),
        Err(e) => e,
    }
}

fn last_link(run: &Run, if_index: u32) -> voltget_core::telemetry::LinkTelemetry {
    run.snapshots.iter().rev().find_map(|s| s.links.iter().find(|l| l.interface_id == if_index).cloned()).unwrap()
}

/// The longest pause of `healthy`'s commits, in progress readings (100 ms
/// apart), from the reading where `other` had carried `from` bytes: how long
/// the healthy network stood still while the other one failed.
fn longest_pause_ms(run: &Run, healthy: u32, other: u32, from: u64) -> u64 {
    let bytes = |s: &ProgressSnapshot, i: u32| s.links.iter().find(|l| l.interface_id == i).map(|l| l.bytes_committed).unwrap_or(0);
    let start = run.snapshots.iter().position(|s| bytes(s, other) >= from).unwrap_or(0);
    let mut longest = 0u64;
    let mut run_len = 0u64;
    let mut last = None;
    for s in &run.snapshots[start..] {
        let b = bytes(s, healthy);
        if last == Some(b) && b < run.snapshots.last().map(|s| bytes(s, healthy)).unwrap_or(0) {
            run_len += 1;
            longest = longest.max(run_len);
        } else {
            run_len = 0;
        }
        last = Some(b);
    }
    longest * 100
}

/// Trip `set` once B has carried `after` bytes; remembers B's bytes then.
fn once_b_carried(o: &Arc<TestOrigin>, b_index: u32, after: u64, set: impl Fn(&mut Behaviour) + Send + Sync + 'static) -> (Arc<AtomicU64>, impl Fn(&ProgressSnapshot) + Send + Sync + 'static) {
    let tripped = Arc::new(AtomicU64::new(0));
    let (o, t) = (o.clone(), tripped.clone());
    (tripped, move |s: &ProgressSnapshot| {
        let b = s.links.iter().find(|l| l.interface_id == b_index).map(|l| l.bytes_committed).unwrap_or(0);
        if b >= after && t.load(Ordering::Relaxed) == 0 {
            t.store(b.max(1), Ordering::Relaxed);
            o.set(|x| set(x));
        }
    })
}

// ── R-01 / R-02: a link gone on one network while the other carries ────────

/// B's link stops leading to the file (`status`) after B carried bytes.
/// B stands down with that reason (`reason` names what B saw, in the error
/// the link shows); A finishes the file; nothing restarts.
async fn gone_on_b(tag: u32, status: u16, want: LinkFailure, reason: &str) {
    log_buffer();
    let o = plain(24 * MIB).await;
    let out = TempFile::new(&format!("gone{status}"));
    let (tripped, watch) = once_b_carried(&o, tag + 1, 2 * MIB, move |b| b.refuse_sources = vec![(ip(B), status)]);
    let run = download(&o, DownloadRequest::new(o.file_url(), &out.0).unwrap(), two(tag), watch).await;

    let at = tripped.load(Ordering::Relaxed);
    assert!(at >= 2 * MIB, "B carried bytes before its link went: {at}");
    assert!(run.exact, "the file is exactly the origin's");
    assert_eq!(run.per_link[0] + run.per_link[1], 24 * MIB, "{:?}", run.per_link);
    assert!(run.per_link[1] >= at, "B keeps the credit for what it carried: {} then {}", at, run.per_link[1]);
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    assert!(sent < 24 * MIB + 4 * MIB, "no restart: {sent} bytes sent for a {} byte file", 24 * MIB);

    eprintln!(
        "MEASURE gone status={status} a_bytes={} b_bytes={} b_bytes_at_failure={at} sent={sent} size={} a_pause_ms={}",
        run.per_link[0],
        run.per_link[1],
        24 * MIB,
        longest_pause_ms(&run, tag, tag + 1, at)
    );
    let b = last_link(&run, tag + 1);
    assert_eq!(b.health, LinkHealth::Offline, "{b:?}");
    assert_eq!(b.failure, Some(want), "{b:?}");
    assert_eq!(b.http_status, Some(status), "{b:?}");
    assert!(b.last_error.as_deref().is_some_and(|e| e.contains(reason)), "the reason names what B saw ({reason}): {b:?}");
    assert_eq!(b.active_connections, 0);
    assert_eq!(last_link(&run, tag).failure, None, "A has no failure to show");
    let lines = about(tag + 1);
    assert_eq!(count(&lines, "a link was benched"), 1, "benched once, logged once:\n{lines:#?}");
    assert_eq!(count(&about(tag), "benched"), 0);
    assert_log_is_clean(&o);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_whose_link_answers_410_stands_down_while_the_other_finishes() {
    if !aliases_available() {
        return;
    }
    gone_on_b(3101, 410, LinkFailure::Unavailable, "unexpected status 410").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_whose_link_answers_404_stands_down_while_the_other_finishes() {
    if !aliases_available() {
        return;
    }
    gone_on_b(3111, 404, LinkFailure::Unavailable, "unexpected status 404").await;
}

/// A page with `200` where the file was (the shape of a file host whose
/// expired link lands on its page without redirecting): the link no longer
/// leads to the file; B is turned away, not the download.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_whose_link_answers_a_page_stands_down_while_the_other_finishes() {
    if !aliases_available() {
        return;
    }
    gone_on_b(3121, 200, LinkFailure::Refused, "answered with a page").await;
}

// ── R-01 / R-03: an expired bound link answered with 410 is refreshed ──────

/// The host answers an expired link with `410` instead of a redirect. B's
/// first request (with the link issued to A) and, later, its own expired
/// link both get 410: each time B asks the canonical address for a link of
/// its own, through itself, and carries on. A never refreshes; no restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bound_link_that_expires_into_410_is_refreshed_alone() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = bound(48 * MIB, Some(410), false).await;
    let out = TempFile::new("exp410");
    let pages_a_before = o.stats().pages_for(ip(A));
    let (tripped, watch) = once_b_carried(&o, 3202, 3 * MIB, |b| b.bound_links.as_mut().unwrap().expire(ip(B)));
    let run = download(&o, DownloadRequest::new(o.url(&format!("/get/{KEY}")), &out.0).unwrap(), two(3201), watch).await;

    let at = tripped.load(Ordering::Relaxed);
    assert!(at >= 3 * MIB, "B's link was expired mid-download");
    assert!(run.exact);
    assert!(run.per_link[1] > at + MIB, "B carried bytes again after its link expired: {} then {}", at, run.per_link[1]);
    assert_eq!(o.stats().pages_for(ip(A)) - pages_a_before, 1, "A never refreshed");
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    assert!(sent < 48 * MIB + 6 * MIB, "no restart: {sent}");
    eprintln!(
        "MEASURE refresh410 a_bytes={} b_bytes={} b_bytes_at_expiry={at} sent={sent} size={} a_pause_ms={} b_refreshes={}",
        run.per_link[0],
        run.per_link[1],
        48 * MIB,
        longest_pause_ms(&run, 3201, 3202, at),
        last_link(&run, 3202).refreshes
    );
    let b = about(3202);
    assert_eq!(count(&b, "source identity verified"), 2, "{b:#?}");
    assert_eq!(count(&b, "joined the download with its own link"), 2, "{b:#?}");
    assert_eq!(count(&about(3201), "refreshing its link"), 0);
    assert_ne!(last_link(&run, 3202).health, LinkHealth::Offline);
    assert_log_is_clean(&o);
}

// ── R-07: a Retry-After longer than a session waits, on one network ────────

/// B is told to wait 600 s. The wait is B's: it parks, A finishes the file,
/// nothing restarts, and B shows the refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_retry_after_on_one_network_parks_it_while_the_other_finishes() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = plain(24 * MIB).await;
    let out = TempFile::new("park");
    let (tripped, watch) = once_b_carried(&o, 3302, 2 * MIB, |b| {
        b.refuse_sources = vec![(ip(B), 429)];
        b.refuse_retry_after_secs = Some(600);
    });
    let run = download(&o, DownloadRequest::new(o.file_url(), &out.0).unwrap(), two(3301), watch).await;

    let at = tripped.load(Ordering::Relaxed);
    assert!(at >= 2 * MIB);
    assert!(run.exact);
    assert_eq!(run.per_link[0] + run.per_link[1], 24 * MIB);
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    assert!(sent < 24 * MIB + 4 * MIB, "no restart: {sent}");
    let refused = o.stats().refused_responses.load(Ordering::Relaxed);
    assert!((1..=32).contains(&refused), "parked after the refusal, not asking through it: {refused} refusals");
    eprintln!(
        "MEASURE park a_bytes={} b_bytes={} b_bytes_at_refusal={at} sent={sent} size={} refused={refused} a_pause_ms={}",
        run.per_link[0],
        run.per_link[1],
        24 * MIB,
        longest_pause_ms(&run, 3301, 3302, at)
    );
    // Parked: no connections allowed on B from the refusal on; the refusal
    // counted once; a response already in flight may still have committed
    // (which clears the link's current failure, as a commit does).
    let b = last_link(&run, 3302);
    assert_eq!(b.target_connections, 0, "parked: {b:?}");
    assert_eq!(b.active_connections, 0, "{b:?}");
    assert!(b.errors >= 1, "{b:?}");
    assert_eq!(count(&about(3302), "it parks while the others carry on"), 1, "{:#?}", about(3302));
    assert_eq!(count(&about(3301), "parks"), 0);
    assert_eq!(last_link(&run, 3301).failure, None);
    assert_log_is_clean(&o);
}

/// The only network told to wait 600 s: nobody can carry the file meanwhile,
/// so the attempt ends at once with the wait, for the retry layer to honour.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_retry_after_on_the_only_network_ends_the_attempt_with_the_wait() {
    log_buffer();
    let o = plain(24 * MIB).await;
    let out = TempFile::new("parkonly");
    let (_, watch) = once_b_carried(&o, 3401, 2 * MIB, |b| {
        b.refuse_sources = vec![(ip(A), 429)];
        b.refuse_retry_after_secs = Some(600);
    });
    let started = Instant::now();
    let err = tokio::time::timeout(Duration::from_secs(40), fails(DownloadRequest::new(o.file_url(), &out.0).unwrap(), one(3401), watch))
        .await
        .expect("the attempt ends, it does not sit out the wait");
    match err {
        Error::ThrottledTooLong { status, retry_after } => {
            assert_eq!(status, 429);
            assert!(retry_after >= Duration::from_secs(590), "{retry_after:?}");
        }
        other => panic!("not the wait: {other}"),
    }
    assert!(started.elapsed() < Duration::from_secs(30), "ended promptly: {:?}", started.elapsed());
    assert_log_is_clean(&o);
}

// ── P0: an origin's absurd Retry-After never takes the process down ─────────

/// B is told `Retry-After: 18446744073709551615` (u64::MAX seconds). Adding
/// that to an `Instant` panicked (the release build aborts on a panic). Now
/// it is read as the longest wait: B parks, A finishes the file exactly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_absurd_retry_after_on_one_network_parks_it_and_the_other_finishes() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = plain(24 * MIB).await;
    let out = TempFile::new("park-absurd");
    let (tripped, watch) = once_b_carried(&o, 3311, 2 * MIB, |b| {
        b.refuse_sources = vec![(ip(B), 503)];
        b.refuse_retry_after_secs = Some(u64::MAX);
    });
    let run = download(&o, DownloadRequest::new(o.file_url(), &out.0).unwrap(), two(3310), watch).await;
    assert!(tripped.load(Ordering::Relaxed) >= 2 * MIB, "B was refused mid-download");
    assert!(run.exact);
    assert_eq!(run.per_link[0] + run.per_link[1], 24 * MIB);
    let b = last_link(&run, 3311);
    assert_eq!(b.target_connections, 0, "parked: {b:?}");
    assert_eq!(count(&about(3311), "it parks while the others carry on"), 1, "{:#?}", about(3311));
    assert_eq!(last_link(&run, 3310).failure, None);
    assert_log_is_clean(&o);
}

/// The only network told u64::MAX seconds: the attempt ends at once with
/// the longest wait (366 days) for the retry layer, which does not wait that
/// long and says so; the process is still there to say it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_absurd_retry_after_on_the_only_network_ends_the_attempt_with_the_longest_wait() {
    log_buffer();
    let o = plain(24 * MIB).await;
    let out = TempFile::new("parkonly-absurd");
    let (_, watch) = once_b_carried(&o, 3411, 2 * MIB, |b| {
        b.refuse_sources = vec![(ip(A), 429)];
        b.refuse_retry_after_secs = Some(u64::MAX);
    });
    let started = Instant::now();
    let err = tokio::time::timeout(Duration::from_secs(40), fails(DownloadRequest::new(o.file_url(), &out.0).unwrap(), one(3411), watch))
        .await
        .expect("the attempt ends, it does not sit out the wait");
    match err {
        Error::ThrottledTooLong { status, retry_after } => {
            assert_eq!(status, 429);
            assert_eq!(retry_after, Duration::from_secs(366 * 24 * 60 * 60), "read as the longest wait");
        }
        other => panic!("not the wait: {other}"),
    }
    assert!(started.elapsed() < Duration::from_secs(30), "ended promptly: {:?}", started.elapsed());
    // The same process carries on with an ordinary download.
    let o2 = plain(4 * MIB).await;
    let out2 = TempFile::new("after-absurd");
    let run = download(&o2, DownloadRequest::new(o2.file_url(), &out2.0).unwrap(), one(3412), |_: &ProgressSnapshot| {}).await;
    assert!(run.exact, "an unaffected download completes");
}

/// B parked for 600 s, then A refused outright: the parked network is the
/// last one and cannot carry anything for longer than a session waits, so
/// the attempt ends with B's remaining wait instead of sitting it out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn when_the_parked_network_is_the_last_one_the_attempt_ends_with_its_wait() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = plain(64 * MIB).await;
    let out = TempFile::new("parklast");
    // B's bytes when parked; then A refused once A has carried 3 MiB more.
    let state = Arc::new(Mutex::new((0u64, 0u64)));
    let watch = {
        let (o, state) = (o.clone(), state.clone());
        move |s: &ProgressSnapshot| {
            let bytes = |i: u32| s.links.iter().find(|l| l.interface_id == i).map(|l| l.bytes_committed).unwrap_or(0);
            let mut st = state.lock().unwrap();
            if st.0 == 0 && bytes(3502) >= 2 * MIB {
                st.0 = bytes(3502).max(1);
                st.1 = bytes(3501);
                o.set(|b| {
                    b.refuse_sources = vec![(ip(B), 429)];
                    b.refuse_retry_after_secs = Some(600);
                });
            } else if st.0 > 0 && st.1 > 0 && bytes(3501) >= st.1 + 3 * MIB {
                st.1 = 0;
                o.set(|b| b.refuse_sources = vec![(ip(B), 429), (ip(A), 403)]);
            }
        }
    };
    let err = tokio::time::timeout(Duration::from_secs(60), fails(DownloadRequest::new(o.file_url(), &out.0).unwrap(), two(3501), watch))
        .await
        .expect("the attempt ends, it does not sit out B's wait");
    match err {
        Error::ThrottledTooLong { retry_after, .. } => assert!(retry_after >= Duration::from_secs(500), "{retry_after:?}"),
        other => panic!("not B's wait: {other}"),
    }
    assert_log_is_clean(&o);
}

// ── R-06 / R-10: every network refused — the reason, and the bytes stay ────

/// The only network is refused (403) after it carried 2 MiB, and there is
/// nothing to refresh its link from. The attempt ends with the refusal as
/// its reason (not an internal error), the bytes stay, and once the origin
/// lets the network back the download resumes from them and is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn when_every_network_is_refused_the_reason_is_the_refusal_and_the_bytes_stay() {
    log_buffer();
    let o = plain(24 * MIB).await;
    let out = TempFile::new("allrefused");
    let (tripped, watch) = once_b_carried(&o, 3601, 2 * MIB, |b| b.refuse_sources = vec![(ip(A), 403)]);
    let err = tokio::time::timeout(Duration::from_secs(60), fails(DownloadRequest::new(o.file_url(), &out.0).unwrap(), one(3601), watch))
        .await
        .expect("the attempt ends");
    let at = tripped.load(Ordering::Relaxed);
    assert!(at >= 2 * MIB);
    // Typed: the refusal the link saw, with its status, not a catch-all.
    assert!(!matches!(err, Error::Other(_)), "the reason is typed, not a catch-all: {err}");
    assert_eq!(err.link_failure(), LinkFailure::Refused, "{err}");
    assert_eq!(err.http_status(), Some(403), "{err}");
    assert!(err.to_string().contains("every link failed"), "{err}");

    o.set(|b| b.refuse_sources.clear());
    let before = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let session = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), quick(), one(3601)).await.unwrap();
    let restored = session.restored_bytes();
    assert!(restored >= 2 * MIB, "the bytes on disk were kept: {restored}");
    session.run(|_| {}).await.expect("resumes and completes");
    assert_eq!(std::fs::read(&out.0).unwrap(), o.body().as_ref(), "the resumed file is exact");
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed) - before;
    assert!(sent < 24 * MIB - restored + 3 * MIB, "only the rest was fetched: {sent} sent, {restored} restored");
    eprintln!("MEASURE allrefused bytes_at_refusal={at} restored={restored} sent_on_resume={sent} size={}", 24 * MIB);
    assert_log_is_clean(&o);
}

/// The control for the evidence rule: a 404 on the only network, with
/// nothing to refresh from, still ends the attempt at once as not found —
/// it is not benched into a wait, and the reason is the origin's answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_404_on_the_only_network_ends_the_attempt_as_not_found_at_once() {
    log_buffer();
    let o = plain(24 * MIB).await;
    let out = TempFile::new("only404");
    let (tripped, watch) = once_b_carried(&o, 3701, 2 * MIB, |b| b.refuse_sources = vec![(ip(A), 404)]);
    let started = Instant::now();
    let err = tokio::time::timeout(Duration::from_secs(40), fails(DownloadRequest::new(o.file_url(), &out.0).unwrap(), one(3701), watch))
        .await
        .expect("the attempt ends");
    assert!(tripped.load(Ordering::Relaxed) >= 2 * MIB);
    assert!(matches!(err, Error::Status { status: 404, .. }), "the origin's own answer, at once: {err}");
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
    assert_log_is_clean(&o);
}

// ── R-11: a restart whose link now refuses, with a page to read ────────────

/// Run A's direct link alone until 8 MiB are on disk, then stop as a kill
/// would; the link expires into 403 meanwhile.
async fn first_run_then_expire(o: &Arc<TestOrigin>, req: &DownloadRequest, tag: u32) {
    let session = DownloadSession::prepare(req.clone(), quick(), one(tag)).await.unwrap();
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let run = tokio::spawn(async move { session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)).await });
    let deadline = Instant::now() + Duration::from_secs(30);
    while committed.load(Ordering::Relaxed) < 8 * MIB {
        assert!(Instant::now() < deadline, "the first run never got far");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    run.abort();
    let _ = run.await;
    o.set(|x| x.bound_links.as_mut().unwrap().expire(ip(A)));
}

/// The download is the direct link the browser handed over, and the page it
/// came from is its referer. After a restart the link answers 403: the page
/// is read again, through the network, for a link of its own; the fresh link
/// is proven against the bytes on disk; the download resumes and is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_whose_link_now_answers_403_is_resolved_from_the_page_it_came_from() {
    log_buffer();
    let o = bound(32 * MIB, Some(403), false).await;
    let out = TempFile::new("restart403");
    let link = o.behaviour_snapshot().bound_links.unwrap().link_for(&origin_url(&o), ip(A));
    let mut req = DownloadRequest::new(link, &out.0).unwrap();
    req.context.referer = Some(o.url(&format!("/file/{KEY}")));
    first_run_then_expire(&o, &req, 3801).await;

    let pages_before = o.stats().path_hits(&format!("/file/{KEY}"));
    let before = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let session = DownloadSession::prepare(req, quick(), one(3801)).await.expect("the page the download came from gives a fresh link");
    let restored = session.restored_bytes();
    assert!(restored >= 6 * MIB, "the bytes on disk were kept: {restored}");
    session.run(|_| {}).await.expect("the resumed download completes");
    assert_eq!(std::fs::read(&out.0).unwrap(), o.body().as_ref(), "the resumed file is exact");
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed) - before;
    assert!(sent < 32 * MIB - restored + 4 * MIB, "only the rest was fetched: {sent} sent, {restored} restored");
    assert!(o.stats().path_hits(&format!("/file/{KEY}")) > pages_before, "the page was read");
    eprintln!("MEASURE restart403 restored={restored} sent_on_resume={sent} size={}", 32 * MIB);
    let log = log_text();
    assert!(log.contains("resolved a fresh link") && log.contains("sampled bytes match"), "{log}");
    assert_log_is_clean(&o);
}

/// The same restart with nothing to read: no referer, no resolver, no
/// evidence. The refusal is the answer, as before, and the bytes stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_whose_link_now_answers_403_fails_closed_without_a_page_to_read() {
    log_buffer();
    let o = bound(32 * MIB, Some(403), false).await;
    let out = TempFile::new("restart403closed");
    let link = o.behaviour_snapshot().bound_links.unwrap().link_for(&origin_url(&o), ip(A));
    let req = DownloadRequest::new(link, &out.0).unwrap();
    first_run_then_expire(&o, &req, 3901).await;

    let err = DownloadSession::prepare(req.clone(), quick(), one(3901)).await.err().expect("nothing to refresh from: refused");
    assert!(matches!(err, Error::Status { status: 403, .. }), "{err}");
    // The bytes and their manifest are still there for an attempt that can use them.
    let kept = voltget_core::resume::ResumeStore::for_destination(&out.0).load().await.unwrap().expect("the manifest was kept");
    assert!(kept.bytes_committed >= 6 * MIB, "the bytes on disk were kept: {}", kept.bytes_committed);
    let part = req.staging.part_path(&out.0);
    assert!(std::fs::metadata(&part).map(|m| m.len() >= 6 * MIB).unwrap_or(false), "the part file was kept: {}", part.display());
    assert_log_is_clean(&o);
}

// ── R-14: cancel while a link is being refreshed ───────────────────────────

/// A provider whose link comes from an API that takes its time: the refresh
/// it serves is long enough to be seen, and to be cancelled in.
#[derive(Debug)]
struct SlowResolver {
    api: String,
}

impl voltget_core::source::SourceResolver for SlowResolver {
    fn provider(&self) -> &'static str {
        "slow_vault"
    }

    fn resolve<'a>(&'a self, client: &'a voltget_core::net::InterfaceClient, ctx: &'a voltget_core::net::context::RequestContext) -> voltget_core::source::BoxFuture<'a, Result<String, voltget_core::source::ResolveError>> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let body = voltget_core::source::fetch_page(client, ctx, &self.api, &|_| true, 64 * 1024).await?;
            let v: serde_json::Value = serde_json::from_str(&body).map_err(|_| voltget_core::source::ResolveError::NoLink)?;
            v.get("url").and_then(|u| u.as_str()).map(str::to_string).ok_or(voltget_core::source::ResolveError::NoLink)
        })
    }
}

/// The download is the link issued to A, with the provider's resolver. B is
/// turned away and asks the provider for a link of its own; while it waits
/// for the answer the user cancels. The session returns at once as
/// cancelled, and the next attempt resumes from what A had written, exactly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_while_a_link_is_being_refreshed_returns_at_once_and_resumes_exactly() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = bound(64 * MIB, None, true).await;
    let out = TempFile::new("cancelrefresh");
    let link = o.behaviour_snapshot().bound_links.unwrap().link_for(&origin_url(&o), ip(A));
    let mut req = DownloadRequest::new(link, &out.0).unwrap();
    req.resolver = Some(Arc::new(SlowResolver { api: o.url(&format!("/api/link/{KEY}")) }));
    let session = DownloadSession::prepare(req.clone(), quick(), two(4001)).await.unwrap();
    let handle = session.handle();
    let cancelled_at: Arc<Mutex<Option<Instant>>> = Arc::default();
    let watch = {
        let (handle, cancelled_at) = (handle.clone(), cancelled_at.clone());
        move |s: &ProgressSnapshot| {
            let refreshing = s.links.iter().any(|l| l.interface_id == 4002 && matches!(l.source, Some(SourceState::Refreshing)));
            let a_carried = s.links.iter().any(|l| l.interface_id == 4001 && l.bytes_committed >= 2 * MIB);
            let mut at = cancelled_at.lock().unwrap();
            if refreshing && a_carried && at.is_none() {
                *at = Some(Instant::now());
                handle.cancel();
            }
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(60), session.run(move |s| watch(&s))).await.expect("the session ends");
    let at = cancelled_at.lock().unwrap().expect("B was seen refreshing its link while A carried the file");
    assert!(matches!(result, Err(Error::Cancelled)), "cancelled: {result:?}");
    assert!(at.elapsed() < Duration::from_secs(5), "returned at once: {:?}", at.elapsed());

    let before = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let session = DownloadSession::prepare(req, quick(), two(4001)).await.unwrap();
    let restored = session.restored_bytes();
    assert!(restored >= 2 * MIB, "the bytes on disk were kept: {restored}");
    session.run(|_| {}).await.expect("resumes and completes");
    assert_eq!(std::fs::read(&out.0).unwrap(), o.body().as_ref(), "the resumed file is exact");
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed) - before;
    assert!(sent < 64 * MIB - restored + 6 * MIB, "only the rest was fetched: {sent} sent, {restored} restored");
    eprintln!("MEASURE cancel returned_after_ms={} restored={restored} sent_on_resume={sent} size={}", at.elapsed().as_millis(), 64 * MIB);
    assert_log_is_clean(&o);
}
