// SPDX-License-Identifier: AGPL-3.0-only
//! Network torture through the public Core API (MP3 Phase N, N4): refusal
//! storms, malformed ranges, a proxy killed mid-transfer, and loops over
//! resets and stalls mid-body.
//!
//! The origin's and the proxy's own records are the evidence: when each
//! request arrived and what it was answered, which address reached the
//! origin, which bytes went out twice. Long runs are `#[ignore]`d and take
//! their size from the environment; each prints its figures.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, DownloadSummary, InterfaceSource, ProxyInput,
    ProxyKind, QueueId, RetryPolicy, RetryTiming, VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, RequestRecord, Route, TestOrigin, TestProxy, TestProxyKind};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn adapter(id: u32, ip: &str) -> NetInterface {
    NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: id,
        name: format!("Torture{id}"),
        description: "synthetic loopback adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec![ip.parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

fn aliases_available() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

impl Harness {
    async fn start(interfaces: Vec<NetInterface>, f: impl FnOnce(&mut CoreConfig)) -> Harness {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-torture-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(interfaces);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.session.checkpoint_interval = Duration::from_millis(100);
        cfg.schedule_ticks = false;
        f(&mut cfg);
        Harness { core: VoltGetCore::start(cfg).await.unwrap(), dir }
    }

    async fn add(&self, url: String, name: &str) -> DownloadId {
        let mut req = CreateDownloadRequest::new(url, "");
        req.file_name = Some(name.into());
        self.core.create_download(req).await.unwrap()
    }

    async fn summary(&self, id: DownloadId) -> DownloadSummary {
        self.core.get_download(id).await.unwrap().summary
    }

    async fn until(&self, id: DownloadId, within: Duration, what: &str, pred: impl Fn(&DownloadSummary) -> bool) -> DownloadSummary {
        let deadline = Instant::now() + within;
        loop {
            let s = self.summary(id).await;
            if pred(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "never {what}: {:?} {} bytes {:?}", s.state, s.downloaded_bytes, s.error);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn terminal(&self, id: DownloadId, within: Duration) -> DownloadSummary {
        self.until(id, within, "finished", |s| s.state.is_terminal()).await
    }
}

/// Retries timed in fractions of a second rather than seconds, as `retry.rs`
/// does; a `Retry-After` is obeyed whatever these say.
fn quick_retries(cfg: &mut CoreConfig) {
    cfg.retry_timing = RetryTiming {
        base: Duration::from_millis(200),
        cap: Duration::from_secs(2),
        tick: Duration::from_millis(20),
    };
}

fn file_bytes(s: &DownloadSummary) -> Vec<u8> {
    std::fs::read(&s.destination).unwrap()
}

// ── N-NET-06: refusal storms ───────────────────────────────────────────────

/// A refusal is the answer the origin gave one download; how long it takes
/// that download's client to hear it and park is the grace allowed to a
/// request it had already committed to send. Requests in that window are
/// counted and printed, never hidden.
const IN_FLIGHT_GRACE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy)]
struct Storm {
    max_concurrent: usize,
    busy_status: u16,
    retry_after: u64,
    /// `force_status` 503 (with this `Retry-After`) for this long, from
    /// once the downloads are moving, then served normally.
    outage: Option<Duration>,
}

#[derive(Debug, Default)]
struct StormFigures {
    requests: usize,
    refusals: usize,
    /// Requests from a download asked to wait, while its wait was running,
    /// past the in-flight grace: the violations.
    early: Vec<String>,
    /// Requests inside the grace, after a refusal.
    in_grace: usize,
    /// Shortest gap between a refusal with a wait and that download's next
    /// request, in milliseconds, against the wait asked for.
    tightest: Option<(u64, u64)>,
    failovers: u64,
    offline_seen: usize,
    failed: usize,
    elapsed: Duration,
}

/// Each download's requests carry its own path, so the origin's request log
/// tells them apart; a refusal binds only the download it answered.
fn audit_waits(log: &[RequestRecord], figures: &mut StormFigures) {
    let mut by_path: BTreeMap<&str, Vec<&RequestRecord>> = BTreeMap::new();
    for r in log {
        by_path.entry(r.path_and_query.as_str()).or_default().push(r);
    }
    figures.requests = log.len();
    for (path, reqs) in by_path {
        for refusal in reqs.iter().filter(|r| matches!(r.status, 429 | 503)) {
            figures.refusals += 1;
            let Some(wait) = refusal.retry_after.as_deref().and_then(|v| v.parse::<u64>().ok()) else { continue };
            if wait == 0 {
                continue;
            }
            let until = refusal.answered + Duration::from_secs(wait);
            for later in reqs.iter().filter(|q| q.arrived > refusal.answered && q.arrived < until) {
                let gap = later.arrived - refusal.answered;
                if gap <= IN_FLIGHT_GRACE {
                    figures.in_grace += 1;
                } else {
                    figures.early.push(format!("{path}: asked again {gap:?} into a {wait}s wait"));
                }
            }
            if let Some(next) = reqs.iter().filter(|q| q.arrived > refusal.answered + IN_FLIGHT_GRACE).map(|q| q.arrived).min() {
                let gap = (next - refusal.answered).as_millis() as u64;
                if figures.tightest.is_none_or(|(g, w)| gap.saturating_sub(w * 1000) < g.saturating_sub(w * 1000)) {
                    figures.tightest = Some((gap, wait));
                }
            }
        }
    }
}

async fn run_storm(storm: Storm, downloads: usize, len: u64, timing: fn(&mut CoreConfig)) -> StormFigures {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len as usize));
    // Slow enough per connection that Volt Boost asks for more.
    b.throttle_bps = Some(2 * MIB);
    b.max_concurrent = Some(storm.max_concurrent);
    b.busy_status = storm.busy_status;
    b.retry_after_secs = Some(storm.retry_after);
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start(vec![adapter(971, "127.0.0.1")], timing).await;
    h.core.set_queue_max_active(QueueId::MAIN, downloads as u32).await.unwrap();

    let started = Instant::now();
    let mut ids = Vec::new();
    for i in 0..downloads {
        ids.push(h.add(origin.url(&format!("/storm-{i}.bin")), &format!("storm-{i}.bin")).await);
    }
    let mut figures = StormFigures::default();
    let mut outage_until = None;
    let mut ended = std::collections::BTreeSet::new();
    let deadline = started + Duration::from_secs(env_or("VOLTGET_STORM_CASE_SECS", 1200));
    loop {
        let mut done = 0;
        for &id in &ids {
            let d = h.core.get_download(id).await.unwrap();
            if let Some(vb) = &d.volt_boost {
                for i in &vb.interfaces {
                    figures.failovers = figures.failovers.max(i.failovers);
                    figures.offline_seen += usize::from(i.state == "offline");
                }
            }
            match d.summary.state {
                DownloadState::Completed => done += 1,
                DownloadState::Failed | DownloadState::Cancelled => {
                    done += 1;
                    if ended.insert(id) {
                        figures.failed += 1;
                        let path = format!("/storm-{}.bin", ids.iter().position(|&x| x == id).unwrap());
                        let asked = origin.stats().requests().iter().filter(|r| r.path_and_query == path).count();
                        println!(
                            "  storm {storm:?}: {path} ended {:?} after {:.1}s and {asked} requests: {:?}",
                            d.summary.state,
                            started.elapsed().as_secs_f64(),
                            d.summary.error.map(|e| e.message)
                        );
                    }
                }
                _ => {}
            }
        }
        if let Some(outage) = storm.outage {
            if outage_until.is_none() && h.summary(ids[0]).await.downloaded_bytes > 0 {
                origin.set(|b| b.force_status = Some(503));
                outage_until = Some(Instant::now() + outage);
            }
            if outage_until.is_some_and(|t| Instant::now() >= t) {
                origin.set(|b| b.force_status = None);
            }
        }
        if done == ids.len() {
            break;
        }
        assert!(Instant::now() < deadline, "storm {storm:?} still running after {:?}", started.elapsed());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    figures.elapsed = started.elapsed();
    for &id in &ids {
        let s = h.summary(id).await;
        if s.state == DownloadState::Completed {
            assert_eq!(sha(&file_bytes(&s)), sha(origin.body().as_ref()), "{storm:?}: {id:?} is not the origin's file");
        }
    }
    audit_waits(&origin.stats().requests(), &mut figures);
    if !figures.early.is_empty() {
        let d = h.core.get_download(ids[0]).await.unwrap();
        println!("  storm {storm:?}: first download's history {:?}", d.history);
    }
    h.core.shutdown().await.unwrap();
    figures
}

/// Prints a storm's figures and returns what it got wrong.
fn check_storm(storm: Storm, f: &StormFigures) -> Vec<String> {
    println!(
        "storm mc={} status={} retry_after={} outage={:?}: {:.1}s, {} requests, {} refusals, {} early, {} in grace, tightest {:?}, failovers {}, offline samples {}, failed {}",
        storm.max_concurrent,
        storm.busy_status,
        storm.retry_after,
        storm.outage,
        f.elapsed.as_secs_f64(),
        f.requests,
        f.refusals,
        f.early.len(),
        f.in_grace,
        f.tightest,
        f.failovers,
        f.offline_seen,
        f.failed
    );
    let mut wrong = Vec::new();
    if !f.early.is_empty() {
        wrong.push(format!("{storm:?}: asked again under a running Retry-After: {:#?}", f.early));
    }
    if f.failovers != 0 || f.offline_seen != 0 {
        wrong.push(format!("{storm:?}: a link that was only refused was benched ({} failovers, {} offline samples)", f.failovers, f.offline_seen));
    }
    if f.failed != 0 {
        wrong.push(format!("{storm:?}: {} downloads ended though the origin was serving", f.failed));
    }
    wrong
}

/// Eight downloads against an origin that takes two at a time and refuses
/// the rest with `Retry-After: 1`: every one finishes intact, no refused
/// download asks again before its wait is over, and no link is benched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eight_downloads_refused_by_a_busy_origin_wait_as_told_and_all_finish() {
    let storm = Storm { max_concurrent: 2, busy_status: 429, retry_after: 1, outage: None };
    let f = run_storm(storm, 8, MIB, quick_retries).await;
    assert!(f.refusals > 0, "the origin never refused: nothing was tested");
    let wrong = check_storm(storm, &f);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The N-NET-06 matrix: `max_concurrent` 1/2/4 × 429/503 × `Retry-After`
/// 0/1/5/60 (`VOLTGET_STORM_RA` to choose), eight downloads each, the cases
/// run side by side; then a 503 outage of `VOLTGET_STORM_OUTAGE_SECS` (30)
/// with `Retry-After: 5` in the middle of eight downloads, and an origin
/// that never comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "N-NET-06 storm matrix: minutes; VOLTGET_STORM_RA, VOLTGET_STORM_OUTAGE_SECS"]
async fn refusal_storm_matrix() {
    let ras: Vec<u64> = std::env::var("VOLTGET_STORM_RA")
        .unwrap_or_else(|_| "0,1,5,60".into())
        .split(',')
        .filter_map(|v| v.trim().parse().ok())
        .collect();
    let mut storms = Vec::new();
    for mc in [1, 2, 4] {
        for status in [429, 503] {
            for &ra in &ras {
                storms.push(Storm { max_concurrent: mc, busy_status: status, retry_after: ra, outage: None });
            }
        }
    }
    let outage = Duration::from_secs(env_or("VOLTGET_STORM_OUTAGE_SECS", 30));
    storms.push(Storm { max_concurrent: 64, busy_status: 503, retry_after: 5, outage: Some(outage) });
    let started = Instant::now();
    // Side by side, a few at a time: all at once ran the machine out of
    // memory (os error 1450) with other work on it.
    let lanes = std::sync::Arc::new(tokio::sync::Semaphore::new(env_or("VOLTGET_STORM_PARALLEL", 3) as usize));
    let runs: Vec<_> = storms
        .iter()
        .map(|&s| {
            let lanes = lanes.clone();
            tokio::spawn(async move {
                let _lane = lanes.acquire_owned().await.unwrap();
                (s, run_storm(s, 8, 4 * MIB, quick_retries).await)
            })
        })
        .collect();
    let mut results = Vec::new();
    for r in runs {
        results.push(r.await.unwrap());
    }
    let wrong: Vec<String> = results.iter().flat_map(|(s, f)| check_storm(*s, f)).collect();
    println!("matrix of {} storms took {:.1}s", results.len(), started.elapsed().as_secs_f64());

    // An origin that never comes back: the download ends, failed, once the
    // retry policy is spent, and only then, each retry after its wait.
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * KIB as usize));
    b.force_status = Some(503);
    b.retry_after_secs = Some(1);
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start(vec![adapter(972, "127.0.0.1")], quick_retries).await;
    let t0 = Instant::now();
    let id = h.add(origin.url("/gone.bin"), "gone.bin").await;
    let s = h.terminal(id, Duration::from_secs(120)).await;
    let mut f = StormFigures::default();
    audit_waits(&origin.stats().requests(), &mut f);
    println!(
        "never returns: {:?} after {:.1}s, {} requests, {:?}",
        s.state,
        t0.elapsed().as_secs_f64(),
        f.requests,
        s.error.as_ref().map(|e| &e.message)
    );
    assert_eq!(s.state, DownloadState::Failed);
    assert!(s.error.as_ref().is_some_and(|e| e.message.contains("503")), "{:?}", s.error);
    assert!(f.requests as u32 > RetryPolicy::default().max_attempts, "gave up before the policy was spent: {} requests", f.requests);
    assert!(f.early.is_empty(), "{:#?}", f.early);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// An origin busy with someone else for a few seconds, refusing everyone
/// else with `Retry-After: 0`, has not gone away: a download refused by it
/// waits its turn instead of spending its whole retry budget in seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-NET-06 busy spell: about 30 s (the rule itself: retry::tests::a_short_retry_after_does_not_shorten_the_backoff)"]
async fn a_download_refused_with_retry_after_zero_outlasts_a_busy_spell() {
    use tokio::io::AsyncWriteExt;
    if !aliases_available() {
        eprintln!("skipping: the other client needs 127.0.0.2");
        return;
    }
    let mut b = Behaviour::serving(Behaviour::pseudo_random(4 * MIB as usize));
    b.max_concurrent = Some(1);
    b.retry_after_secs = Some(0);
    // Someone else, from another address, holds the origin's one slot with
    // a response that trickles.
    b.throttle_by_source = vec![(ip("127.0.0.2"), 4 * KIB)];
    let origin = TestOrigin::start(b).await.unwrap();
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.2:0".parse().unwrap()).unwrap();
    let mut other = socket.connect(origin.addr()).await.unwrap();
    other.write_all(format!("GET /other HTTP/1.1\r\nHost: {}\r\n\r\n", origin.authority()).as_bytes()).await.unwrap();
    let held = Instant::now();
    while origin.stats().active_responses.load(Ordering::Relaxed) == 0 {
        assert!(held.elapsed() < Duration::from_secs(5), "the other client never got its response");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let h = Harness::start(vec![adapter(978, "127.0.0.1")], |_| {}).await;
    let id = h.add(origin.url("/mine.bin"), "mine.bin").await;
    let busy_for = Duration::from_secs(15);
    while held.elapsed() < busy_for {
        let s = h.summary(id).await;
        let asked = origin.stats().requests().iter().filter(|r| r.path_and_query == "/mine.bin").count();
        assert_ne!(
            s.state,
            DownloadState::Failed,
            "gave up {:.1}s into a busy spell, after {asked} requests: {:?}",
            held.elapsed().as_secs_f64(),
            s.error.map(|e| e.message)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let refused = origin.stats().requests().iter().filter(|r| r.path_and_query == "/mine.bin" && r.status == 429).count();
    assert!(refused > 0, "the origin was never busy for this download");
    assert_eq!(origin.stats().active_responses.load(Ordering::Relaxed), 1, "the other client let go early");
    println!("refused {refused} times in {busy_for:?} and still waiting");
    drop(other);
    let done = h.terminal(id, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha(&file_bytes(&done)), sha(origin.body().as_ref()));
}

/// The matrix's outage case on its own: eight downloads, a 30 s run of 503
/// with `Retry-After: 5` once they are moving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-NET-06 outage storm alone: about 35 s"]
async fn eight_downloads_through_a_503_outage_wait_as_told() {
    let storm = Storm { max_concurrent: 64, busy_status: 503, retry_after: 5, outage: Some(Duration::from_secs(30)) };
    let f = run_storm(storm, 8, 4 * MIB, quick_retries).await;
    let wrong = check_storm(storm, &f);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The outage storm with the product's own retry timing, a 10 s
/// `Retry-After` and a 75 s outage. After five refused rounds the only link
/// is benched and the attempt ends, as designed; the download then goes
/// back to the queue on the retry backoff (about 5 s) instead of the wait
/// the origin asked for, and asks again about 5 s early.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-NET-06 outage that ends the attempt: about 2 minutes"]
async fn an_outage_that_ends_the_attempt_still_holds_its_retry_after() {
    let storm = Storm { max_concurrent: 64, busy_status: 503, retry_after: 10, outage: Some(Duration::from_secs(75)) };
    let f = run_storm(storm, 8, 4 * MIB, |_| {}).await;
    check_storm(storm, &f);
    assert!(f.early.is_empty(), "asked again under a running Retry-After: {:#?}", f.early);
    assert_eq!(f.failed, 0);
}

/// A 503 with `Retry-After: 5` arriving mid-download, with the product's
/// own retry timing: the download is not asked for again until the five
/// seconds are over, whichever layer does the asking.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-NET-06 single-download outage: about 25 s"]
async fn a_retry_after_given_mid_download_holds_every_retry_back() {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * MIB as usize));
    b.throttle_bps = Some(2 * MIB);
    b.max_range_len = Some(256 * KIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start(vec![adapter(979, "127.0.0.1")], |_| {}).await;
    let id = h.add(origin.url("/outage.bin"), "outage.bin").await;
    h.until(id, Duration::from_secs(30), "under way", |s| s.downloaded_bytes > 512 * KIB).await;
    origin.set(|b| {
        b.force_status = Some(503);
        b.retry_after_secs = Some(5);
    });
    let t0 = Instant::now();
    let mut states = Vec::new();
    while t0.elapsed() < Duration::from_secs(20) {
        let s = h.summary(id).await;
        let at = format!("{:?}/{:?}", s.state, s.waiting);
        if states.last().map(|(_, l): &(f64, String)| l != &at).unwrap_or(true) {
            states.push((t0.elapsed().as_secs_f64(), at));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    origin.set(|b| b.force_status = None);
    let done = h.terminal(id, Duration::from_secs(120)).await;
    let mut f = StormFigures::default();
    audit_waits(&origin.stats().requests(), &mut f);
    println!("states during the outage {states:?}; {} refusals, {} in grace, early {:?}", f.refusals, f.in_grace, f.early);
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha(&file_bytes(&done)), sha(origin.body().as_ref()));
    assert!(f.early.is_empty(), "asked again under a running Retry-After: {:#?}", f.early);
}

// ── N-NET-07: malformed ranges ─────────────────────────────────────────────

const RANGE_LEN: u64 = 3 * MIB;
const RANGE_PIECE: u64 = 128 * KIB;

/// What a case does to the origin, and when.
#[derive(Clone, Copy, Debug, PartialEq)]
enum When {
    FromStart,
    /// Once this many bytes are on disk.
    After(u64),
}

struct RangeCase {
    name: &'static str,
    when: When,
    apply: fn(&mut Behaviour),
    /// The file itself changes: a completed file must be all of the new one,
    /// and the bytes already on disk are the old one's.
    changes_file: bool,
}

fn new_body() -> bytes::Bytes {
    let mut v = Behaviour::pseudo_random(RANGE_LEN as usize).to_vec();
    v.iter_mut().for_each(|b| *b ^= 0x5A);
    v.into()
}

fn range_cases() -> Vec<RangeCase> {
    let mid = When::After(512 * KIB);
    vec![
        RangeCase { name: "content-range wrong start, from the start", when: When::FromStart, apply: |b| b.content_range_override = Some(format!("bytes 1048576-1049599/{RANGE_LEN}")), changes_file: false },
        RangeCase { name: "content-range wrong total, from the start", when: When::FromStart, apply: |b| b.content_range_override = Some("bytes 0-1023/999".into()), changes_file: false },
        RangeCase { name: "content-range unknown total, from the start", when: When::FromStart, apply: |b| b.content_range_override = Some("bytes 0-1023/*".into()), changes_file: false },
        RangeCase { name: "content-range wrong start, mid-download", when: mid, apply: |b| b.content_range_override = Some(format!("bytes 1048576-1049599/{RANGE_LEN}")), changes_file: false },
        RangeCase { name: "content-range wrong end, mid-download", when: mid, apply: |b| b.content_range_override = Some(format!("bytes 0-10/{RANGE_LEN}")), changes_file: false },
        RangeCase { name: "content-range wrong total, mid-download", when: mid, apply: |b| b.content_range_override = Some("bytes 0-1023/999".into()), changes_file: false },
        RangeCase { name: "content-range unknown total, mid-download", when: mid, apply: |b| b.content_range_override = Some("bytes 0-1023/*".into()), changes_file: false },
        RangeCase { name: "content-range start past the total, mid-download", when: mid, apply: |b| b.content_range_override = Some("bytes 2000000-2001023/1000".into()), changes_file: false },
        RangeCase { name: "content-range unparseable, mid-download", when: mid, apply: |b| b.content_range_override = Some("bytes garbage".into()), changes_file: false },
        RangeCase { name: "content-range in another unit, mid-download", when: mid, apply: |b| b.content_range_override = Some("items 0-1/2".into()), changes_file: false },
        RangeCase { name: "200 for a range, advertising ranges, from the start", when: When::FromStart, apply: |b| { b.support_ranges = false; b.claim_ranges_anyway = true; }, changes_file: false },
        RangeCase { name: "200 for a range, mid-download", when: mid, apply: |b| b.support_ranges = false, changes_file: false },
        RangeCase { name: "200 for a range still advertising ranges, mid-download", when: mid, apply: |b| { b.support_ranges = false; b.claim_ranges_anyway = true; }, changes_file: false },
        RangeCase { name: "ranges capped at 11000 bytes, from the start", when: When::FromStart, apply: |b| b.max_range_len = Some(11_000), changes_file: false },
        RangeCase { name: "ranges capped at 64 KiB, mid-download", when: mid, apply: |b| b.max_range_len = Some(64 * KIB), changes_file: false },
        RangeCase { name: "file grows, same validator, mid-download", when: mid, apply: |b| { let mut v = b.body.to_vec(); v.extend_from_slice(&[7u8; 4096]); b.body = v.into(); }, changes_file: true },
        RangeCase { name: "file shrinks, same validator, mid-download", when: mid, apply: |b| b.body = b.body.slice(..(RANGE_LEN - 4096) as usize), changes_file: true },
        RangeCase { name: "file replaced, new etag, mid-download", when: mid, apply: |b| { b.body = new_body(); b.etag = Some("\"v2\"".into()); }, changes_file: true },
        RangeCase { name: ETAG_DROPPED, when: mid, apply: |b| { b.body = new_body(); b.etag = None; b.last_modified = Some("Thu, 22 Oct 2026 07:28:00 GMT".into()); }, changes_file: true },
        RangeCase { name: "file replaced, etag dropped, new last-modified, If-Range honoured, mid-download", when: mid, apply: |b| { b.body = new_body(); b.etag = None; b.last_modified = Some("Thu, 22 Oct 2026 07:28:00 GMT".into()); b.honour_if_range = true; }, changes_file: true },
        RangeCase { name: "virtual file grows, mid-download", when: mid, apply: |b| b.virtual_len = Some(RANGE_LEN + 4096), changes_file: true },
    ]
}

/// Bytes in a part file that differ from the file at the same offset.
/// Unwritten space reads as zero, so only non-zero bytes are compared;
/// `alt` is another version a byte may also come from.
fn misplaced_bytes(part: &[u8], body: &[u8], alt: Option<&[u8]>) -> usize {
    part.iter()
        .enumerate()
        .filter(|&(i, &b)| b != 0 && body.get(i) != Some(&b) && alt.and_then(|a| a.get(i)) != Some(&b))
        .count()
}

/// One case: one attempt against the malformed origin, then the origin
/// repaired and the download resumed. Returns a line for the log.
async fn run_range_case(case: &RangeCase) -> String {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(RANGE_LEN as usize));
    // Slow, and in pieces, so that "mid-download" is a moment that exists
    // and requests are still being made after it.
    b.origin_capacity_bps = Some(3 * MIB);
    b.max_range_len = Some(RANGE_PIECE);
    let virtual_case = case.name.starts_with("virtual");
    if virtual_case {
        b.virtual_len = Some(RANGE_LEN);
    }
    if case.when == When::FromStart {
        (case.apply)(&mut b);
    }
    let origin = TestOrigin::start(b).await.unwrap();
    let old: Vec<u8> = if virtual_case {
        (0..RANGE_LEN).map(voltget_testserver::virtual_byte).collect()
    } else {
        origin.body().to_vec()
    };
    let h = Harness::start(vec![adapter(973, "127.0.0.1")], |_| {}).await;
    h.core.set_retry_policy(RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    let id = h.add(origin.file_url(), "ranges.bin").await;
    let mut changed_at = Instant::now();
    if let When::After(n) = case.when {
        let s = h.until(id, Duration::from_secs(60), "reached the trigger", |s| s.downloaded_bytes >= n || s.state.is_terminal()).await;
        assert!(!s.state.is_terminal(), "{}: finished before the origin changed", case.name);
        origin.set(case.apply);
        changed_at = Instant::now();
    }
    let first = h.terminal(id, Duration::from_secs(120)).await;
    let current: Vec<u8> = match origin.behaviour_snapshot().virtual_len {
        Some(n) => (0..n).map(voltget_testserver::virtual_byte).collect(),
        None => origin.body().to_vec(),
    };
    let mut line = format!("{}: first attempt {:?}", case.name, first.state);
    match first.state {
        DownloadState::Completed => {
            // A file that changed while every remaining range was already
            // being answered from the old one may complete as the old one:
            // whole, never mixed.
            let got = file_bytes(&first);
            let whole_old = case.changes_file && got == old;
            let requests_after = origin.stats().requests().iter().filter(|r| r.arrived > changed_at).count();
            line += &format!(" as the {} file; {requests_after} requests after the change", if got == current { "current" } else if whole_old { "old" } else { "WRONG" });
            assert!(
                got == current || whole_old,
                "{}: completed with a file that is neither the origin's old nor its current one ({} bytes, origin has {}; {} bytes differ from the old, {} from the current; {requests_after} requests after the change)",
                case.name,
                got.len(),
                current.len(),
                got.iter().zip(&old).filter(|(a, b)| a != b).count(),
                got.iter().zip(&current).filter(|(a, b)| a != b).count(),
            );
            return line;
        }
        DownloadState::Failed => {
            let e = first.error.clone().expect("a failure says why");
            assert!(!e.message.trim().is_empty(), "{}: failed without a reason", case.name);
            line += &format!(" ({:?}: {})", e.code, e.message);
            assert!(!Path::new(&first.destination).exists(), "{}: a failed download left a file under its final name", case.name);
        }
        s => panic!("{}: ended {s:?}", case.name),
    }
    if let Some(part) = h.core.partial_file(id).await.filter(|p| p.exists()) {
        let bytes = std::fs::read(&part).unwrap();
        let wrong = misplaced_bytes(&bytes, &old, case.changes_file.then_some(current.as_slice()));
        line += &format!("; part file {} bytes, {wrong} misplaced", bytes.len());
        assert_eq!(wrong, 0, "{}: bytes written at the wrong offset", case.name);
    }

    // Repaired (a changed file stays changed): resuming must either finish
    // with exactly what the origin now serves, or say why not.
    origin.set(|b| {
        b.content_range_override = None;
        b.support_ranges = true;
        b.claim_ranges_anyway = false;
        b.max_range_len = Some(RANGE_PIECE);
    });
    h.core.resume(id).await.unwrap();
    let second = h.terminal(id, Duration::from_secs(120)).await;
    line += &format!("; after repair {:?}", second.state);
    match second.state {
        DownloadState::Completed => assert!(file_bytes(&second) == current, "{}: resumed into a file that is not the origin's", case.name),
        DownloadState::Failed => {
            let e = second.error.expect("a failure says why");
            assert!(case.changes_file, "{}: a repaired origin still failed: {}", case.name, e.message);
            line += &format!(" ({:?}: {})", e.code, e.message);
        }
        s => panic!("{}: ended {s:?} after the repair", case.name),
    }
    h.core.shutdown().await.unwrap();
    line
}

/// The one case that completes a file of two versions; see
/// [`a_file_replaced_mid_download_that_drops_its_etag_is_not_mixed`].
const ETAG_DROPPED: &str = "file replaced, etag dropped, new last-modified, mid-download";

/// N-NET-07: twenty malformed-range and changed-file cases. Each ends with
/// the exact file or a stated failure and nothing under the final name; no
/// byte is ever written where it does not belong; and once the origin is
/// repaired, resuming gives exactly the origin's file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-NET-07 malformed-range table: about ten seconds, twenty downloads side by side"]
async fn malformed_ranges_never_misplace_a_byte() {
    let cases = range_cases();
    let runs: Vec<_> = cases
        .into_iter()
        .filter(|c| c.name != ETAG_DROPPED)
        .map(|c| tokio::spawn(async move { run_range_case(&c).await }))
        .collect();
    let mut failures = Vec::new();
    for r in runs {
        match r.await {
            Ok(line) => println!("{line}"),
            Err(e) => failures.push(e.to_string()),
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A file republished mid-download by an origin that ignores `If-Range`,
/// whose responses now carry no ETag but a new Last-Modified: the probe saw
/// both, so a response without the tag is held to the Last-Modified, and the
/// download stops as changed instead of joining the new version's ranges to
/// the old one's (N-NET-07: before the fix it completed a mixed file).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_replaced_mid_download_that_drops_its_etag_is_not_mixed() {
    let case = range_cases().into_iter().find(|c| c.name == ETAG_DROPPED).unwrap();
    println!("{}", run_range_case(&case).await);
}

// ── N-NET-08: a temporary DNS failure ──────────────────────────────────────

/// The origin's name stops resolving for a while mid-download, and its
/// connections are cut so new ones have to look it up: the download waits,
/// takes up again when the name resolves, and finishes exact. It is never
/// left failed. `retry.rs` covers a name that never resolves, before the
/// start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dns_outage_mid_download_is_waited_out() {
    use voltget_core::net::client::test_dns;
    let len = 24 * MIB;
    let body = Behaviour::pseudo_random(len as usize);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(2 * MIB);
    // A response heeds this only if it was so when it started.
    b.sources_die_open = true;
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start(vec![adapter(976, "127.0.0.1")], quick_retries).await;
    // By name: the address alone never goes through the resolver.
    let url = format!("http://localhost:{}/file", origin.addr().port());
    let id = h.add(url, "dns.bin").await;
    h.until(id, Duration::from_secs(30), "2 MiB in", |s| s.downloaded_bytes >= 2 * MIB).await;

    // The name goes for 6 s; for the first 2 every answer is cut, those
    // under way too, so each connection has to be made again, and none can
    // be. (Until 104 only new answers were cut: the eight under way held the
    // whole file, and the outage was met only if one of them was split near
    // its end. 5 of 340 runs finished first.)
    let outage = Duration::from_secs(6);
    test_dns::fail_for("localhost", outage);
    origin.set(|b| {
        b.fail_after_bytes = Some(0);
        b.fail_sources = vec!["127.0.0.1".parse().unwrap()];
    });
    let t0 = Instant::now();
    let mut met_it = false;
    let mut cut = true;
    let done = loop {
        let s = h.summary(id).await;
        assert_ne!(s.state, DownloadState::Failed, "a DNS outage left the download failed: {:?}", s.error);
        met_it |= s.error.as_ref().is_some_and(|e| e.message.contains("resolve"));
        if cut && t0.elapsed() >= Duration::from_secs(2) {
            origin.set(|b| {
                b.fail_after_bytes = None;
                b.fail_sources.clear();
            });
            cut = false;
        }
        if s.state.is_terminal() {
            break s;
        }
        assert!(t0.elapsed() < Duration::from_secs(120), "not done 120 s after the outage: {:?} {} bytes", s.state, s.downloaded_bytes);
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(met_it, "the download met the outage (an error saying the name did not resolve); it ended {:?} after {:?} of a {outage:?} outage, last error {:?}", done.state, t0.elapsed(), done.error);
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert!(t0.elapsed() >= outage, "it could not have finished before the name came back");
    assert_eq!(sha(&file_bytes(&done)), sha(&body), "exact");
}

// ── N-NET-10: the proxy goes away mid-transfer ─────────────────────────────

/// One run: a download from 127.0.0.2 through a proxy on 127.0.0.1, the
/// proxy killed (listener and every tunnel) once `cut_at` bytes are on disk,
/// started again on the same port `outage` later. The origin must only ever
/// see the proxy's address.
async fn proxy_cut(kind: TestProxyKind, cut_at: u64, outage: Duration) -> String {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(4 * MIB as usize));
    b.max_range_len = Some(256 * KIB);
    b.origin_capacity_bps = Some(2 * MIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let proxy = TestProxy::start(kind, None).await.unwrap();
    let at: SocketAddr = proxy.addr;
    let h = Harness::start(vec![adapter(974, "127.0.0.2")], quick_retries).await;
    h.core
        .set_proxy(Some(ProxyInput {
            kind: if kind == TestProxyKind::Http { ProxyKind::Http } else { ProxyKind::Socks5 },
            host: "127.0.0.1".into(),
            port: at.port(),
            username: None,
            password: None,
            windows_sign_in: false,
            plain_http_via_get: false,
        }))
        .await
        .unwrap();
    let id = h.add(origin.file_url(), "through-proxy.bin").await;
    h.until(id, Duration::from_secs(60), "reached the cut", |s| s.downloaded_bytes >= cut_at).await;
    let tunnels_before = proxy.stats.tunnels.load(Ordering::Relaxed);
    drop(proxy);
    let cut = Instant::now();
    let mut states = BTreeMap::<String, u32>::new();
    while cut.elapsed() < outage {
        let s = h.summary(id).await;
        assert_ne!(s.state, DownloadState::Failed, "the proxy being away failed the download: {:?}", s.error);
        assert_ne!(s.state, DownloadState::Completed, "finished with the proxy away");
        *states.entry(format!("{:?}/{:?}", s.state, s.waiting)).or_default() += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let at_restart = h.summary(id).await.downloaded_bytes;
    let proxy = TestProxy::start_at(at, kind, None).await.unwrap();
    let back = Instant::now();
    h.until(id, Duration::from_secs(60), "moved again", |s| s.downloaded_bytes > at_restart || s.state.is_terminal()).await;
    let resumed_in = back.elapsed();
    let done = h.terminal(id, Duration::from_secs(120)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha(&file_bytes(&done)), sha(origin.body().as_ref()), "not byte-exact");
    let sources = origin.stats().sources();
    assert_eq!(
        sources.keys().copied().collect::<Vec<_>>(),
        vec![ip("127.0.0.1")],
        "the origin was reached other than through the proxy: {sources:?}"
    );
    let tunnels_after = proxy.stats.tunnels.load(Ordering::Relaxed);
    assert!(tunnels_after >= 1, "it finished without the restarted proxy");
    let resent = origin.stats().body_bytes_sent.load(Ordering::Relaxed).saturating_sub(4 * MIB);
    let line = format!(
        "{kind:?} cut at {} KiB: tunnels {tunnels_before} + {tunnels_after}, moved again {resumed_in:?} after the restart, re-sent {} KiB, origin connections {}, states while away {states:?}",
        cut_at / KIB,
        resent / KIB,
        origin.stats().connections_total()
    );
    h.core.shutdown().await.unwrap();
    line
}

/// N-NET-10: `VOLTGET_PROXY_CUTS` (10) cuts for each of HTTP CONNECT and
/// SOCKS5, at points spread over the file, each with a
/// `VOLTGET_PROXY_OUTAGE_SECS` (5) outage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-NET-10 proxy cuts: about 20 x 8 s; VOLTGET_PROXY_CUTS, VOLTGET_PROXY_OUTAGE_SECS"]
async fn a_proxy_that_goes_away_mid_transfer_is_waited_for_and_never_bypassed() {
    if !aliases_available() {
        eprintln!("skipping: needs 127.0.0.2 to tell a direct connection from a proxied one");
        return;
    }
    let cuts = env_or("VOLTGET_PROXY_CUTS", 10);
    let outage = Duration::from_secs(env_or("VOLTGET_PROXY_OUTAGE_SECS", 5));
    for kind in [TestProxyKind::Http, TestProxyKind::Socks5] {
        for i in 0..cuts {
            let cut_at = 128 * KIB + i * (3 * MIB / cuts.max(1));
            println!("{}", proxy_cut(kind, cut_at, outage).await);
        }
    }
}

// ── N-NET-11: resets mid-body ──────────────────────────────────────────────

/// N-NET-11: `VOLTGET_RESET_RUNS` (50) downloads, alternating a body cut
/// after a varying number of bytes on every response and a route that
/// answers 503 to its first one to three requests. Each finishes intact;
/// the figures are requests made and bytes the origin sent twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-NET-11 reset loop: about nine minutes (a 16 KiB cut costs 100 s); VOLTGET_RESET_RUNS"]
async fn resets_mid_body_loop() {
    let runs = env_or("VOLTGET_RESET_RUNS", 50);
    let cuts = [16 * KIB, 64 * KIB, 200 * KIB, 512 * KIB, MIB];
    let (mut pass, mut requests, mut resent) = (0u64, Vec::new(), Vec::new());
    for i in 0..runs {
        let len = 3 * MIB;
        let body = Behaviour::pseudo_random(len as usize);
        let mut b = Behaviour::serving(body.clone());
        let (what, url_path) = if i % 2 == 0 {
            let cut = cuts[(i / 2) as usize % cuts.len()];
            b.fail_after_bytes = Some(cut);
            // Paced, so what is sent before the cut reaches the wire.
            b.throttle_bps = Some(32 * MIB);
            (format!("cut after {} KiB", cut / KIB), "/file".to_string())
        } else {
            let n = 1 + (i / 2) as u32 % 3;
            b.routes = vec![Route::new("/route.bin", "application/octet-stream", body.clone()).failing_first(n)];
            (format!("503 to the first {n}"), "/route.bin".to_string())
        };
        let origin = TestOrigin::start(b).await.unwrap();
        let h = Harness::start(vec![adapter(975, "127.0.0.1")], quick_retries).await;
        let t0 = Instant::now();
        let id = h.add(origin.url(&url_path), "reset.bin").await;
        let mut over = false;
        let done = loop {
            let s = h.summary(id).await;
            over |= s.total_bytes.is_some_and(|t| s.downloaded_bytes > t);
            if s.state.is_terminal() {
                break s;
            }
            assert!(t0.elapsed() < Duration::from_secs(120), "run {i} ({what}) never finished: {:?}", s.state);
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let ok = done.state == DownloadState::Completed && !over && sha(&file_bytes(&done)) == sha(&body);
        let reqs = origin.stats().total_requests.load(Ordering::Relaxed);
        let sent = origin.stats().body_bytes_sent.load(Ordering::Relaxed);
        println!(
            "run {i:2} {what:>18}: {:?} in {:.2}s, {reqs} requests, {} KiB re-sent{}",
            done.state,
            t0.elapsed().as_secs_f64(),
            sent.saturating_sub(len) / KIB,
            if over { ", PROGRESS OVER TOTAL" } else { "" }
        );
        pass += u64::from(ok);
        requests.push(reqs);
        resent.push(sent.saturating_sub(len));
        h.core.shutdown().await.unwrap();
    }
    println!(
        "resets: {pass}/{runs} intact; requests min {} max {} mean {:.1}; re-sent KiB max {} mean {:.0}",
        requests.iter().min().unwrap(),
        requests.iter().max().unwrap(),
        requests.iter().sum::<u64>() as f64 / runs as f64,
        resent.iter().max().unwrap() / KIB,
        resent.iter().sum::<u64>() as f64 / runs as f64 / KIB as f64
    );
    assert_eq!(pass, runs);
}

// ── N-NET-12: stalls mid-body ──────────────────────────────────────────────

/// From the moment a response went quiet (its last byte before the stall)
/// to the arrival of the request that took over the offset after it: the
/// origin's own spans.
fn takeover_times(origin: &TestOrigin, quiet_after: u64, from: Option<IpAddr>) -> Vec<Duration> {
    let spans = origin.stats().spans();
    let mut out = Vec::new();
    for s in spans.iter().filter(|s| from.is_none_or(|ip| s.source == ip) && s.end - s.start == quiet_after) {
        let Some(quiet) = s.last_byte else { continue };
        let next = s.end;
        if let Some(t) = spans
            .iter()
            .filter(|t| t.start <= next && next < t.end.max(t.start + 1) && t.requested.is_some_and(|r| r > quiet))
            .filter_map(|t| t.requested)
            .min()
        {
            out.push(t - quiet);
        }
    }
    out
}

/// N-NET-12: `VOLTGET_STALL_RUNS` (20) downloads, alternating one response
/// that goes silent mid-body for good (one link) and a second link whose
/// every response pauses for 10 s mid-body. Each finishes intact, and the
/// silent range is taken over (lease takeover, 6 s), not waited out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-NET-12 stall loop: about three minutes; VOLTGET_STALL_RUNS"]
async fn stalls_mid_body_loop() {
    let runs = env_or("VOLTGET_STALL_RUNS", 20);
    let two_links = aliases_available();
    let pause = Duration::from_secs(10);
    let quiet_after = 64 * KIB;
    let (mut pass, mut all) = (0u64, Vec::new());
    for i in 0..runs {
        let len = 3 * MIB;
        let body = Behaviour::pseudo_random(len as usize);
        let mut b = Behaviour::serving(body.clone());
        // Paced per connection, so Volt Boost runs several and one is free to
        // take a silent range over (with one connection there is nobody to,
        // and the 20 s body idle limit is the designed way out); in pieces,
        // so requests are still being made once the stall is armed.
        b.throttle_bps = Some(MIB);
        b.max_range_len = Some(256 * KIB);
        let paused = i % 2 == 1 && two_links;
        let (what, interfaces, from) = if paused {
            b.pause_sources = vec![(ip("127.0.0.2"), quiet_after, pause)];
            ("pause 10 s on link 2", vec![adapter(976, "127.0.0.1"), adapter(977, "127.0.0.2")], Some(ip("127.0.0.2")))
        } else {
            ("one silent response", vec![adapter(976, "127.0.0.1")], None)
        };
        let origin = TestOrigin::start(b).await.unwrap();
        let h = Harness::start(interfaces, |_| {}).await;
        let t0 = Instant::now();
        let id = h.add(origin.file_url(), "stall.bin").await;
        if !paused {
            // Armed once the download is under way, so the stall lands on
            // a range rather than the first request.
            h.until(id, Duration::from_secs(30), "started", |s| s.downloaded_bytes > 0 || s.state.is_terminal()).await;
            origin.set(|b| {
                b.stall_sources = vec![(ip("127.0.0.1"), quiet_after)];
                b.stall_limit = Some(1);
            });
        }
        let done = h.terminal(id, Duration::from_secs(120)).await;
        let elapsed = t0.elapsed();
        let ok = done.state == DownloadState::Completed && sha(&file_bytes(&done)) == sha(&body);
        let takeovers = takeover_times(&origin, quiet_after, from);
        let stalled = origin.stats().stalled_responses.load(Ordering::Relaxed);
        println!(
            "run {i:2} {what}: {:?} in {:.2}s, stalled responses {stalled}, takeovers {:?}",
            done.state,
            elapsed.as_secs_f64(),
            takeovers.iter().map(|d| format!("{:.2}s", d.as_secs_f64())).collect::<Vec<_>>()
        );
        assert!(ok, "run {i} ({what}): {:?} {:?}", done.state, done.error);
        assert!(paused || stalled == 1, "run {i} ({what}): the stall did not happen once ({stalled})");
        assert!(!takeovers.is_empty(), "run {i} ({what}): no silent range was taken over");
        // Not waited out: sooner than the silence itself would have ended
        // (the 20 s body idle limit, or the 10 s pause).
        let limit = if paused { pause } else { Duration::from_secs(20) };
        assert!(takeovers.iter().all(|t| *t < limit), "run {i} ({what}): waited out: {takeovers:?}");
        pass += u64::from(ok);
        all.extend(takeovers);
        h.core.shutdown().await.unwrap();
    }
    all.sort();
    if !all.is_empty() {
        println!(
            "stalls: {pass}/{runs} intact; {} takeovers, min {:.2}s median {:.2}s max {:.2}s",
            all.len(),
            all[0].as_secs_f64(),
            all[all.len() / 2].as_secs_f64(),
            all[all.len() - 1].as_secs_f64()
        );
    }
    assert_eq!(pass, runs);
}
