// SPDX-License-Identifier: AGPL-3.0-only
//! Volt Boost end to end: the controller, the scheduler and the ledger driving
//! real downloads against a local origin that models real constraints.
//!
//! # What the test origin models
//!
//! * `throttle_bps` — a **per-connection** limit. More connections genuinely
//!   add throughput, which is the case Volt Boost exists for.
//! * `origin_capacity_bps` — a **shared** origin limit. More connections split
//!   the same bytes.
//! * `contention` — an origin that gets *slower* with more connections.
//! * `link_capacity_by_source` — a **shared per-adapter** limit, so two loopback
//!   source addresses behave like two links of different capacity.
//! * `max_concurrent` — a concurrency limit enforced with 429.
//!
//! All of it is local and deterministic in shape. None of it proves anything
//! about physical NICs; see `real_nic_aggregation` in `multilink.rs`.
//!
//! # The benchmark
//!
//! `volt_boost_benchmark` is `#[ignore]`d: it runs every scenario class twice
//! (Volt Boost Off as the baseline, then Auto) with production controller
//! settings, and writes `target/volt-boost-bench/results.{json,md}`. Run it with
//!
//! ```text
//! cargo test --release -p voltget-core --test volt_boost -- --ignored --nocapture
//! ```

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::limiter::{RateLimiter, RateLimits};
use voltget_core::scheduler::boost::{BoostMode, ConnectionLimits, Why};
use voltget_core::session::{
    ConnectionPermits, DownloadRequest, DownloadSession, DownloadSummary, SessionConfig,
};
use voltget_core::telemetry::{BoostState, ProgressSnapshot};
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

// ── fixtures ───────────────────────────────────────────────────────────────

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

fn aliases_available() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

const A: &str = "127.0.0.1";
const B: &str = "127.0.0.2";

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn one_link() -> Vec<Arc<NetInterface>> {
    vec![iface(901, "LinkA", A)]
}

fn two_links() -> Vec<Arc<NetInterface>> {
    vec![iface(901, "LinkA", A), iface(902, "LinkB", B)]
}

/// Engine settings scaled down so a controller decision takes under a second
/// instead of three. Every *rule* is the production one; only the clocks and
/// sizes are shorter, so a test finishes in seconds.
fn quick(mode: BoostMode) -> SessionConfig {
    let mut c = SessionConfig {
        boost: mode,
        telemetry_interval: Duration::from_millis(100),
        checkpoint_interval: Duration::from_millis(500),
        ..SessionConfig::default()
    };
    c.controller.observation_window = Duration::from_millis(900);
    c.controller.settle = Duration::from_millis(300);
    c.controller.ceiling_hold = Duration::from_secs(4);
    c.controller.max_ceiling_hold = Duration::from_secs(16);
    c.controller.throttle_hold = Duration::from_secs(3);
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
    /// A name no other test of this process has. The clock alone does not
    /// make one: every test here starts at once and most share the tag
    /// "run", and two of them read the same 100 ns tick in 1 of 230 starts
    /// of this binary (102). They then downloaded into one part file, the
    /// first to finish took it away, and the other failed saying its file
    /// had been replaced.
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "voltget-vb-{tag}-{}-{}-{}.bin",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        Self(p)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        // A download that ends paused or failed leaves its part file: up to
        // 256 MiB a test, and every run of this file left them in TEMP.
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        // The manifest, its backup and the temporary copy a save goes
        // through: the backup outlived the test until this took it too.
        let store = voltget_core::resume::ResumeStore::for_destination(&self.0);
        for p in store.written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Everything one download produced.
struct Run {
    /// When it began: what `elapsed` and the snapshots' times count from.
    started: Instant,
    elapsed: Duration,
    summary: DownloadSummary,
    snapshots: Vec<(Duration, ProgressSnapshot)>,
    exact: bool,
    server_peak: usize,
    server_429: u64,
    cpu: Option<Duration>,
    peak_working_set: Option<u64>,
    /// Most OS handles the process held while the download ran.
    peak_handles: Option<u64>,
}

async fn download(
    origin: &TestOrigin,
    links: Vec<Arc<NetInterface>>,
    cfg: SessionConfig,
    mid_flight: impl FnOnce(&TestOrigin) + Send,
    mid_flight_after: Duration,
) -> Run {
    download_watched(origin, links, cfg, mid_flight, mid_flight_after, |_, _| {}).await
}

/// The same, but every snapshot is also handed to `watch` as it arrives, with
/// the time it arrived.
///
/// A scenario that has to react to something the engine decided — a link being
/// declared offline, say — can then wait for it to have happened instead of
/// guessing when it will have, which is the difference between a test that
/// passes on an idle machine and one that passes on a busy one.
async fn download_watched(
    origin: &TestOrigin,
    links: Vec<Arc<NetInterface>>,
    cfg: SessionConfig,
    mid_flight: impl FnOnce(&TestOrigin) + Send,
    mid_flight_after: Duration,
    watch: impl Fn(&ProgressSnapshot, Duration) + Send + Sync + 'static,
) -> Run {
    let out = TempFile::new("run");
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, links).await.unwrap();

    let snapshots: Arc<Mutex<Vec<(Duration, ProgressSnapshot)>>> = Arc::default();
    let sink = snapshots.clone();
    let start = Instant::now();

    let stop_sampling = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sampler = {
        let stop = stop_sampling.clone();
        tokio::spawn(async move {
            let (mut peak, mut handles) = (0u64, 0u64);
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                if let Some(ws) = process::working_set() {
                    peak = peak.max(ws);
                }
                if let Some(h) = process::handles() {
                    handles = handles.max(h);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            (peak, handles)
        })
    };
    let cpu_before = process::cpu_time();

    let run = session.run(move |snap| {
        let at = start.elapsed();
        watch(&snap, at);
        sink.lock().unwrap().push((at, snap));
    });
    let poke = async {
        tokio::time::sleep(mid_flight_after).await;
        mid_flight(origin);
    };
    let (result, ()) = tokio::join!(run, poke);
    let elapsed = start.elapsed();

    stop_sampling.store(true, std::sync::atomic::Ordering::Relaxed);
    let (peak_ws, peak_handles) = match sampler.await {
        Ok((ws, h)) => ((ws > 0).then_some(ws), (h > 0).then_some(h)),
        Err(_) => (None, None),
    };
    let cpu = match (cpu_before, process::cpu_time()) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a)),
        _ => None,
    };

    let summary = result.expect("download should complete");
    let exact = std::fs::read(&out.0).unwrap() == origin.body().as_ref();
    // Adapter credit is what the UI shows as each link's contribution. It must
    // add up to the file exactly: more means a byte was credited to two links.
    let credited: u64 = summary.per_interface_bytes.values().sum();
    assert_eq!(
        credited,
        origin.body().len() as u64,
        "per-adapter credit must sum to the file size"
    );
    let snapshots = std::mem::take(&mut *snapshots.lock().unwrap());
    Run {
        started: start,
        elapsed,
        summary,
        snapshots,
        exact,
        server_peak: origin.stats().peak_concurrency(),
        server_429: origin
            .stats()
            .throttled_responses
            .load(std::sync::atomic::Ordering::Relaxed),
        cpu,
        peak_working_set: peak_ws,
        peak_handles,
    }
}

async fn simple(origin: &TestOrigin, links: Vec<Arc<NetInterface>>, cfg: SessionConfig) -> Run {
    download(origin, links, cfg, |_| {}, Duration::ZERO).await
}

fn served(size: u64) -> Behaviour {
    Behaviour::serving(Behaviour::pseudo_random(size as usize))
}

/// Bytes each link committed between two moments, from the snapshots.
fn committed_between(run: &Run, link: usize, from: Duration, to: Duration) -> u64 {
    let at = |t: Duration| {
        run.snapshots
            .iter()
            .rfind(|(e, _)| *e <= t)
            .and_then(|(_, s)| s.links.get(link))
            .map(|l| l.bytes_committed)
            .unwrap_or(0)
    };
    at(to).saturating_sub(at(from))
}

// ── A. more connections help → scale up ────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_auto_scales_up_when_each_connection_is_limited() {
    // Each connection is capped at 1 MB/s, so parallelism is the only way to
    // go faster. A 24 MiB file starts at 4 connections.
    let mut b = served(24 * MIB);
    b.throttle_bps = Some(MIB);
    let origin = TestOrigin::start(b).await.unwrap();

    let run = simple(&origin, one_link(), quick(BoostMode::Auto)).await;
    assert!(run.exact, "file must be byte-exact");
    assert!(
        run.server_peak > 4,
        "Volt Boost should have added connections beyond the initial 4; the origin saw at most {}",
        run.server_peak
    );
    assert!(run.summary.boost.connection_changes > 0);
    assert!(
        run.snapshots.iter().any(|(_, s)| s.boost.state == BoostState::Active),
        "several connections were in use, so the state must say Active"
    );
    // RC2 issue 11 F3: how many of the climb's windows the disk held (its
    // writer busy half of one or more), which Volt Boost does not judge.
    // Printed, not asserted: it is the TEMP disk's, and a slow or busy one
    // may legitimately hold some while the climb still happens.
    let rows: Vec<_> = run.summary.boost.flight.values().flat_map(|t| t.rows()).filter(|r| r.event == "tick").collect();
    let held = rows.iter().filter(|r| r.disk_bound).count();
    println!("disk-bound ticks in the climb: {held} of {}", rows.len());
}

// ── B/C. more connections stop helping or hurt → stabilise / scale down ───

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c_auto_scales_down_when_the_origin_penalises_parallelism() {
    // 8 MB/s total, halved at 4 active responses, a third at 6. One or two
    // connections are best; the download starts at 4.
    let mut b = served(64 * MIB);
    b.origin_capacity_bps = Some(8 * MIB);
    b.contention = Some((2, 0.5));
    let origin = TestOrigin::start(b).await.unwrap();

    // A ceiling the controller has found is deliberately re-probed every
    // `ceiling_hold`, because an origin that was busy earlier may not be
    // later. That re-probing is what made this test flaky: whether the
    // download ended during an up-probe or after one decided what the tail of
    // the run looked like, and under CPU load the number of cycles changes.
    // So the hold is put beyond the length of the run. The rule under test —
    // a level that costs throughput is abandoned, and stays abandoned — is
    // untouched, and the re-probing itself is covered deterministically by
    // `a_held_ceiling_is_probed_again_once_the_hold_expires`.
    let mut cfg = quick(BoostMode::Auto);
    cfg.controller.ceiling_hold = Duration::from_secs(600);
    cfg.controller.max_ceiling_hold = Duration::from_secs(600);
    // The rule under test is the walk down, from the start of 4 above; the
    // size-based start for this file is eight, which only lengthens the walk.
    cfg.start_hints.insert(one_link()[0].id, 4);

    let run = simple(&origin, one_link(), cfg).await;
    assert!(run.exact);

    let levels: Vec<usize> = run
        .snapshots
        .iter()
        .map(|(_, s)| s.boost.target_connections)
        .collect();
    assert!(!levels.is_empty());
    // Only the part of the run where the file is still large counts. Near the
    // end there are not enough bytes left to be worth many connections, so the
    // level falls for a reason that has nothing to do with the origin — and a
    // test that accepted that would pass even with the scale-down rule removed.
    let body = &levels[..levels.len() * 7 / 10];
    let reached = body.iter().position(|&n| n <= 2);
    assert!(
        reached.is_some(),
        "should have walked down to 1–2 connections while the file was still large: {levels:?}"
    );
    // The level that was clearly worse is abandoned for good: once the walk
    // down has happened, the run never climbs back to it.
    let after = &body[reached.unwrap()..];
    assert!(
        after.iter().all(|&n| n < 8),
        "went back to a level it had already measured as worse: {levels:?}"
    );
    // And it stops exploring upward: the second half never exceeds the level
    // the download started at.
    let second_half = &body[body.len() / 2..];
    assert!(
        second_half.iter().all(|&n| n <= 4),
        "still climbing in the second half of the run: {levels:?}"
    );

    // The level that measured fastest is where the body of the run lives.
    // This used to fail in spirit: lowering the target left the old
    // connections running to the end of their leases, so "2" was judged on 4
    // connections' throughput and the run sat at 4. See
    // `c2_a_lowered_level_takes_effect_within_a_frame`.
    let low = body.iter().filter(|&&n| n <= 2).count();
    assert!(
        low * 100 / body.len() >= 60,
        "should spend most of the run at 1-2 connections, where it is fastest: {levels:?}"
    );
}

// ── D. origin throttles → back off ─────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn d_auto_backs_off_under_a_concurrency_limit() {
    // More than 2 in-flight responses draws a 429. Starts at 8 (Advanced E).
    let mut b = served(16 * MIB);
    b.throttle_bps = Some(2 * MIB);
    b.max_concurrent = Some(2);
    let origin = TestOrigin::start(b).await.unwrap();

    let cfg = quick(BoostMode::Auto);
    let hold = cfg.controller.throttle_hold;
    // A refusal of the opening's burst is answered as request pressure
    // (`Why::Paced`, held for `rate_hold`); a lone refusal while serving as
    // a connection limit (`Why::Throttled`, held for `throttle_hold`).
    let rate_hold = cfg.controller.rate_hold;
    let run = simple(&origin, one_link(), cfg).await;
    assert!(run.exact, "throttling must not cost correctness");
    assert!(run.summary.boost.throttle_events > 0, "the scenario should have throttled");

    // Judged on the controller's own decisions, not on a share of the run's
    // time. A refusal holds the level for `throttle_hold` (3 s here); then
    // the controller asks once more above it, by design, and a refusal sends
    // it back with the hold doubled. The level it backs off to is the one
    // the origin answered at as observed, which can be one above the limit
    // until the next refusal tightens it (§24K). With the hold this short
    // inside a five-second run, whether that ask or that tightening fell in
    // the run's second half was timing: the old check failed 6 runs in 30,
    // every one of them by one of the two (`25-post-advanced-closure`).
    let decisions = &run.summary.boost.decisions;
    let refusals: Vec<_> = decisions.iter().filter(|d| matches!(d.why, Why::Throttled | Why::Paced)).collect();
    let first = refusals.first().expect("a refusal was answered");
    assert!(first.to < first.from, "the first refusal must lower the level: {decisions:?}");
    // No climb, for any reason, while a refusal's hold lasts. Each refusal
    // that lowered the level restarts it, and so does every refusal after it
    // (those are not in the log): a climb is due a hold after the latest
    // refusal the log shows, at the earliest.
    for d in decisions.iter().filter(|d| d.at > first.at && d.to > d.from) {
        let last = refusals.iter().rfind(|r| r.at <= d.at).unwrap();
        let hold = if last.why == Why::Paced { rate_hold } else { hold };
        assert!(
            d.at >= last.at + hold,
            "climbed {} -> {} {:?} after a refusal, inside its {hold:?} hold: {decisions:?}",
            d.from,
            d.to,
            d.at - last.at
        );
    }
    // Not a storm: backing off means the origin stops seeing 429s.
    assert!(
        run.server_429 <= 12,
        "{} throttled responses — the engine kept pushing",
        run.server_429
    );
}

// ── E. one link much faster → it carries more ──────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e_the_faster_link_carries_most_of_the_work() {
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    let mut b = served(24 * MIB);
    b.link_capacity_by_source = vec![(ip(A), 8 * MIB), (ip(B), 800 * KIB)];
    let origin = TestOrigin::start(b).await.unwrap();

    let run = simple(&origin, two_links(), quick(BoostMode::Auto)).await;
    assert!(run.exact);
    let bytes: Vec<u64> = run.summary.per_interface_bytes.values().copied().collect();
    let fast_share = bytes[0] as f64 / (bytes[0] + bytes[1]) as f64;
    assert!(
        fast_share >= 0.8,
        "a link with 10× the capacity should carry ≥ 80 % of the file, carried {:.0} %",
        fast_share * 100.0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2_two_equal_links_both_carry_a_file_smaller_than_the_tail_threshold() {
    // Two equal links share a file smaller than the production tail threshold.
    // The specific regression — a warming link benched by a byte-based tail —
    // is guarded deterministically by `a_link_still_warming_up_never_stands_down`
    // in `scheduler::policy`; end to end the race is too rare to catch
    // reliably, so this test covers the behaviour, not that bug.
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    let mut b = served(16 * MIB);
    b.link_capacity_by_source = vec![(ip(A), 3 * MIB), (ip(B), 3 * MIB)];
    let origin = TestOrigin::start(b).await.unwrap();

    let mut cfg = quick(BoostMode::Auto);
    cfg.chunk_policy.tail_threshold = SessionConfig::default().chunk_policy.tail_threshold;
    let run = simple(&origin, two_links(), cfg).await;
    assert!(run.exact);
    let bytes: Vec<u64> = run.summary.per_interface_bytes.values().copied().collect();
    let smaller = bytes[0].min(bytes[1]) as f64 / (16 * MIB) as f64;
    assert!(
        smaller >= 0.3,
        "two equal links should each carry a real share, the smaller carried {:.0} %",
        smaller * 100.0
    );
    assert!(
        run.snapshots.iter().any(|(_, s)| s.multi_link_active),
        "Multi-Link must have engaged"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e3_a_link_that_never_delivers_does_not_hold_the_last_bytes() {
    // The A13 black-box stall: a second adapter that cannot reach the origin
    // held the last small lease until the idle timeout (6 s) while the link
    // that can stood idle at 99.9 %. Its leases are taken whole after a
    // second of silence now.
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    let mut b = served(16 * MIB);
    b.link_capacity_by_source = vec![(ip(A), 8 * MIB)];
    b.stall_sources = vec![(ip(B), 0)];
    let origin = TestOrigin::start(b).await.unwrap();

    for round in 0..3 {
        let run = simple(&origin, two_links(), quick(BoostMode::Auto)).await;
        assert!(run.exact);
        let bytes: Vec<u64> = run.summary.per_interface_bytes.values().copied().collect();
        assert_eq!(bytes.iter().sum::<u64>(), 16 * MIB);
        // 2 s of transfer on A; the idle timeout alone would add 6.
        assert!(
            run.elapsed < Duration::from_secs(5),
            "round {round}: {:.1} s for 16 MiB at 8 MiB/s with a silent second link",
            run.elapsed.as_secs_f64()
        );
    }
}

// ── F. fast link degrades → allocation moves away ──────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f_allocation_follows_a_link_that_degrades() {
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    let mut b = served(40 * MIB);
    b.link_capacity_by_source = vec![(ip(A), 8 * MIB), (ip(B), 2 * MIB)];
    let origin = TestOrigin::start(b).await.unwrap();

    let swap_at = Duration::from_millis(1500);
    let run = download(
        &origin,
        two_links(),
        quick(BoostMode::Auto),
        |o| {
            o.set(|b| b.link_capacity_by_source = vec![(ip(A), MIB), (ip(B), 8 * MIB)]);
        },
        swap_at,
    )
    .await;
    assert!(run.exact);

    let before_a = committed_between(&run, 0, Duration::ZERO, swap_at);
    let before_b = committed_between(&run, 1, Duration::ZERO, swap_at);
    assert!(before_a > before_b, "A led before the swap ({before_a} vs {before_b})");
    // New work: bytes of the responses requested once the swap has settled.
    // The origin applies a swap only to responses that start after it (no
    // `live_link_capacity`), so a response A had in flight keeps its old
    // speed; counting bytes committed after the swap would count those too.
    let spans = origin.stats().spans();
    let start = spans.iter().filter(|s| s.end - s.start > 1).filter_map(|s| s.requested).min().expect("data was requested");
    let settled = start + swap_at + Duration::from_millis(1000);
    let new_work = |ip: IpAddr| -> u64 {
        spans.iter().filter(|s| s.source == ip && s.requested.is_some_and(|t| t >= settled)).map(|s| s.end - s.start).sum()
    };
    let (after_a, after_b) = (new_work(ip(A)), new_work(ip(B)));
    assert!(
        after_b > after_a * 2,
        "after A degraded, B should carry most new work ({after_b} vs {after_a})"
    );
}

// ── G. a link fails → allocation zero, work reclaimed ──────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g_a_failed_link_loses_its_allocation_and_the_survivor_finishes() {
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    // Long enough for a link failing every request to work through its retry
    // backoff and be declared offline before the survivor finishes.
    let mut b = served(48 * MIB);
    b.link_capacity_by_source = vec![(ip(A), 4 * MIB), (ip(B), 4 * MIB)];
    let origin = TestOrigin::start(b).await.unwrap();

    let mut cfg = quick(BoostMode::Auto);
    // No rejoin during this test: it is about losing a link, not regaining one.
    cfg.link_rejoin_after = Duration::from_secs(600);
    // Two a link, as this was written. A response already streaming when B
    // starts failing still finishes, and its bytes are B's to credit; at two
    // a link they end well before the 2.5 s cut below. At the size-based
    // start (four a link) each streams at half the pace and can run past it.
    for link in two_links() {
        cfg.start_hints.insert(link.id, 2);
    }
    let run = download(
        &origin,
        two_links(),
        cfg,
        |o| o.set(|b| b.fail_sources = vec![ip(B)]),
        Duration::from_millis(1000),
    )
    .await;
    assert!(run.exact, "reclaimed work must still produce a byte-exact file");

    let last = &run.snapshots.last().expect("snapshots").1;
    assert_eq!(
        last.links[1].target_connections, 0,
        "a link that keeps failing must get no allocation"
    );
    assert_eq!(
        last.links[1].active_connections, 0,
        "and must have no requests in flight"
    );
    assert!(last.links[0].target_connections > 0);
    // The survivor carried everything after the failure.
    let b_late = committed_between(&run, 1, Duration::from_millis(2500), run.elapsed);
    assert_eq!(b_late, 0, "the failed link must not be credited with new bytes");
    assert_eq!(
        format!("{:?}", last.links[1].health),
        "Offline",
        "a link failing every request must end up declared offline"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g2_a_link_that_comes_back_rejoins_for_new_work() {
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    // B fails at 1 s and recovers at 9 s. With a 2 s rejoin wait it is retried
    // on probation soon after, and must carry real bytes again before the end.
    let mut b = served(64 * MIB);
    b.link_capacity_by_source = vec![(ip(A), 3 * MIB), (ip(B), 3 * MIB)];
    let origin = Arc::new(TestOrigin::start(b).await.unwrap());

    let mut cfg = quick(BoostMode::Auto);
    cfg.link_rejoin_after = Duration::from_secs(2);

    // B is restored the moment the engine has actually declared it offline,
    // rather than at a wall-clock time chosen in the hope that it will have
    // happened by then: under load it did not always, and the scenario then
    // tested nothing. Recovery still has to wait out the rejoin timer.
    let offline_at: Arc<Mutex<Option<Duration>>> = Arc::default();
    let watcher = {
        let origin = origin.clone();
        let offline_at = offline_at.clone();
        move |s: &ProgressSnapshot, at: Duration| {
            if format!("{:?}", s.links[1].health) != "Offline" {
                return;
            }
            let mut seen = offline_at.lock().unwrap();
            if seen.is_none() {
                *seen = Some(at);
                origin.set(|b| b.fail_sources.clear());
            }
        }
    };
    let run = download_watched(
        &origin,
        two_links(),
        cfg,
        |o| o.set(|b| b.fail_sources = vec![ip(B)]),
        Duration::from_millis(1000),
        watcher,
    )
    .await;
    assert!(run.exact, "a link rejoining mid-download must not cost correctness");

    let offline_at = offline_at.lock().unwrap().expect("the scenario needs B to have been declared offline");

    // When it was healthy again, as the engine saw it — not a guess at how
    // long probation plus scheduling ought to take on an unloaded machine.
    let rejoined_at = run
        .snapshots
        .iter()
        .find(|(at, s)| *at > offline_at && format!("{:?}", s.links[1].health) != "Offline")
        .map(|(at, _)| *at)
        .unwrap_or_else(|| {
            panic!("B never came back within the run: offline at {offline_at:?}, ran {:?}", run.elapsed)
        });

    let after_return = committed_between(&run, 1, rejoined_at, run.elapsed);
    assert!(
        after_return > 0,
        "a link that came back healthy must become eligible for new work again \
         (offline at {offline_at:?}, healthy again at {rejoined_at:?}, run {:?})",
        run.elapsed
    );
}

// ── H. small file → no needless concurrency ────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h_a_small_file_uses_a_single_connection() {
    let mut b = served(512 * KIB);
    b.throttle_bps = Some(512 * KIB);
    let origin = TestOrigin::start(b).await.unwrap();

    let run = simple(&origin, one_link(), quick(BoostMode::Auto)).await;
    assert!(run.exact);
    assert_eq!(
        run.server_peak, 1,
        "a 512 KiB file must not open parallel connections"
    );
    assert!(
        run.snapshots.iter().all(|(_, s)| s.boost.state != BoostState::Active),
        "one connection is not acceleration; the state must not claim Active"
    );
}

// ── I. slow final worker → tail avoided ────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i_a_slow_link_does_not_hold_the_tail_hostage() {
    if !aliases_available() {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    // 40:1. Without time-aware stealing the slow link can own a chunk that
    // takes it many seconds to finish while the fast link sits idle.
    let mut b = served(16 * MIB);
    b.link_capacity_by_source = vec![(ip(A), 10 * MIB), (ip(B), 256 * KIB)];
    let origin = TestOrigin::start(b).await.unwrap();

    let run = simple(&origin, two_links(), quick(BoostMode::Auto)).await;
    assert!(run.exact);
    // The fast link alone would need ~1.6 s. Allow generous slack for timers,
    // but not the multi-second straggler this test exists to prevent.
    assert!(
        run.elapsed < Duration::from_secs(5),
        "took {:?}; the slow link held the download",
        run.elapsed
    );
    let tail = run.summary.boost.tail.expect("tail is measured");
    assert!(tail < Duration::from_millis(2500), "the last 10 % took {tail:?}");
}

// ── J. no ranges → honest fallback ─────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn j_an_origin_without_ranges_gets_no_boost_and_no_multi_link_claim() {
    let mut b = served(4 * MIB);
    b.support_ranges = false;
    b.throttle_bps = Some(8 * MIB);
    let origin = TestOrigin::start(b).await.unwrap();

    let run = simple(&origin, two_links(), quick(BoostMode::Auto)).await;
    assert!(run.exact);
    assert!(!run.summary.range_support.allows_segmentation());
    assert_eq!(run.summary.contributing_interfaces(), 1, "one stream, one adapter");
    assert!(run.summary.single_link_reason.is_some(), "the fallback must be explained");
    assert!(
        run.snapshots.iter().all(|(_, s)| s.boost.state != BoostState::Active && !s.multi_link_active),
        "no snapshot may claim acceleration or Multi-Link"
    );
    assert_eq!(origin.stats().distinct_sources(), 1);
    // And no hidden parallelism: the file is not fetched whole more than once
    // — not by a second link, not by the probe and then again by the download.
    let sent: u64 = origin.stats().bytes_by_source().values().sum();
    println!("no-range origin sent {sent} body bytes for a {} byte file", 4 * MIB);
    assert!(
        sent < 2 * 4 * MIB,
        "the origin sent {sent} bytes for a {} byte file: the body was fetched more than once",
        4 * MIB
    );
}

// ── Off mode and limits ────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn off_is_one_connection_one_adapter_one_request() {
    let mut b = served(6 * MIB);
    b.throttle_bps = Some(4 * MIB);
    let origin = TestOrigin::start(b).await.unwrap();

    let run = simple(&origin, two_links(), quick(BoostMode::SingleConnection)).await;
    assert!(run.exact);
    assert_eq!(run.server_peak, 1, "Off means one connection");
    assert_eq!(origin.stats().distinct_sources(), 1, "Off means one adapter");
    // One request: the probe's, which is the download's own since c12 (it
    // asks from byte 0 to the end, and its body is the file).
    assert_eq!(
        origin.stats().ranged_requests.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "Off fetches the file as a single range"
    );
    assert!(run.snapshots.iter().all(|(_, s)| s.boost.state == BoostState::SingleConnection));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_global_limit_holds_across_downloads() {
    // Two downloads from one origin share an application-wide budget of 3.
    let mut b = served(12 * MIB);
    b.throttle_bps = Some(MIB);
    let origin = TestOrigin::start(b).await.unwrap();

    let limits = ConnectionLimits {
        global: 3,
        per_origin: 3,
        per_download: 3,
        per_interface: 3,
    };
    let permits = ConnectionPermits::new(limits);
    let cfg = || {
        let mut c = quick(BoostMode::Auto);
        c.limits = limits;
        c.permits = permits.clone();
        c
    };

    let out1 = TempFile::new("g1");
    let out2 = TempFile::new("g2");
    let s1 = DownloadSession::prepare(
        DownloadRequest::new(origin.file_url(), &out1.0).unwrap(),
        cfg(),
        one_link(),
    )
    .await
    .unwrap();
    let s2 = DownloadSession::prepare(
        DownloadRequest::new(origin.file_url(), &out2.0).unwrap(),
        cfg(),
        one_link(),
    )
    .await
    .unwrap();
    let (r1, r2) = tokio::join!(s1.run(|_| {}), s2.run(|_| {}));
    r1.unwrap();
    r2.unwrap();
    // Let the origin drop every body before reading its record.
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Server-side evidence, counted the way the client causes it: bodies
    // still flowing. An abandoned range (cancelled, or stolen by another
    // worker) stops counting at its last write rather than when the origin
    // next fails to write to the closed socket; counting that cleanup lag
    // made this test fail in about 1 run in 9 under load while the client
    // never held more than 3 permits. See docs/BANDWIDTH-AND-PRIORITY.md.
    let flowing = origin.stats().peak_flowing();
    assert!(flowing >= 2, "the test needs real concurrency to prove anything, saw {flowing}");
    assert!(
        flowing <= 3,
        "two downloads together had {flowing} responses flowing under a global limit of 3"
    );
}

// ── benchmark ──────────────────────────────────────────────────────────────

struct Scenario {
    name: &'static str,
    class: &'static str,
    size: u64,
    links: fn() -> Vec<Arc<NetInterface>>,
    needs_aliases: bool,
    shape: fn(&mut Behaviour),
}

fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "small file, per-connection 2 MB/s",
            class: "small",
            size: MIB,
            links: one_link,
            needs_aliases: false,
            shape: |b| b.throttle_bps = Some(2 * MIB),
        },
        Scenario {
            name: "medium file, per-connection 4 MB/s",
            class: "medium",
            size: 32 * MIB,
            links: one_link,
            needs_aliases: false,
            shape: |b| b.throttle_bps = Some(4 * MIB),
        },
        Scenario {
            name: "large file, per-connection 4 MB/s",
            class: "large",
            size: 128 * MIB,
            links: one_link,
            needs_aliases: false,
            shape: |b| b.throttle_bps = Some(4 * MIB),
        },
        Scenario {
            name: "origin-total throttle 12 MB/s",
            class: "medium",
            size: 64 * MIB,
            links: one_link,
            needs_aliases: false,
            shape: |b| b.origin_capacity_bps = Some(12 * MIB),
        },
        Scenario {
            name: "origin penalises parallelism (knee 2)",
            class: "medium",
            size: 64 * MIB,
            links: one_link,
            needs_aliases: false,
            shape: |b| {
                b.origin_capacity_bps = Some(12 * MIB);
                b.contention = Some((2, 0.5));
            },
        },
        Scenario {
            name: "high latency 150 ms, per-connection 4 MB/s",
            class: "medium",
            size: 32 * MIB,
            links: one_link,
            needs_aliases: false,
            shape: |b| {
                b.throttle_bps = Some(4 * MIB);
                b.response_delay = Some(Duration::from_millis(150));
            },
        },
        Scenario {
            name: "429 above 4 concurrent, per-connection 3 MB/s",
            class: "medium",
            size: 48 * MIB,
            links: one_link,
            needs_aliases: false,
            shape: |b| {
                b.throttle_bps = Some(3 * MIB);
                b.max_concurrent = Some(4);
            },
        },
        Scenario {
            name: "two symmetric links, 8 MB/s each",
            class: "large",
            size: 128 * MIB,
            links: two_links,
            needs_aliases: true,
            shape: |b| b.link_capacity_by_source = vec![(ip(A), 8 * MIB), (ip(B), 8 * MIB)],
        },
        Scenario {
            name: "two asymmetric links, 12 MB/s and 1.5 MB/s",
            class: "large",
            size: 128 * MIB,
            links: two_links,
            needs_aliases: true,
            shape: |b| {
                b.link_capacity_by_source = vec![(ip(A), 12 * MIB), (ip(B), 3 * MIB / 2)]
            },
        },
        Scenario {
            name: "origin ignores ranges",
            class: "medium",
            size: 32 * MIB,
            links: one_link,
            needs_aliases: false,
            shape: |b| {
                b.support_ranges = false;
                b.throttle_bps = Some(8 * MIB);
            },
        },
    ]
}

#[derive(serde::Serialize)]
struct Row {
    scenario: String,
    class: String,
    mode: String,
    size_mib: f64,
    completion_s: f64,
    useful_avg_mib_s: f64,
    useful_peak_mib_s: f64,
    peak_connections_client: usize,
    peak_concurrency_origin: usize,
    connection_changes: u64,
    peak_segments: usize,
    errors: u64,
    throttled_429: u64,
    redundant_mib: f64,
    tail_s: Option<f64>,
    per_interface_mib: Vec<f64>,
    per_interface_avg_mib_s: Vec<f64>,
    process_cpu_s: Option<f64>,
    process_peak_working_set_mib: Option<f64>,
    max_disk_pressure: String,
    exact: bool,
    connection_timeline: Vec<(f64, usize)>,
}

fn mib(b: u64) -> f64 {
    b as f64 / MIB as f64
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
async fn volt_boost_benchmark() {
    let aliases = aliases_available();
    let mut rows = Vec::new();

    // `VOLT_BENCH_FILTER=contention` runs only scenarios whose name contains it.
    let filter = std::env::var("VOLT_BENCH_FILTER").ok();
    for sc in scenarios() {
        if let Some(f) = &filter {
            if !sc.name.contains(f.as_str()) {
                continue;
            }
        }
        if sc.needs_aliases && !aliases {
            eprintln!("skip {}: loopback aliases unavailable", sc.name);
            continue;
        }
        for mode in [BoostMode::SingleConnection, BoostMode::Auto] {
            let mut b = served(sc.size);
            (sc.shape)(&mut b);
            let origin = TestOrigin::start(b).await.unwrap();

            // Production settings: the benchmark measures what ships.
            let cfg = SessionConfig {
                boost: mode,
                ..SessionConfig::default()
            };

            let run = simple(&origin, (sc.links)(), cfg).await;
            let secs = run.elapsed.as_secs_f64();
            let peak_bps = run
                .snapshots
                .iter()
                .map(|(_, s)| s.aggregate_bps)
                .max()
                .unwrap_or(0);
            let row = Row {
                scenario: sc.name.to_string(),
                class: sc.class.to_string(),
                mode: format!("{mode:?}"),
                size_mib: mib(sc.size),
                completion_s: secs,
                useful_avg_mib_s: mib(sc.size) / secs,
                useful_peak_mib_s: mib(peak_bps),
                peak_connections_client: run
                    .summary
                    .boost
                    .peak_connections
                    .max(run.snapshots.iter().map(|(_, s)| s.boost.active_connections).max().unwrap_or(0)),
                peak_concurrency_origin: run.server_peak,
                connection_changes: run.summary.boost.connection_changes,
                peak_segments: run
                    .snapshots
                    .iter()
                    .map(|(_, s)| s.boost.active_segments)
                    .max()
                    .unwrap_or(0),
                errors: run.summary.boost.errors,
                throttled_429: run.server_429,
                redundant_mib: mib(run.summary.boost.redundant_bytes),
                tail_s: run.summary.boost.tail.map(|t| t.as_secs_f64()),
                per_interface_mib: run.summary.per_interface_bytes.values().map(|b| mib(*b)).collect(),
                per_interface_avg_mib_s: run
                    .summary
                    .per_interface_bytes
                    .values()
                    .map(|b| mib(*b) / secs)
                    .collect(),
                process_cpu_s: run.cpu.map(|c| c.as_secs_f64()),
                process_peak_working_set_mib: run.peak_working_set.map(mib),
                max_disk_pressure: run
                    .snapshots
                    .iter()
                    .map(|(_, s)| format!("{:?}", s.boost.disk_pressure))
                    .max()
                    .unwrap_or_else(|| "Normal".into()),
                exact: run.exact,
                connection_timeline: run
                    .snapshots
                    .iter()
                    .step_by(3)
                    .map(|(t, s)| (t.as_secs_f64(), s.boost.active_connections))
                    .collect(),
            };
            eprintln!(
                "{:<48} {:>4}  {:>7.2}s  {:>6.2} MiB/s  peak conns {:>2} (origin {:>2})  changes {:>2}  429s {:>3}  exact {}",
                row.scenario, row.mode, row.completion_s, row.useful_avg_mib_s,
                row.peak_connections_client, row.peak_concurrency_origin, row.connection_changes,
                row.throttled_429, row.exact
            );
            assert!(row.exact, "{} {}: file mismatch", row.scenario, row.mode);
            rows.push(row);
        }
    }

    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/volt-boost-bench");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("results.json"), serde_json::to_string_pretty(&rows).unwrap()).unwrap();

    let mut md = String::from(
        "| Scenario | Mode | Time (s) | Useful avg (MiB/s) | Peak (MiB/s) | Peak conns | Origin peak | Changes | 429s | Redundant (MiB) | Tail (s) | Per-link (MiB) | CPU (s) | Peak WS (MiB) |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n",
    );
    for r in &rows {
        md.push_str(&format!(
            "| {} | {} | {:.2} | {:.2} | {:.2} | {} | {} | {} | {} | {:.2} | {} | {} | {} | {} |\n",
            r.scenario,
            r.mode,
            r.completion_s,
            r.useful_avg_mib_s,
            r.useful_peak_mib_s,
            r.peak_connections_client,
            r.peak_concurrency_origin,
            r.connection_changes,
            r.throttled_429,
            r.redundant_mib,
            r.tail_s.map(|t| format!("{t:.2}")).unwrap_or_else(|| "–".into()),
            r.per_interface_mib
                .iter()
                .map(|m| format!("{m:.1}"))
                .collect::<Vec<_>>()
                .join(" / "),
            r.process_cpu_s.map(|c| format!("{c:.2}")).unwrap_or_else(|| "–".into()),
            r.process_peak_working_set_mib
                .map(|m| format!("{m:.0}"))
                .unwrap_or_else(|| "–".into()),
        ));
    }
    std::fs::write(dir.join("results.md"), &md).unwrap();
    eprintln!("\n{md}\nwritten to {}", dir.display());
}

// ── process metrics ────────────────────────────────────────────────────────

/// Whole-process CPU time and working set.
///
/// The test origin runs in the same process as the engine, so these numbers
/// are an upper bound on the engine's own cost, not a measurement of it alone.
#[cfg(windows)]
mod process {
    use std::time::Duration;
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    fn ft(f: &FILETIME) -> u64 {
        (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)
    }

    pub fn cpu_time() -> Option<Duration> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
        // SAFETY: plain out-parameters on the current process handle.
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        (ok != 0).then(|| Duration::from_nanos((ft(&k) + ft(&u)) * 100))
    }

    pub fn working_set() -> Option<u64> {
        let mut pmc: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        pmc.cb = size;
        // SAFETY: `pmc` is sized and `cb` set as the API requires.
        let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, size) };
        (ok != 0).then_some(pmc.WorkingSetSize as u64)
    }

    pub fn handles() -> Option<u64> {
        let mut n = 0u32;
        // SAFETY: an out-parameter on the current process handle.
        let ok = unsafe { windows_sys::Win32::System::Threading::GetProcessHandleCount(GetCurrentProcess(), &mut n) };
        (ok != 0).then_some(u64::from(n))
    }
}

#[cfg(not(windows))]
mod process {
    use std::time::Duration;
    pub fn cpu_time() -> Option<Duration> {
        None
    }
    pub fn working_set() -> Option<u64> {
        None
    }
    pub fn handles() -> Option<u64> {
        None
    }
}

// ── speed limits ───────────────────────────────────────────────────────────
//
// Real transfers against a fast local origin with a bandwidth limit set. The
// limit must hold on useful bytes, Volt Boost must still deliver a byte-exact
// file under it, and a limit changed mid-transfer must take effect at once.

fn limited(mode: BoostMode, limiters: Vec<Arc<RateLimiter>>) -> SessionConfig {
    let mut c = quick(mode);
    c.rate = RateLimits::new(limiters);
    c
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_speed_limit_holds_for_one_download_and_boost_stays_within_it() {
    let origin = TestOrigin::start(served(6 * MIB)).await.unwrap();
    let limit = RateLimiter::new(Some(2 * MIB));
    let run = simple(&origin, one_link(), limited(BoostMode::Auto, vec![limit])).await;
    assert!(run.exact);
    let secs = run.elapsed.as_secs_f64();
    // 6 MiB at 2 MiB/s: 3 s, give or take probe and scheduling.
    assert!((2.5..=4.5).contains(&secs), "6 MiB at 2 MiB/s took {secs:.2} s");
    assert!(
        run.summary.boost.peak_connections <= 8,
        "{} connections under a 2 MiB/s limit",
        run.summary.boost.peak_connections
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_limit_holds_across_downloads() {
    let origin = TestOrigin::start(served(3 * MIB)).await.unwrap();
    let global = RateLimiter::new(Some(2 * MIB));
    let out1 = TempFile::new("rl1");
    let out2 = TempFile::new("rl2");
    let s1 = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out1.0).unwrap(), limited(BoostMode::Auto, vec![global.clone()]), one_link())
        .await
        .unwrap();
    let s2 = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out2.0).unwrap(), limited(BoostMode::Auto, vec![global.clone()]), one_link())
        .await
        .unwrap();
    let start = Instant::now();
    let (r1, r2) = tokio::join!(s1.run(|_| {}), s2.run(|_| {}));
    r1.unwrap();
    r2.unwrap();
    let secs = start.elapsed().as_secs_f64();
    // 6 MiB together through one 2 MiB/s limit.
    assert!((2.5..=4.5).contains(&secs), "two downloads under a shared 2 MiB/s limit took {secs:.2} s");
    assert_eq!(std::fs::read(&out1.0).unwrap(), origin.body().as_ref());
    assert_eq!(std::fs::read(&out2.0).unwrap(), origin.body().as_ref());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_speed_limit_holds_across_two_links_and_both_still_carry_bytes() {
    if !aliases_available() {
        eprintln!("SKIPPED: 127.0.0.2 is not bindable here");
        return;
    }
    let origin = TestOrigin::start(served(6 * MIB)).await.unwrap();
    let run = simple(&origin, two_links(), limited(BoostMode::Auto, vec![RateLimiter::new(Some(2 * MIB))])).await;
    assert!(run.exact);
    let secs = run.elapsed.as_secs_f64();
    assert!((2.5..=4.5).contains(&secs), "two links under 2 MiB/s took {secs:.2} s");
    assert_eq!(run.summary.contributing_interfaces(), 2, "{:?}", run.summary.per_interface_bytes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_limited_download_pauses_and_resumes_to_an_exact_file() {
    let origin = TestOrigin::start(served(3 * MIB)).await.unwrap();
    let out = TempFile::new("rlpause");
    let limit = RateLimiter::new(Some(MIB));
    let s = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), limited(BoostMode::Auto, vec![limit.clone()]), one_link())
        .await
        .unwrap();
    let handle = s.handle();
    let pauser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        handle.cancel();
    });
    let first = s.run(|_| {}).await;
    pauser.await.unwrap();
    assert!(matches!(first, Err(voltget_core::Error::Cancelled)), "{first:?}");

    let s = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), limited(BoostMode::Auto, vec![limit]), one_link())
        .await
        .unwrap();
    let restored = s.restored_bytes();
    assert!(restored > 0 && restored < 3 * MIB, "restored {restored}");
    s.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changing_and_removing_a_limit_mid_download_takes_effect_at_once() {
    let origin = TestOrigin::start(served(24 * MIB)).await.unwrap();
    let limit = RateLimiter::new(Some(512 * KIB));
    let changer = {
        let limit = limit.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            limit.set_rate(Some(4 * MIB));
            let raised = Instant::now();
            tokio::time::sleep(Duration::from_secs(1)).await;
            let removing = Instant::now();
            limit.set_rate(None);
            (raised, removing)
        })
    };
    let run = simple(&origin, one_link(), limited(BoostMode::Auto, vec![limit])).await;
    // The limit changes on a clock that began before the download was
    // prepared; on a busy machine that is well before its first byte. So what
    // is judged is cut where the limit really changed, on the run's clock.
    let (raised_at, removed_at) = changer.await.unwrap();
    let on_run = |t: Instant| t.saturating_duration_since(run.started).as_secs_f64();
    let (raised_at, removed_at) = (on_run(raised_at), on_run(removed_at));
    assert!(run.exact);
    let at = |t: f64| {
        run.snapshots
            .iter()
            .rfind(|(e, _)| e.as_secs_f64() <= t)
            .map(|(_, s)| s.committed_bytes)
            .unwrap_or(0)
    };
    let slow = at(raised_at - 0.1);
    assert!(slow <= 1_300 * KIB, "{slow} bytes in the first 1.9 s at 512 KiB/s");
    let raised = at(removed_at - 0.1).saturating_sub(at(raised_at + 0.1));
    assert!(raised >= 2 * MIB, "only {raised} bytes in 0.8 s after raising the limit to 4 MiB/s");
    // Unlimited, the remaining ~20 MiB from a local origin takes well under
    // the ~5 s it would need at 4 MiB/s.
    let secs = run.elapsed.as_secs_f64();
    assert!(secs < 6.5, "removing the limit did not release the download: {secs:.2} s");
}

/// When Volt Boost lowers a link's level, the connections above it stop at
/// the next frame and hand their unstarted range back — they do not finish
/// their lease first.
///
/// Before this, lowering 8 → 2 left 4–8 connections running for 2.7 s, longer
/// than an observation window, so the controller measured the old level under
/// the new one's name. That is the root cause of the "stays at 4 although 2 is
/// twice as fast" defect.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c2_a_lowered_level_takes_effect_within_a_frame() {
    let mut b = served(64 * MIB);
    b.origin_capacity_bps = Some(8 * MIB);
    b.contention = Some((2, 0.5));
    let origin = TestOrigin::start(b).await.unwrap();
    let mut cfg = quick(BoostMode::Auto);
    cfg.controller.ceiling_hold = Duration::from_secs(600);
    cfg.controller.max_ceiling_hold = Duration::from_secs(600);
    let run = simple(&origin, one_link(), cfg).await;
    assert!(run.exact, "standing down mid-lease must not cost a byte");

    let snaps = &run.snapshots;
    let mut drops = 0;
    for (i, w) in snaps.windows(2).enumerate() {
        let (t, before) = (&w[1].0, &w[0].1);
        let after = &w[1].1;
        if after.boost.target_connections >= before.boost.target_connections {
            continue;
        }
        // A drop mid-body: find when the running connections caught up.
        if after.total_bytes.saturating_sub(after.committed_bytes) < 8 * MIB {
            continue; // tail; unrelated to the controller
        }
        drops += 1;
        let target = after.boost.target_connections;
        let caught_up = snaps[i + 1..]
            .iter()
            .find(|(_, s)| s.boost.active_connections <= target)
            .map(|(at, _)| at.saturating_sub(*t));
        assert!(
            matches!(caught_up, Some(d) if d <= Duration::from_millis(600)),
            "after lowering to {target} at {t:?}, the running connections took {caught_up:?} to follow"
        );
    }
    assert!(drops > 0, "the scenario should have lowered the level at least once");
}

// ── G/H. one file, three links, aggregated ─────────────────────────────────

const C: &str = "127.0.0.3";

/// Three sources standing in for Ethernet, Wi-Fi and a 5G tether: each has its
/// own capacity, enforced by the origin per client source address, so no link
/// can borrow another's bandwidth.
fn three_link_origin(size: u64) -> Behaviour {
    let mut b = served(size);
    b.link_capacity_by_source = vec![(ip(A), 6 * MIB), (ip(B), 3 * MIB), (ip(C), 3 * MIB / 2)];
    b
}

/// The claim this proves is not "three sockets opened". It is: three source
/// addresses each delivered useful, unique bytes of the same file, at the same
/// time, and the file is exact — with the evidence taken from the origin's
/// side of the wire, not from the engine's own counters.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g3_three_links_each_deliver_unique_bytes_of_one_file_concurrently() {
    if !aliases_available() || std::net::TcpListener::bind("127.0.0.3:0").is_err() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    let size = 48 * MIB;

    // Baseline: the fastest link on its own.
    let alone = TestOrigin::start(three_link_origin(size)).await.unwrap();
    let solo = simple(&alone, vec![iface(901, "LinkA", A)], quick(BoostMode::Auto)).await;
    assert!(solo.exact);

    let origin = TestOrigin::start(three_link_origin(size)).await.unwrap();
    let links = vec![iface(901, "LinkA", A), iface(902, "LinkB", B), iface(903, "LinkC", C)];
    let run = simple(&origin, links, quick(BoostMode::Auto)).await;

    // K: the file is byte-exact.
    assert!(run.exact, "the aggregated file must match the origin byte for byte");

    // Unique: every byte was committed exactly once. `download` already
    // asserts per-adapter credit sums to the file size; restate it here.
    let per_if = &run.summary.per_interface_bytes;
    let committed = |n: u32| per_if.get(&InterfaceId::new(n)).copied().unwrap_or(0);
    let (a, b, c) = (committed(901), committed(902), committed(903));
    assert_eq!(a + b + c, size, "each byte committed once: {a} + {b} + {c}");

    // Real binding: the origin saw exactly these three source addresses, and
    // each received at least the bytes the engine credits to it.
    let sent = origin.stats().bytes_by_source();
    assert_eq!(
        sent.keys().copied().collect::<Vec<_>>(),
        vec![ip(A), ip(B), ip(C)],
        "the origin must see each adapter's own source address"
    );
    for (addr, n, credited) in [(A, "A", a), (B, "B", b), (C, "C", c)] {
        let s = sent[&ip(addr)];
        assert!(credited > 0, "link {n} contributed nothing");
        assert!(s >= credited, "link {n}: the origin sent {s} bytes but {credited} were credited to it");
    }

    // Concurrent: there is a moment at which all three sources were being sent
    // bytes of this file at once.
    let spans = origin.stats().spans();
    let live_at = |t: Instant, src: &str| {
        spans.iter().any(|s| {
            s.source == ip(src)
                && s.first_byte.is_some_and(|f| f <= t)
                && s.last_byte.is_some_and(|l| l >= t)
        })
    };
    let overlap = spans
        .iter()
        .filter_map(|s| s.first_byte)
        .any(|t| live_at(t, A) && live_at(t, B) && live_at(t, C));
    assert!(overlap, "no moment found at which all three links were delivering");

    // H: allocation follows capacity, it is not split evenly.
    assert!(a > b && b > c, "faster links must carry more: A={a} B={b} C={c}");

    // Faster: all three together beat the fastest alone by a clear margin.
    // Capacities sum to 1.75× the fastest; 1.3× leaves room for exploration.
    let speedup = solo.elapsed.as_secs_f64() / run.elapsed.as_secs_f64();
    println!(
        "A alone {:.2}s; A+B+C {:.2}s ({speedup:.2}x). bytes A={a} B={b} C={c}; origin sent {sent:?}",
        solo.elapsed.as_secs_f64(),
        run.elapsed.as_secs_f64()
    );
    assert!(speedup >= 1.3, "three links should be clearly faster than the fastest alone: {speedup:.2}x");
}

// ── Cost per connection level ──────────────────────────────────────────────

/// Throughput, CPU, memory and sockets at each pinned level, then Auto.
///
/// `#[ignore]`d; run in release:
///
/// ```text
/// cargo test --release -p voltget-core --test volt_boost connection_cost_benchmark -- --ignored --nocapture
/// ```
///
/// Memory is the growth of the process working set during the download over
/// what it was just before — the origin's copy of the file is already resident
/// then, so this is the engine's cost, not the test's.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
async fn connection_cost_benchmark() {
    struct Row {
        label: String,
        secs: f64,
        mibps: f64,
        cpu: Option<f64>,
        ram_mib: Option<f64>,
        sockets: usize,
        levels: String,
    }

    async fn one(behaviour: Behaviour, size: u64, pin: Option<usize>) -> Row {
        let origin = TestOrigin::start(behaviour).await.unwrap();
        let mut cfg = SessionConfig {
            boost: BoostMode::Auto,
            telemetry_interval: Duration::from_millis(250),
            ..SessionConfig::default()
        };
        cfg.limits = ConnectionLimits { global: 64, per_origin: 64, per_download: 64, per_interface: 64 };
        cfg.permits = ConnectionPermits::new(cfg.limits);
        cfg.pin_connections = pin;
        let before = process::working_set();
        let run = simple(&origin, one_link(), cfg).await;
        assert!(run.exact, "file must be exact at every level");
        let secs = run.elapsed.as_secs_f64();
        let mut seen: Vec<usize> = run.snapshots.iter().map(|(_, s)| s.boost.target_connections).collect();
        seen.dedup();
        Row {
            label: pin.map(|n| n.to_string()).unwrap_or_else(|| "Auto".into()),
            secs,
            mibps: size as f64 / MIB as f64 / secs,
            cpu: run.cpu.map(|c| c.as_secs_f64()),
            ram_mib: match (before, run.peak_working_set) {
                (Some(b), Some(p)) => Some(p.saturating_sub(b) as f64 / MIB as f64),
                _ => None,
            },
            sockets: run.server_peak,
            levels: if pin.is_some() { String::new() } else { format!("{seen:?}") },
        }
    }

    fn table(title: &str, rows: &[Row]) {
        println!("\n### {title}\n");
        println!("| Connections | Time (s) | Throughput (MiB/s) | CPU (s) | CPU s per GiB | RAM growth (MiB) | Server-side peak concurrent | Auto levels |");
        println!("|---|---|---|---|---|---|---|---|");
        for r in rows {
            let per_gib = r.cpu.map(|c| c / (r.mibps * r.secs / 1024.0));
            println!(
                "| {} | {:.2} | {:.1} | {} | {} | {} | {} | {} |",
                r.label,
                r.secs,
                r.mibps,
                r.cpu.map(|c| format!("{c:.2}")).unwrap_or("-".into()),
                per_gib.map(|c| format!("{c:.2}")).unwrap_or("-".into()),
                r.ram_mib.map(|m| format!("{m:.1}")).unwrap_or("-".into()),
                r.sockets,
                r.levels
            );
        }
    }

    let levels = [1usize, 2, 4, 8, 16, 32, 64];

    // 1. Per-connection limit 2 MiB/s, origin total 40 MiB/s: connections pay
    //    until ~20, then only cost.
    let size = 64 * MIB;
    let limited = || {
        let mut b = served(size);
        b.throttle_bps = Some(2 * MIB);
        b.origin_capacity_bps = Some(40 * MIB);
        b
    };
    let mut rows = vec![];
    for n in levels {
        rows.push(one(limited(), size, Some(n)).await);
    }
    rows.push(one(limited(), size, None).await);
    table("Per-connection 2 MiB/s, origin capacity 40 MiB/s, 64 MiB file", &rows);

    // 2. Unthrottled loopback: throughput is bounded only by this machine, so
    //    the numbers are the engine's own cost per level.
    let size = 256 * MIB;
    let mut rows = vec![];
    for n in levels {
        rows.push(one(served(size), size, Some(n)).await);
    }
    rows.push(one(served(size), size, None).await);
    table("Unthrottled loopback, 256 MiB file (engine cost)", &rows);
}

/// Does Auto's exploration cost amortise on a large file? Same origin as the
/// first cost table, a file six times larger, Auto against the pinned levels
/// either side of the knee.
///
/// ```text
/// cargo test --release -p voltget-core --test volt_boost large_file_auto_convergence -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
async fn large_file_auto_convergence() {
    let size = 384 * MIB;
    let origin_for = || {
        let mut b = served(size);
        b.throttle_bps = Some(2 * MIB);
        b.origin_capacity_bps = Some(40 * MIB);
        b
    };
    println!("\n| Mode | Time (s) | MiB/s | Modal level | Levels visited |\n|---|---|---|---|---|");
    for pin in [Some(8usize), Some(16), Some(64), None] {
        let origin = TestOrigin::start(origin_for()).await.unwrap();
        let mut cfg = SessionConfig {
            boost: BoostMode::Auto,
            telemetry_interval: Duration::from_millis(250),
            ..SessionConfig::default()
        };
        cfg.limits = ConnectionLimits { global: 64, per_origin: 64, per_download: 64, per_interface: 64 };
        cfg.permits = ConnectionPermits::new(cfg.limits);
        cfg.pin_connections = pin;
        let run = simple(&origin, one_link(), cfg).await;
        assert!(run.exact);
        let levels: Vec<usize> = run.snapshots.iter().map(|(_, s)| s.boost.target_connections).collect();
        let mut counts = std::collections::BTreeMap::new();
        for l in &levels {
            *counts.entry(*l).or_insert(0usize) += 1;
        }
        let modal = counts.iter().max_by_key(|(_, c)| **c).map(|(l, _)| *l).unwrap_or(0);
        let mut visited = levels.clone();
        visited.dedup();
        println!(
            "| {} | {:.2} | {:.1} | {modal} | {:?} |",
            pin.map(|n| format!("pinned {n}")).unwrap_or("Auto".into()),
            run.elapsed.as_secs_f64(),
            size as f64 / MIB as f64 / run.elapsed.as_secs_f64(),
            visited
        );
    }
}

// ── connection reuse ───────────────────────────────────────────────────────

/// Sixteen connections should mean sixteen TCP connections, each carrying
/// many leases — not a fresh handshake per lease. The client's pool once kept
/// only four connections per origin (busy ones included), so at any level
/// above four most connections were thrown away after one request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connections_are_reused_across_leases_at_high_levels() {
    async fn run_with(max_idle: usize) -> (u64, u64, u64) {
        let mut b = served(32 * MIB);
        b.throttle_bps = Some(2 * MIB);
        let origin = TestOrigin::start(b).await.unwrap();
        let mut cfg = quick(BoostMode::Auto);
        cfg.pin_connections = Some(16);
        // Requests of at most 512 KiB, so each connection carries several
        // (since c12 a connection otherwise asks once for its whole share).
        cfg.chunk_policy.max_chunk = 512 * KIB;
        cfg.client.max_idle_per_origin = max_idle;
        let run = simple(&origin, one_link(), cfg).await;
        assert!(run.exact);
        let accepted: u64 = origin.stats().connections_by_source().values().sum();
        (run.summary.boost.connections_opened, run.summary.boost.requests, accepted)
    }

    let (opened, requests, accepted) = run_with(voltget_core::scheduler::boost::ConnectionLimits::HARD_MAX).await;
    eprintln!("pool 64: {opened} connections for {requests} requests (origin accepted {accepted})");
    assert_eq!(opened, accepted, "the client's count is the origin's count");
    // Sixteen workers, the probe, and the connections whose body was cut off
    // when a tail was taken over (a half-read response cannot be reused).
    assert!(opened <= 24, "{opened} connections for a fixed 16");
    assert!(requests >= 2 * opened, "{requests} requests over {opened} connections is no reuse");

    let (old_opened, old_requests, _) = run_with(4).await;
    eprintln!("pool 4:  {old_opened} connections for {old_requests} requests");
    assert!(old_opened > opened * 2, "the old pool size should show the churn this fixed");
}

// ── Volt Boost 2.0 benchmark ───────────────────────────────────────────────
//
// `volt_boost_2_benchmark` compares, on each scenario, the pre-2.0 settings
// ("conservative": 32 connections per link, a pool of 4 connections per
// origin, no learned start), the shipping automatic mode, automatic mode
// started from what its own first run learned, and fixed levels 4 to 64.
// Writes `target/volt-boost-bench/v2.{json,md}`. Run it with
//
// ```text
// cargo test --release -p voltget-core --test volt_boost volt_boost_2_benchmark -- --ignored --nocapture
// ```
//
// Loopback only models constraints; `VOLTGET_REAL_URL` (a large, range-capable
// file) adds the same comparison against a real server over this machine's
// default adapter.

#[derive(Clone, Copy, Debug)]
enum V2Mode {
    Conservative,
    Auto,
    AutoLearned,
    Fixed(usize),
}

impl V2Mode {
    fn label(self) -> String {
        match self {
            Self::Conservative => "conservative (pre-2.0)".into(),
            Self::Auto => "auto".into(),
            Self::AutoLearned => "auto, learned start".into(),
            Self::Fixed(n) => format!("fixed {n}"),
        }
    }

    fn config(self, learned: &std::collections::BTreeMap<InterfaceId, usize>) -> SessionConfig {
        let mut cfg = SessionConfig::default();
        match self {
            Self::Conservative => {
                cfg.limits.per_interface = 32;
                cfg.client.max_idle_per_origin = 4;
                // No ramp: every level on the full window, as before 2.0.
                cfg.controller.ramp_min_bytes = u64::MAX;
            }
            Self::Auto => {}
            Self::AutoLearned => cfg.start_hints = learned.clone(),
            Self::Fixed(n) => cfg.pin_connections = Some(n),
        }
        cfg.permits = ConnectionPermits::new(cfg.limits);
        cfg
    }
}

#[derive(serde::Serialize)]
struct V2Row {
    scenario: String,
    mode: String,
    completion_s: f64,
    useful_avg_mib_s: f64,
    useful_peak_mib_s: f64,
    /// First moment the download ran at 90 % of its own peak.
    time_to_peak_s: Option<f64>,
    peak_connections: usize,
    connections_opened: u64,
    requests: u64,
    /// Connections opened per request: 1.0 is a new handshake for every lease.
    churn: f64,
    errors: u64,
    throttled_429: u64,
    cpu_s: Option<f64>,
    peak_handles: Option<u64>,
    learned: Vec<usize>,
    exact: bool,
}

fn v2_scenarios() -> Vec<Scenario> {
    let keep = [
        "medium file, per-connection 4 MB/s",
        "large file, per-connection 4 MB/s",
        "origin-total throttle 12 MB/s",
        "origin penalises parallelism (knee 2)",
        "high latency 150 ms, per-connection 4 MB/s",
        "429 above 4 concurrent, per-connection 3 MB/s",
        "two asymmetric links, 12 MB/s and 1.5 MB/s",
    ];
    let mut out: Vec<Scenario> = scenarios().into_iter().filter(|s| keep.contains(&s.name)).collect();
    out.push(Scenario {
        name: "large file, per-connection 1 MB/s",
        class: "large",
        size: 128 * MIB,
        links: one_link,
        needs_aliases: false,
        shape: |b| b.throttle_bps = Some(MIB),
    });
    out
}

fn v2_row(scenario: &str, mode: V2Mode, size: u64, run: &Run) -> V2Row {
    let secs = run.elapsed.as_secs_f64();
    let peak = run.snapshots.iter().map(|(_, s)| s.aggregate_bps).max().unwrap_or(0);
    let time_to_peak = run
        .snapshots
        .iter()
        .find(|(_, s)| peak > 0 && s.aggregate_bps as f64 >= peak as f64 * 0.9)
        .map(|(t, _)| t.as_secs_f64());
    let b = &run.summary.boost;
    V2Row {
        scenario: scenario.to_string(),
        mode: mode.label(),
        completion_s: secs,
        useful_avg_mib_s: mib(size) / secs,
        useful_peak_mib_s: mib(peak),
        time_to_peak_s: time_to_peak,
        peak_connections: b
            .peak_connections
            .max(run.snapshots.iter().map(|(_, s)| s.boost.active_connections).max().unwrap_or(0)),
        connections_opened: b.connections_opened,
        requests: b.requests,
        churn: if b.requests > 0 { b.connections_opened as f64 / b.requests as f64 } else { 0.0 },
        errors: b.errors,
        throttled_429: run.server_429,
        cpu_s: run.cpu.map(|c| c.as_secs_f64()),
        peak_handles: run.peak_handles,
        learned: b.learned.values().map(|l| l.connections).collect(),
        exact: run.exact,
    }
}

fn v2_modes() -> Vec<V2Mode> {
    vec![
        V2Mode::Conservative,
        V2Mode::Auto,
        V2Mode::AutoLearned,
        V2Mode::Fixed(1),
        V2Mode::Fixed(4),
        V2Mode::Fixed(8),
        V2Mode::Fixed(16),
        V2Mode::Fixed(32),
        V2Mode::Fixed(64),
    ]
}

fn v2_print(r: &V2Row) {
    eprintln!(
        "{:<46} {:<24} {:>7.2}s {:>7.2} MiB/s  peak@{:>5}  conns {:>2}  opened {:>4}/{:<4} req  churn {:.2}  err {:>2}  429 {:>3}  learned {:?}",
        r.scenario,
        r.mode,
        r.completion_s,
        r.useful_avg_mib_s,
        r.time_to_peak_s.map(|t| format!("{t:.1}s")).unwrap_or_else(|| "–".into()),
        r.peak_connections,
        r.connections_opened,
        r.requests,
        r.churn,
        r.errors,
        r.throttled_429,
        r.learned
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
async fn volt_boost_2_benchmark() {
    let aliases = aliases_available();
    let filter = std::env::var("VOLT_BENCH_FILTER").ok();
    let mut rows = Vec::new();
    for sc in v2_scenarios() {
        if filter.as_deref().is_some_and(|f| !sc.name.contains(f)) {
            continue;
        }
        if sc.needs_aliases && !aliases {
            eprintln!("skip {}: loopback aliases unavailable", sc.name);
            continue;
        }
        let mut learned = std::collections::BTreeMap::new();
        for mode in v2_modes() {
            let (name, size, shape, links) = (sc.name, sc.size, sc.shape, sc.links);
            let cfg = mode.config(&learned);
            // A pinned level ignores throttling by design (it is how a level's
            // cost is measured), so it can fail where Auto backs off. That is
            // a result, not a crash.
            let outcome = tokio::spawn(async move {
                let mut b = served(size);
                shape(&mut b);
                let origin = TestOrigin::start(b).await.unwrap();
                let run = simple(&origin, links(), cfg).await;
                let learned: std::collections::BTreeMap<InterfaceId, usize> =
                    run.summary.boost.learned.iter().map(|(id, l)| (*id, l.connections)).collect();
                (v2_row(name, mode, size, &run), learned)
            })
            .await;
            match outcome {
                Ok((row, found)) => {
                    if matches!(mode, V2Mode::Auto) {
                        learned = found;
                    }
                    v2_print(&row);
                    assert!(row.exact, "{} {}: file mismatch", row.scenario, row.mode);
                    rows.push(row);
                }
                Err(_) => {
                    eprintln!("{:<46} {:<24} FAILED (did not complete)", name, mode.label());
                    rows.push(V2Row {
                        scenario: name.to_string(),
                        mode: format!("{} (failed)", mode.label()),
                        completion_s: 0.0,
                        useful_avg_mib_s: 0.0,
                        useful_peak_mib_s: 0.0,
                        time_to_peak_s: None,
                        peak_connections: 0,
                        connections_opened: 0,
                        requests: 0,
                        churn: 0.0,
                        errors: 0,
                        throttled_429: 0,
                        cpu_s: None,
                        peak_handles: None,
                        learned: vec![],
                        exact: false,
                    });
                }
            }
        }
    }

    if let Ok(url) = std::env::var("VOLTGET_REAL_URL") {
        rows.extend(v2_real(&url).await);
    }

    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/volt-boost-bench");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("v2.json"), serde_json::to_string_pretty(&rows).unwrap()).unwrap();
    let mut md = String::from(
        "| Scenario | Mode | Time (s) | Avg (MiB/s) | Peak (MiB/s) | Time to peak (s) | Peak conns | Opened / requests | Churn | Errors | 429s | CPU (s) | Peak handles | Learned |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n",
    );
    for r in &rows {
        md.push_str(&format!(
            "| {} | {} | {:.2} | {:.2} | {:.2} | {} | {} | {} / {} | {:.2} | {} | {} | {} | {} | {:?} |\n",
            r.scenario,
            r.mode,
            r.completion_s,
            r.useful_avg_mib_s,
            r.useful_peak_mib_s,
            r.time_to_peak_s.map(|t| format!("{t:.1}")).unwrap_or_else(|| "–".into()),
            r.peak_connections,
            r.connections_opened,
            r.requests,
            r.churn,
            r.errors,
            r.throttled_429,
            r.cpu_s.map(|c| format!("{c:.2}")).unwrap_or_else(|| "–".into()),
            r.peak_handles.map(|h| h.to_string()).unwrap_or_else(|| "–".into()),
            r.learned,
        ));
    }
    std::fs::write(dir.join("v2.md"), &md).unwrap();
    eprintln!("\n{md}\nwritten to {}", dir.display());
}

/// A link benched for repeated 429s has to say so when the download ends
/// without it. A chunk still in flight when the link went offline can land
/// afterwards; it must not erase the reason and leave "bytes never
/// committed", an integrity error that sends the user to their disk. The
/// origin serves for a while and then refuses every request.
///
/// (It used to get there by pinning above the origin's concurrency limit.
/// Since a link that is still delivering is not benched by an error streak,
/// that download finishes on the connections the origin allows — the better
/// outcome — so the refusal is now total.)
///
/// Total takes in the responses already open: the origin refuses the link's
/// address and drops its connections (`refuse_cuts_open`). Since c12 a
/// single-link download's connections each ask once for their whole share,
/// so a refusal of new requests alone can come after the last request and
/// never be met, and the download completes (once in the whole suite: the
/// four shares asked in the first 26 ms, the refusal at 4 MiB, nothing asked
/// after it). No chunk lands after the link is out here, with either kind of
/// refusal: letting one erase the reason (`LinkState::on_commit`) passes this
/// test; `a_commit_after_going_offline_keeps_the_reason` holds that. This one
/// holds the end: the download stops saying 429, not "bytes never committed".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_refused_by_a_throttling_origin_says_so() {
    let mut b = served(48 * MIB);
    b.throttle_bps = Some(3 * MIB);
    b.refuse_cuts_open = true;
    let origin = std::sync::Arc::new(TestOrigin::start(b).await.unwrap());
    let out = TempFile::new("refused");
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let mut cfg = SessionConfig { pin_connections: Some(4), ..SessionConfig::default() };
    cfg.permits = ConnectionPermits::new(cfg.limits);
    let session = DownloadSession::prepare(req, cfg, one_link()).await.unwrap();
    let refusing = origin.clone();
    let refused_at = std::sync::Arc::new(std::sync::OnceLock::new());
    let at = refused_at.clone();
    let outcome = session
        .run(move |p| {
            if p.committed_bytes > 4 * MIB {
                at.get_or_init(|| {
                    let asked = refusing.stats().requests().len();
                    refusing.set(|b| b.refuse_sources = vec![(ip(A), 429)]);
                    asked
                });
            }
        })
        .await;
    let asked_after = || {
        let from = refused_at.get().copied().unwrap_or(0);
        origin.stats().requests()[from..].iter().map(|r| format!("{} {:?}", r.status, r.range)).collect::<Vec<_>>()
    };
    let err = match outcome {
        Ok(s) => panic!("refused from then on, it cannot finish: done in {:?}; asked after the refusal: {:?}", s.elapsed, asked_after()),
        Err(e) => e,
    };
    println!("MEASURE refused: asked after the refusal {:?}; {err}", asked_after());
    assert!(!matches!(err, voltget_core::Error::Integrity(_)), "throttling reported as an integrity failure: {err}");
    assert!(err.to_string().contains("429"), "the reason is the origin's refusal: {err}");
}

/// Instant Resume: a paused download ends without a summary, but its handle
/// still gives what Volt Boost learned, so the resume can start there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_session_still_reports_what_volt_boost_learned() {
    // 1 MiB/s a connection: every step up pays, so levels get judged.
    let mut b = served(256 * MIB);
    b.throttle_bps = Some(MIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("paused-learning");
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, quick(BoostMode::Auto), one_link()).await.unwrap();
    let handle = session.handle();
    assert_eq!(handle.learned(), None, "nothing before the run");
    let stopper = handle.clone();
    let mut first = None;
    let err = session
        .run(move |p| {
            // Two steps up from wherever it started: two levels judged.
            let target = p.boost.target_connections;
            let start = *first.get_or_insert(target);
            if target >= start * 4 {
                stopper.cancel();
            }
        })
        .await
        .expect_err("paused before the end");
    assert!(matches!(err, voltget_core::Error::Cancelled), "{err}");

    let learned = handle.learned().expect("a pause keeps what was learned");
    let level = learned.levels.values().next().expect("the link judged its levels");
    assert!(level.levels_judged >= 2, "{level:?}");
    assert!(level.connections >= 8, "past the start it climbed from: {level:?}");
    assert!(!learned.throttled, "the origin never refused");
}

/// Instant Resume, measured: a download paused 8 s in, once Volt Boost has
/// climbed, then resumed either cold (the size-based start, as every resume
/// was before a pause kept what it learned) or from the levels the pause
/// learned. Pairs in rotated order; one `RESUME` line per resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
async fn instant_resume_benchmark() {
    let trials: usize = std::env::var("RESUME_TRIALS").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    for trial in 0..trials {
        for k in 0..2 {
            let learned_start = (k + trial) % 2 == 1;
            // 1 MiB/s a connection and 32 MiB/s in all: the knee is near 32.
            let mut b = served(512 * MIB);
            b.throttle_bps = Some(MIB);
            b.origin_capacity_bps = Some(32 * MIB);
            let origin = TestOrigin::start(b).await.unwrap();
            let out = TempFile::new(&format!("resume-bench-{trial}-{k}"));
            let request = || DownloadRequest::new(origin.file_url(), &out.0).unwrap();

            let first = DownloadSession::prepare(request(), V2Mode::Auto.config(&Default::default()), one_link()).await.unwrap();
            let paused = first.handle();
            let stop = paused.clone();
            let pause_at = Instant::now() + Duration::from_secs(8);
            let at_pause = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let kept = at_pause.clone();
            let _ = first
                .run(move |p| {
                    kept.store(p.committed_bytes, std::sync::atomic::Ordering::Relaxed);
                    if Instant::now() >= pause_at {
                        stop.cancel();
                    }
                })
                .await
                .expect_err("paused before the end");
            let hints: std::collections::BTreeMap<InterfaceId, usize> = paused
                .learned()
                .map(|l| l.levels.iter().map(|(id, lv)| (*id, lv.connections)).collect())
                .unwrap_or_default();

            let mode = if learned_start { V2Mode::AutoLearned } else { V2Mode::Auto };
            let resumed = DownloadSession::prepare(request(), mode.config(&hints), one_link()).await.unwrap();
            let samples: Arc<Mutex<Vec<(Duration, u64, usize)>>> = Arc::default();
            let sink = samples.clone();
            let t0 = Instant::now();
            let summary = resumed
                .run(move |p| sink.lock().unwrap().push((t0.elapsed(), p.committed_bytes, p.boost.active_connections)))
                .await
                .expect("the resume finishes");
            let took = t0.elapsed();
            let s = samples.lock().unwrap();
            // From what the pause had on disk, not the resume's first sample:
            // a learned start has committed megabytes before that.
            let base = at_pause.load(std::sync::atomic::Ordering::Relaxed);
            let by = |secs: f64| s.iter().rfind(|x| x.0.as_secs_f64() <= secs).map_or(0, |x| x.1.saturating_sub(base));
            let peak = s.iter().map(|x| x.2).max().unwrap_or(0);
            let at_peak = s.iter().find(|x| x.2 * 10 >= peak * 9).map_or(0.0, |x| x.0.as_secs_f64());
            println!(
                "RESUME trial={trial} arm={} hint={:?} completion={:.2} first3_mb={:.1} first6_mb={:.1} peak={peak} at_90pct_peak_s={at_peak:.2} remaining_mb={:.1}",
                if learned_start { "learned" } else { "cold" },
                hints.values().next(),
                took.as_secs_f64(),
                by(3.0) as f64 / MIB as f64,
                by(6.0) as f64 / MIB as f64,
                summary.total_bytes.saturating_sub(base) as f64 / MIB as f64,
            );
        }
    }
}

/// Multi-WAN aggregation: link A alone, link B alone, both together, in
/// Automatic mode, for a few capacity pairs. Each link is a loopback alias
/// with its own capacity (`link_capacity_by_source`: a real ceiling that more
/// connections cannot exceed), so this measures the scheduler's aggregation,
/// not a network. Efficiency is the combined rate over the sum of the two
/// measured alone rates. Writes `target/volt-boost-bench/multiwan.{json,md}`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
async fn multi_wan_aggregation_benchmark() {
    if !aliases_available() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    #[derive(serde::Serialize)]
    struct Row {
        pair: String,
        a_mib_s: f64,
        b_mib_s: f64,
        both_mib_s: f64,
        efficiency: f64,
        both_s: f64,
        bytes_a: u64,
        bytes_b: u64,
        peak_conns_a: usize,
        peak_conns_b: usize,
        exact: bool,
    }
    let size = 96 * MIB;
    let pairs: &[(u64, u64)] = &[(12 * MIB, 3 * MIB / 2), (10 * MIB, 5 * MIB), (8 * MIB, 8 * MIB)];
    let mut rows = Vec::new();
    for &(a, b) in pairs {
        let run_with = |links: Vec<Arc<NetInterface>>| async move {
            let mut behaviour = served(size);
            behaviour.link_capacity_by_source = vec![(ip(A), a), (ip(B), b)];
            let origin = TestOrigin::start(behaviour).await.unwrap();
            simple(&origin, links, SessionConfig::default()).await
        };
        let alone_a = run_with(vec![iface(901, "LinkA", A)]).await;
        let alone_b = run_with(vec![iface(902, "LinkB", B)]).await;
        let both = run_with(two_links()).await;
        let rate = |r: &Run| mib(size) / r.elapsed.as_secs_f64();
        let peak = |r: &Run, link: usize| {
            r.snapshots.iter().filter_map(|(_, s)| s.links.get(link)).map(|l| l.active_connections).max().unwrap_or(0)
        };
        let row = Row {
            pair: format!("A {:.1} MiB/s + B {:.1} MiB/s", mib(a), mib(b)),
            a_mib_s: rate(&alone_a),
            b_mib_s: rate(&alone_b),
            both_mib_s: rate(&both),
            efficiency: rate(&both) / (rate(&alone_a) + rate(&alone_b)),
            both_s: both.elapsed.as_secs_f64(),
            bytes_a: both.summary.per_interface_bytes.get(&InterfaceId::new(901)).copied().unwrap_or(0),
            bytes_b: both.summary.per_interface_bytes.get(&InterfaceId::new(902)).copied().unwrap_or(0),
            peak_conns_a: peak(&both, 0),
            peak_conns_b: peak(&both, 1),
            exact: alone_a.exact && alone_b.exact && both.exact,
        };
        eprintln!(
            "{:<32} A {:>6.2}  B {:>6.2}  both {:>6.2} MiB/s  efficiency {:>5.1}%  bytes A/B {}/{}  peak conns A/B {}/{}",
            row.pair,
            row.a_mib_s,
            row.b_mib_s,
            row.both_mib_s,
            row.efficiency * 100.0,
            row.bytes_a,
            row.bytes_b,
            row.peak_conns_a,
            row.peak_conns_b
        );
        assert!(row.exact, "{}: file mismatch", row.pair);
        rows.push(row);
    }
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/volt-boost-bench");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("multiwan.json"), serde_json::to_string_pretty(&rows).unwrap()).unwrap();
    let mut md = String::from(
        "| Links | A alone (MiB/s) | B alone (MiB/s) | Both (MiB/s) | Efficiency | Bytes A / B | Peak conns A / B |\n|---|---|---|---|---|---|---|\n",
    );
    for r in &rows {
        md.push_str(&format!(
            "| {} | {:.2} | {:.2} | {:.2} | {:.1}% | {:.1} / {:.1} MiB | {} / {} |\n",
            r.pair,
            r.a_mib_s,
            r.b_mib_s,
            r.both_mib_s,
            r.efficiency * 100.0,
            mib(r.bytes_a),
            mib(r.bytes_b),
            r.peak_conns_a,
            r.peak_conns_b
        ));
    }
    std::fs::write(dir.join("multiwan.md"), &md).unwrap();
    eprintln!("\n{md}");
}

/// The same modes against a real server, over the machine's default adapter.
/// The file is fetched once per mode, so pick one whose size you can afford
/// eight times over.
async fn v2_real(url: &str) -> Vec<V2Row> {
    let links = voltget_core::interfaces::enumerate().expect("adapters");
    let link = links
        .into_iter()
        .filter(|i| i.oper_state == OperState::Up && i.has_gateway && !i.ipv4.is_empty())
        .find(|i| matches!(i.kind, InterfaceKind::Ethernet | InterfaceKind::WiFi))
        .map(Arc::new)
        .expect("an up Ethernet or Wi-Fi adapter with a gateway");
    let mut rows = Vec::new();
    let mut learned = std::collections::BTreeMap::new();
    for mode in v2_modes() {
        let out = TempFile::new("real");
        let req = DownloadRequest::new(url, &out.0).unwrap();
        let session = DownloadSession::prepare(req, mode.config(&learned), vec![link.clone()]).await.unwrap();
        let snapshots: Arc<Mutex<Vec<(Duration, ProgressSnapshot)>>> = Arc::default();
        let sink = snapshots.clone();
        let start = Instant::now();
        let cpu0 = process::cpu_time();
        let summary = session
            .run(move |s| sink.lock().unwrap().push((start.elapsed(), s)))
            .await
            .expect("real download");
        let run = Run {
            started: start,
            elapsed: start.elapsed(),
            snapshots: std::mem::take(&mut *snapshots.lock().unwrap()),
            exact: true,
            server_peak: 0,
            server_429: 0,
            cpu: match (cpu0, process::cpu_time()) {
                (Some(a), Some(b)) => Some(b.saturating_sub(a)),
                _ => None,
            },
            peak_working_set: None,
            peak_handles: process::handles(),
            summary,
        };
        if matches!(mode, V2Mode::Auto) {
            learned = run.summary.boost.learned.iter().map(|(id, l)| (*id, l.connections)).collect();
        }
        let row = v2_row(&format!("REAL {}", link.name), mode, run.summary.total_bytes, &run);
        v2_print(&row);
        rows.push(row);
    }
    rows
}

/// The A5 matrix beyond connection counts: tiny files, HTTP/2, a proxy, 503,
/// loss (stalled connections) and cut responses, each at pinned levels and in
/// Automatic mode. Loopback against the synthetic origin, so a model of each
/// constraint, not a network. Writes `target/volt-boost-bench/a5.{json,md}`.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
async fn protocol_and_failure_benchmark() {
    #[derive(Clone, Copy)]
    enum Via {
        Plain,
        H2,
        Proxy,
    }
    struct Case {
        name: &'static str,
        size: u64,
        /// Downloads of `size` in a row: tiny files are about per-file cost.
        count: usize,
        via: Via,
        shape: fn(&mut Behaviour),
    }
    let cases = [
        Case {
            name: "tiny files, 20 x 256 KiB, 4 MB/s per connection",
            size: 256 * 1024,
            count: 20,
            via: Via::Plain,
            shape: |b| b.throttle_bps = Some(4 * MIB),
        },
        Case {
            name: "HTTP/1.1, 64 MiB, 4 MB/s per connection",
            size: 64 * MIB,
            count: 1,
            via: Via::Plain,
            shape: |b| b.throttle_bps = Some(4 * MIB),
        },
        Case {
            name: "HTTP/2 over TLS, 64 MiB, 4 MB/s per stream",
            size: 64 * MIB,
            count: 1,
            via: Via::H2,
            shape: |b| b.throttle_bps = Some(4 * MIB),
        },
        Case {
            name: "through an HTTP proxy, 64 MiB, 4 MB/s per connection",
            size: 64 * MIB,
            count: 1,
            via: Via::Proxy,
            shape: |b| b.throttle_bps = Some(4 * MIB),
        },
        Case {
            name: "503 above 4 concurrent, 3 MB/s per connection",
            size: 48 * MIB,
            count: 1,
            via: Via::Plain,
            shape: |b| {
                b.throttle_bps = Some(3 * MIB);
                b.max_concurrent = Some(4);
                b.busy_status = 503;
            },
        },
        Case {
            name: "loss: 6 connections stall, 4 MB/s per connection",
            size: 64 * MIB,
            count: 1,
            via: Via::Plain,
            shape: |b| {
                b.throttle_bps = Some(4 * MIB);
                b.stall_sources = vec![(ip(A), 512 * 1024)];
                b.stall_limit = Some(6);
            },
        },
        Case {
            name: "every response cut at 1 MiB, 4 MB/s per connection",
            size: 64 * MIB,
            count: 1,
            via: Via::Plain,
            shape: |b| {
                b.throttle_bps = Some(4 * MIB);
                b.fail_after_bytes = Some(MIB);
            },
        },
    ];
    let modes = [
        V2Mode::Fixed(1),
        V2Mode::Fixed(4),
        V2Mode::Fixed(8),
        V2Mode::Fixed(16),
        V2Mode::Fixed(32),
        V2Mode::Fixed(64),
        V2Mode::Auto,
    ];
    let filter = std::env::var("VOLT_BENCH_FILTER").ok();
    let can_trust = cfg!(feature = "test-trust-roots");

    #[derive(serde::Serialize)]
    struct Row {
        scenario: String,
        mode: String,
        completion_s: Option<f64>,
        useful_avg_mib_s: Option<f64>,
        time_to_peak_s: Option<f64>,
        peak_connections: usize,
        churn: f64,
        errors: u64,
        busy_answers: u64,
        cpu_s: Option<f64>,
        peak_working_set_mib: Option<f64>,
        peak_handles: Option<u64>,
    }
    let mut rows = Vec::new();
    for case in &cases {
        if filter.as_deref().is_some_and(|f| !case.name.contains(f)) {
            continue;
        }
        if matches!(case.via, Via::H2) && !can_trust {
            eprintln!("skip {}: run with --features test-trust-roots", case.name);
            continue;
        }
        for mode in modes {
            let (size, count, via, shape, name) = (case.size, case.count, case.via, case.shape, case.name);
            let outcome = tokio::spawn(async move {
                let mut b = served(size);
                shape(&mut b);
                let origin = match via {
                    Via::H2 => {
                        let (o, ca) = TestOrigin::start_tls(b).await.unwrap();
                        trust_for_test(ca);
                        o
                    }
                    _ => TestOrigin::start(b).await.unwrap(),
                };
                let proxy = match via {
                    Via::Proxy => Some(
                        voltget_testserver::TestProxy::start(voltget_testserver::TestProxyKind::Http, None)
                            .await
                            .unwrap(),
                    ),
                    _ => None,
                };
                let started = Instant::now();
                let mut runs = Vec::new();
                for _ in 0..count {
                    let mut cfg = mode.config(&Default::default());
                    if let Some(p) = &proxy {
                        cfg.client.proxy = Some(Arc::new(voltget_core::net::proxy::Proxy::new(
                            voltget_core::net::proxy::ProxyKind::Http,
                            "127.0.0.1",
                            p.port(),
                        )));
                    }
                    runs.push(simple(&origin, one_link(), cfg).await);
                }
                let total = started.elapsed();
                let stats = origin.stats();
                let h2 = stats.h2_connections.load(std::sync::atomic::Ordering::Relaxed);
                let busy = stats.throttled_responses.load(std::sync::atomic::Ordering::Relaxed);
                (runs, total, h2, busy)
            })
            .await;
            let row = match outcome {
                Ok((runs, total, h2, busy)) => {
                    if matches!(via, Via::H2) {
                        assert!(h2 > 0, "{name}: HTTP/2 was not negotiated");
                    }
                    assert!(runs.iter().all(|r| r.exact), "{name} {}: file mismatch", mode.label());
                    let secs = total.as_secs_f64();
                    let last = runs.last().unwrap();
                    let peak = last.snapshots.iter().map(|(_, s)| s.aggregate_bps).max().unwrap_or(0);
                    let (opened, requests, errors) = runs.iter().fold((0, 0, 0), |(o, r, e), run| {
                        let b = &run.summary.boost;
                        (o + b.connections_opened, r + b.requests, e + b.errors)
                    });
                    Row {
                        scenario: name.into(),
                        mode: mode.label(),
                        completion_s: Some(secs),
                        useful_avg_mib_s: Some(mib(size * count as u64) / secs),
                        time_to_peak_s: last
                            .snapshots
                            .iter()
                            .find(|(_, s)| peak > 0 && s.aggregate_bps as f64 >= peak as f64 * 0.9)
                            .map(|(t, _)| t.as_secs_f64()),
                        peak_connections: runs.iter().map(|r| r.summary.boost.peak_connections).max().unwrap_or(0),
                        churn: if requests > 0 { opened as f64 / requests as f64 } else { 0.0 },
                        errors,
                        busy_answers: busy,
                        cpu_s: runs.iter().map(|r| r.cpu.map(|c| c.as_secs_f64())).sum(),
                        peak_working_set_mib: runs.iter().filter_map(|r| r.peak_working_set).max().map(mib),
                        peak_handles: runs.iter().filter_map(|r| r.peak_handles).max(),
                    }
                }
                Err(_) => Row {
                    scenario: name.into(),
                    mode: format!("{} (failed)", mode.label()),
                    completion_s: None,
                    useful_avg_mib_s: None,
                    time_to_peak_s: None,
                    peak_connections: 0,
                    churn: 0.0,
                    errors: 0,
                    busy_answers: 0,
                    cpu_s: None,
                    peak_working_set_mib: None,
                    peak_handles: None,
                },
            };
            eprintln!(
                "{:<56} {:<14} {:>8} {:>7} MiB/s conns {:>2} churn {:.2} err {:>3} busy {:>3}",
                row.scenario,
                row.mode,
                row.completion_s.map(|t| format!("{t:.2}s")).unwrap_or_else(|| "failed".into()),
                row.useful_avg_mib_s.map(|t| format!("{t:.1}")).unwrap_or_else(|| "-".into()),
                row.peak_connections,
                row.churn,
                row.errors,
                row.busy_answers
            );
            rows.push(row);
        }
    }
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/volt-boost-bench");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a5.json"), serde_json::to_string_pretty(&rows).unwrap()).unwrap();
    let opt = |v: Option<f64>, p: usize| v.map(|x| format!("{x:.p$}")).unwrap_or_else(|| "-".into());
    let mut md = String::from(
        "| Scenario | Mode | Time (s) | Avg (MiB/s) | Time to peak (s) | Peak conns | Churn | Errors | Busy answers | CPU (s) | Peak working set (MiB) | Peak handles |\n|---|---|---|---|---|---|---|---|---|---|---|---|\n",
    );
    for r in &rows {
        md.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {:.2} | {} | {} | {} | {} | {} |\n",
            r.scenario,
            r.mode,
            opt(r.completion_s, 2),
            opt(r.useful_avg_mib_s, 1),
            opt(r.time_to_peak_s, 1),
            r.peak_connections,
            r.churn,
            r.errors,
            r.busy_answers,
            opt(r.cpu_s, 2),
            opt(r.peak_working_set_mib, 0),
            r.peak_handles.map(|h| h.to_string()).unwrap_or_else(|| "-".into()),
        ));
    }
    std::fs::write(dir.join("a5.md"), &md).unwrap();
    eprintln!("\n{md}\nwritten to {}", dir.display());
}

/// Trust a local HTTPS origin's certificate, in a build that allows it.
#[cfg(feature = "test-trust-roots")]
fn trust_for_test(ca: Vec<u8>) {
    voltget_core::net::tls::test_roots::add_der(ca);
}

#[cfg(not(feature = "test-trust-roots"))]
fn trust_for_test(_: Vec<u8>) {}
