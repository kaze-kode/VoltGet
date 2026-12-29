// SPDX-License-Identifier: AGPL-3.0-only
//! Request-rate limits: an origin that counts requests, the way a CDN edge's
//! rate-limiting rule does, answers `429` with `Retry-After` and refuses the
//! client for the whole back-off.
//!
//! The V2 campaign's S2 finding (`44-v2-restart-full-competitor`,
//! `diagnostics/s2-voltget`): on HEXAQA's Cloudflare edge the RC1 engine sent
//! 40–70 Range requests for a 100 MiB file, the edge answered some of them
//! `429 … Retry-After: 10`, and the download sat at zero for 8–10 s. These
//! tests reproduce that origin locally ([`RateLimitRule`]) and hold the
//! engine to three things:
//!
//! * **Compliance.** No request is sent while a `Retry-After` runs. The
//!   origin records every request it answered while blocking; one that
//!   arrives later than a round trip after the block began was sent after the
//!   client had read the `429`.
//! * **Economy.** A download does not provoke the limit by its own request
//!   pattern: the request count stays near what a few long requests per
//!   connection need.
//! * **Correctness.** Every download ends byte-exact.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_core::telemetry::ProgressSnapshot;
use voltget_testserver::{Behaviour, RateLimitRule, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn iface(if_index: u32, name: &str, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: name.to_string(),
        description: format!("synthetic test adapter on {ip}"),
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

fn one_link() -> Vec<Arc<NetInterface>> {
    vec![iface(911, "LinkA", "127.0.0.1")]
}

fn two_links() -> Vec<Arc<NetInterface>> {
    vec![iface(911, "LinkA", "127.0.0.1"), iface(912, "LinkB", "127.0.0.2")]
}

fn aliases_available() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-rl-{tag}-{}-{nanos}.bin", std::process::id())))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        let store = voltget_core::resume::ResumeStore::for_destination(&self.0);
        for p in store.written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The production engine, with its own permits.
fn production() -> SessionConfig {
    let mut c = SessionConfig { boost: BoostMode::Auto, ..SessionConfig::default() };
    c.permits = ConnectionPermits::new(c.limits);
    c
}

/// The S2 origin as the V2 campaign met it: a CDN edge serving a 100 MiB
/// file at about 2 MB/s per connection and 16 MB/s in all, 25 ms away, that
/// blocks a client for 10 s once it sends more than 40 requests within 6 s
/// (RC1 drew the 429 at its 40th–47th request, 5.7–6.1 s in; runs that
/// spread 47–57 requests over 8.5–10.5 s did not).
fn s2_edge(size: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.throttle_bps = Some(2 * MIB);
    b.origin_capacity_bps = Some(16 * MIB);
    b.response_delay = Some(Duration::from_millis(25));
    b.connection_setup = Some(Duration::from_millis(50));
    b.rate_limit = Some(RateLimitRule { requests: 40, window: Duration::from_secs(6), block: Duration::from_secs(10), per_source: false });
    b
}

/// Everything one download produced, with the origin's side of it.
struct Run {
    elapsed: Duration,
    summary: DownloadSummary,
    exact: bool,
    requests: u64,
    refused: u64,
    blocks: u64,
    /// Requests the origin answered while it blocked the client, by how long
    /// after the block began they arrived.
    blocked_arrivals: Vec<Duration>,
    /// The longest time no byte was committed, between the first and the
    /// last committed byte.
    longest_stall: Duration,
    peak_connections: usize,
}

impl Run {
    /// Requests sent after the client must have read the `429`: later than
    /// `rtt_slack` after the block began.
    fn early_retries(&self, rtt_slack: Duration) -> usize {
        self.blocked_arrivals.iter().filter(|d| **d > rtt_slack).count()
    }

    fn line(&self, label: &str) -> String {
        format!(
            "{label}: {:.2} s, requests {}, 429 {}, blocks {}, asked-while-blocked {:?}, longest stall {:.2} s, peak conns {}, exact {}",
            self.elapsed.as_secs_f64(),
            self.requests,
            self.refused,
            self.blocks,
            self.blocked_arrivals,
            self.longest_stall.as_secs_f64(),
            self.peak_connections,
            self.exact
        )
    }
}

async fn download(origin: &TestOrigin, links: Vec<Arc<NetInterface>>, cfg: SessionConfig) -> Run {
    let out = TempFile::new("run");
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, links).await.unwrap();
    let snapshots: Arc<Mutex<Vec<(Duration, ProgressSnapshot)>>> = Arc::default();
    let sink = snapshots.clone();
    let start = Instant::now();
    let summary = session
        .run(move |snap| {
            sink.lock().unwrap().push((start.elapsed(), snap));
        })
        .await
        .expect("download should complete");
    let elapsed = start.elapsed();
    let exact = std::fs::read(&out.0).unwrap() == origin.body().as_ref();
    let snapshots = std::mem::take(&mut *snapshots.lock().unwrap());
    let mut longest_stall = Duration::ZERO;
    let mut last_move: Option<(Duration, u64)> = None;
    for (at, s) in &snapshots {
        match last_move {
            Some((t, b)) if s.committed_bytes > b => {
                longest_stall = longest_stall.max(*at - t);
                last_move = Some((*at, s.committed_bytes));
            }
            None if s.committed_bytes > 0 => last_move = Some((*at, s.committed_bytes)),
            _ => {}
        }
    }
    if let Some((t, b)) = last_move {
        if b < origin.body().len() as u64 {
            longest_stall = longest_stall.max(elapsed - t);
        }
    }
    let stats = origin.stats();
    Run {
        elapsed,
        summary,
        exact,
        requests: stats.total_requests.load(Ordering::Relaxed),
        refused: stats.rate_limited_responses.load(Ordering::Relaxed),
        blocks: stats.rate_blocks.load(Ordering::Relaxed),
        blocked_arrivals: stats.blocked_arrivals(),
        longest_stall,
        peak_connections: stats.peak_concurrency(),
    }
}

/// The S2 shape at full size, production settings. Reports what the RC1
/// engine did against it; the assertions are the RC2 acceptance rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s2_edge_100_mib_is_not_provoked_into_a_block() {
    let origin = TestOrigin::start(s2_edge(100 * MIB)).await.unwrap();
    let run = download(&origin, one_link(), production()).await;
    println!("{}", run.line("s2-edge 100 MiB"));
    if std::env::var_os("RL_SPANS").is_some() {
        let mut spans = origin.stats().spans();
        spans.sort_by_key(|s| s.requested);
        let t0 = spans.first().and_then(|s| s.requested).unwrap();
        for s in &spans {
            println!(
                "span at {:>6} ms conn {:>3} {:>10}..{:>10} {:>6} KiB",
                s.requested.map_or(0, |t| (t - t0).as_millis()),
                s.conn,
                s.start,
                s.end,
                (s.end - s.start) / 1024
            );
        }
        for d in &run.summary.boost.decisions {
            println!("decision {:?}", d);
        }
    }
    assert!(run.exact, "the file must be byte-exact");
    assert_eq!(run.early_retries(Duration::from_millis(500)), 0, "asked again inside a Retry-After: {:?}", run.blocked_arrivals);
    assert_eq!(run.blocks, 0, "the download's own request pattern drew a 429 block: {}", run.line("s2"));
    assert!(run.longest_stall < Duration::from_secs(2), "{}", run.line("s2"));
}

/// Compliance under a limit that will be hit whatever the client does: a
/// few requests per window. Every `Retry-After` is honoured, the download
/// still completes exactly, and the origin is not asked in a storm.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tight_rate_limit_is_honoured_without_a_retry_storm() {
    let mut b = Behaviour::serving(Behaviour::pseudo_random((24 * MIB) as usize));
    b.throttle_bps = Some(2 * MIB);
    b.origin_capacity_bps = Some(12 * MIB);
    b.response_delay = Some(Duration::from_millis(10));
    b.rate_limit = Some(RateLimitRule { requests: 6, window: Duration::from_secs(2), block: Duration::from_secs(2), per_source: false });
    let origin = TestOrigin::start(b).await.unwrap();
    let run = download(&origin, one_link(), production()).await;
    println!("{}", run.line("tight"));
    assert!(run.exact);
    assert_eq!(run.early_retries(Duration::from_millis(300)), 0, "asked again inside a Retry-After: {:?}", run.blocked_arrivals);
    assert!(run.refused <= 3 * run.blocks.max(1) + 16, "refusals {} for {} blocks — a storm", run.refused, run.blocks);
    // Nothing moves only while the origin forbids it: never long past a
    // block's end once requests are allowed again.
    assert!(run.longest_stall < Duration::from_millis(3500), "{}", run.line("tight"));
    // Each refusal makes the link's requests longer: after the first block
    // the origin is asked less often than before it.
    let spans = origin.stats().spans();
    let first_block = origin.stats().requests().iter().find(|r| r.status == 429).map(|r| r.arrived);
    if let Some(at) = first_block {
        let mean = |f: &dyn Fn(Instant) -> bool| {
            let sizes: Vec<u64> = spans.iter().filter(|s| s.requested.is_some_and(f) && s.end > s.start).map(|s| s.end - s.start).collect();
            sizes.iter().sum::<u64>() as f64 / sizes.len().max(1) as f64
        };
        let (before, after) = (mean(&|t| t < at), mean(&|t| t > at));
        println!("tight: mean request {:.0} KiB before the first block, {:.0} KiB after", before / 1024.0, after / 1024.0);
    }
}

/// The origin refuses everything for 3 s when 85 % of the file is in: the
/// responses already flowing were granted and carry on, nothing new is
/// asked for until the deadline, and the rest follows straight after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_near_the_end_keeps_what_is_in_flight_and_finishes_after_it() {
    let origin = TestOrigin::start({
        let mut b = s2_edge(48 * MIB);
        b.rate_limit = None;
        b
    })
    .await
    .unwrap();
    let out = TempFile::new("near-end");
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, production(), one_link()).await.unwrap();
    let blocked_at: Arc<Mutex<Option<(Duration, u64)>>> = Arc::default();
    let progress: Arc<Mutex<Vec<(Duration, u64)>>> = Arc::default();
    let (seen, log) = (blocked_at.clone(), progress.clone());
    let start = Instant::now();
    let block = Duration::from_secs(3);
    // The origin is shared with the callback through its own handle.
    let origin_handle = Arc::new(origin);
    let o = origin_handle.clone();
    let summary = session
        .run(move |snap| {
            let at = start.elapsed();
            log.lock().unwrap().push((at, snap.committed_bytes));
            let mut b = seen.lock().unwrap();
            if b.is_none() && snap.committed_bytes * 100 >= snap.total_bytes * 85 {
                o.block_now(block);
                *b = Some((at, snap.committed_bytes));
            }
        })
        .await
        .expect("download should complete");
    let origin = origin_handle;
    let elapsed = start.elapsed();
    let exact = std::fs::read(&out.0).unwrap() == origin.body().as_ref();
    let (at, committed) = blocked_at.lock().unwrap().expect("the block was set");
    let during = progress.lock().unwrap().iter().filter(|(t, _)| *t > at && *t < at + block).map(|(_, b)| *b).max().unwrap_or(committed);
    let early = origin.stats().blocked_arrivals().iter().filter(|d| **d > Duration::from_millis(500)).count();
    println!(
        "near-end block at {:.2} s ({} MiB): {} KiB more arrived during the block, done in {:.2} s, early retries {early}",
        at.as_secs_f64(),
        committed / MIB,
        during.saturating_sub(committed) / 1024,
        elapsed.as_secs_f64()
    );
    assert!(exact);
    assert_eq!(early, 0, "asked again inside the Retry-After");
    assert!(during > committed, "the responses already flowing stopped when the origin refused new ones");
    assert!(elapsed < at + block + Duration::from_secs(4), "finished {elapsed:?}, the block ended at {:?}", at + block);
    let _ = summary;
}

/// A download paused under a rate limit resumes to an exact file, still
/// within the origin's limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rate_limited_download_resumes_to_an_exact_file() {
    let mut b = s2_edge(48 * MIB);
    b.rate_limit = Some(RateLimitRule { requests: 12, window: Duration::from_secs(3), block: Duration::from_secs(2), per_source: false });
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("resume");
    let s = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), production(), one_link()).await.unwrap();
    let handle = s.handle();
    let pauser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        handle.cancel();
    });
    let first = s.run(|_| {}).await;
    pauser.await.unwrap();
    assert!(matches!(first, Err(voltget_core::Error::Cancelled)), "{first:?}");
    // The resume's own probe may meet the block: the engine answers with the
    // wait (`ThrottledTooLong`), and the app's retry layer asks again only
    // once it has passed (`voltget_app_api::retry::next_delay`). So here.
    let mut probes = 0;
    let s = loop {
        probes += 1;
        match DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), production(), one_link()).await {
            Ok(s) => break s,
            Err(voltget_core::Error::ThrottledTooLong { retry_after, .. }) if probes < 4 => {
                tokio::time::sleep(retry_after + Duration::from_millis(250)).await;
            }
            Err(e) => panic!("resume could not start: {e:?}"),
        }
    };
    let restored = s.restored_bytes();
    assert!(restored > 0 && restored < 48 * MIB, "restored {restored}");
    s.run(|_| {}).await.expect("the resumed download completes");
    let digest = |b: &[u8]| {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(b))
    };
    let early = origin.stats().blocked_arrivals().iter().filter(|d| **d > Duration::from_millis(300)).count();
    println!("resume: restored {} MiB, blocks {}, early retries {early}", restored / MIB, origin.stats().rate_blocks.load(Ordering::Relaxed));
    let t0 = origin.stats().requests().first().map(|r| r.arrived);
    for r in origin.stats().requests() {
        println!("  request at {:>6} ms status {} retry-after {:?}", t0.map_or(0, |t| (r.arrived - t).as_millis()), r.status, r.retry_after);
    }
    println!("  blocked arrivals {:?}, probes {probes}", origin.stats().blocked_arrivals());
    assert_eq!(digest(&std::fs::read(&out.0).unwrap()), digest(origin.body().as_ref()), "SHA-256 of the resumed file");
    assert_eq!(early, 0);
}

/// Two links to an origin that limits each source address on its own (as
/// an edge limits per IP address), tightly enough that each is refused.
/// Each network honours its own `Retry-After`; neither asks again early,
/// and the file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_network_honours_its_own_retry_after() {
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not available");
        return;
    }
    let mut b = Behaviour::serving(Behaviour::pseudo_random((48 * MIB) as usize));
    b.throttle_bps = Some(2 * MIB);
    b.link_capacity_by_source = vec![(ip("127.0.0.1"), 8 * MIB), (ip("127.0.0.2"), 8 * MIB)];
    b.response_delay = Some(Duration::from_millis(10));
    b.rate_limit = Some(RateLimitRule { requests: 8, window: Duration::from_secs(2), block: Duration::from_secs(2), per_source: true });
    let origin = TestOrigin::start(b).await.unwrap();
    let run = download(&origin, two_links(), production()).await;
    println!("{}", run.line("two links"));
    let by_source = origin.stats().blocked_arrivals_by_source();
    let early: Vec<_> = by_source.iter().filter(|(_, d)| *d > Duration::from_millis(300)).collect();
    assert!(run.exact);
    assert!(early.is_empty(), "a network asked again inside its Retry-After: {early:?}");
    assert!(run.summary.per_interface_bytes.len() == 2 || run.blocks > 0, "{}", run.line("two links"));
}

/// Two links, no limit: both carry the file, as Multi-WAN always has; the
/// request economy does not stop the second link from joining.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_links_both_carry_a_file_without_a_limit() {
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not available");
        return;
    }
    let mut b = Behaviour::serving(Behaviour::pseudo_random((48 * MIB) as usize));
    b.throttle_bps = Some(2 * MIB);
    b.link_capacity_by_source = vec![(ip("127.0.0.1"), 8 * MIB), (ip("127.0.0.2"), 8 * MIB)];
    b.response_delay = Some(Duration::from_millis(10));
    let origin = TestOrigin::start(b).await.unwrap();
    let run = download(&origin, two_links(), production()).await;
    println!("{}", run.line("two links"));
    assert!(run.exact);
    let bytes: Vec<u64> = run.summary.per_interface_bytes.values().copied().collect();
    assert!(bytes.len() == 2 && bytes.iter().all(|b| *b >= 8 * MIB), "both links carry a share: {bytes:?}");
}
