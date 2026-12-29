// SPDX-License-Identifier: AGPL-3.0-only
//! Request admission pacing (`net::pacing`): an origin that limits the
//! *request rate* is told apart from one that limits *connections*, and
//! answered by spacing requests rather than by closing connections that are
//! delivering (perf/v2-speed-recovery, c9).
//!
//! Each test has its own origin (port), so its gate, deadlines and bucket are
//! its own; the gates are per origin and network for the whole process.

// The turn (`one_at_a_time`) is held across every await of a test, on purpose.
#![allow(clippy::await_holding_lock)]

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::pacing::{PaceHint, INITIAL_INTERVAL};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_testserver::{Behaviour, LimitReqRule, RateLimitRule, TestOrigin};

const MIB: u64 = 1024 * 1024;
const LINK: u32 = 931;

fn iface() -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(LINK),
        ipv6_if_index: LINK,
        name: "PaceEthernet".to_string(),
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

/// These tests are measurements: each runs a real download against a
/// throttled, rate-limiting origin on its own multi-thread runtime, and
/// asserts on when requests reached the origin (a lone request refused
/// seconds after the opening, gaps no shorter than the pace, a finish
/// inside a bound). Ten of them beside each other on one machine starve one
/// another's timers and origins, and a scenario's own precondition then
/// fails (the workspace run with `--test-threads 6`: rounds 89, 92, 95, 97
/// and the F2 gate each lost one test of this file that way, a different
/// one each time, and every one passed alone). So they take turns, whatever
/// `--test-threads` says. Nothing asserted is loosened.
fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A test that failed while it held the turn must not fail the others.
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-pace-{tag}-{}-{nanos}.bin", std::process::id())))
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

/// The production engine, with its own permits.
fn production() -> SessionConfig {
    let mut c = SessionConfig { boost: BoostMode::Auto, ..SessionConfig::default() };
    c.permits = ConnectionPermits::new(c.limits);
    c
}

/// An origin on a 10.5 MiB/s line that serves each response at up to
/// 3.5 MiB/s (three connections fill the line), 60 ms away, and limits the
/// request rate with a leaky bucket: four requests at once from an idle
/// bucket, then one per two seconds; the excess is answered `429` with no
/// `Retry-After` while the responses already granted go on.
fn rate_limited(size: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.throttle_bps = Some(7 * MIB / 2);
    b.origin_capacity_bps = Some(21 * MIB / 2);
    b.response_delay = Some(Duration::from_millis(60));
    b.connection_setup = Some(Duration::from_millis(40));
    b.limit_req = Some(LimitReqRule { rate_per_sec: 0.5, burst: 3, status: 429, retry_after_secs: None, per_source: false });
    b
}

/// The origin of [`rate_limited`] with a second, sustained rule as well: one
/// request per four seconds, with one more than the first rule in hand. The
/// pace the gate starts at keeps the first rule; each request at that pace
/// fills the second a little, so a lone, paced request is refused some
/// seconds after the opening, when the requests served in the seconds
/// before it are the pace's own, one an interval.
fn sustained_rate_limited(size: u64) -> Behaviour {
    let mut b = rate_limited(size);
    b.limit_req_sustained = Some(LimitReqRule { rate_per_sec: 0.25, burst: 4, status: 429, retry_after_secs: None, per_source: false });
    b
}

/// A CDN that limits nothing: 1.5 MiB/s per response, 16 MiB/s in all, 25 ms away.
fn open_cdn(size: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.throttle_bps = Some(3 * MIB / 2);
    b.origin_capacity_bps = Some(16 * MIB);
    b.response_delay = Some(Duration::from_millis(25));
    b.connection_setup = Some(Duration::from_millis(30));
    b
}

struct Run {
    elapsed: Duration,
    summary: DownloadSummary,
    exact: bool,
}

async fn download(origin: &TestOrigin, cfg: SessionConfig, out: &TempFile) -> Run {
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, vec![iface()]).await.unwrap();
    let start = Instant::now();
    let summary = session.run(|_| {}).await.expect("download should complete");
    let elapsed = start.elapsed();
    let exact = std::fs::read(&out.0).unwrap() == origin.body().as_ref();
    Run { elapsed, summary, exact }
}

fn refusals(origin: &TestOrigin) -> u64 {
    origin.stats().limit_req_refused.load(Ordering::Relaxed)
}

/// The origin's request timeline: milliseconds since its first request, with
/// `!` on a refused one.
fn timeline(origin: &TestOrigin) -> String {
    let log = origin.stats().limit_req_log();
    let Some((t0, _)) = log.first() else { return String::new() };
    log.iter().map(|(t, r)| format!("{}{}", t.saturating_duration_since(*t0).as_millis(), if *r { "!" } else { "" })).collect::<Vec<_>>().join(" ")
}

/// Refused requests the origin got alone: none other arrived within a second
/// before them.
fn lone_refusals(origin: &TestOrigin) -> usize {
    let log = origin.stats().limit_req_log();
    (0..log.len()).filter(|&i| log[i].1 && (i == 0 || log[i].0.saturating_duration_since(log[i - 1].0) > Duration::from_secs(1))).count()
}

/// Gaps between requests the origin *served* after its first refusal: a paced
/// client never asks faster than its pace from then on.
fn served_gaps_after_first_refusal(origin: &TestOrigin) -> Vec<Duration> {
    let log = origin.stats().limit_req_log();
    let Some(first) = log.iter().position(|(_, refused)| *refused) else { return Vec::new() };
    let served: Vec<Instant> = log[first..].iter().filter(|(_, r)| !*r).map(|(t, _)| *t).collect();
    served.windows(2).map(|w| w[1].saturating_duration_since(w[0])).collect()
}

/// **First contact with a request-rate limiter.** The opening is gradual, so
/// the limiter is met with one or two refused requests, not six; the
/// connections it served go on, no refusal level is learned, the pace is,
/// and no later request is asked faster than that pace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rate_limiter_at_first_contact_paces_requests_and_learns_no_connection_ceiling() {
    let _one_at_a_time = one_at_a_time();
    let origin = TestOrigin::start(rate_limited(48 * MIB)).await.unwrap();
    let out = TempFile::new("first-contact");
    let run = download(&origin, production(), &out).await;
    let b = &run.summary.boost;
    let learned = b.learned.get(&InterfaceId::new(LINK)).copied();
    let gaps = served_gaps_after_first_refusal(&origin);
    println!(
        "first contact: {:.2} s, refusals {} (rate {}, conn {}), peak served {}, pace {:?}, pace waits {} ({:.2} s), learned {:?}, gaps {:?}",
        run.elapsed.as_secs_f64(),
        refusals(&origin),
        b.rate_refusals,
        b.conn_refusals,
        origin.stats().peak_concurrency(),
        b.pace.get(&InterfaceId::new(LINK)),
        b.pace_waits,
        b.pace_wait_total.as_secs_f64(),
        learned,
        gaps.iter().map(|d| d.as_millis()).collect::<Vec<_>>()
    );
    println!("first contact timeline: {}", timeline(&origin));
    assert!(run.exact, "the file must be byte-exact");
    assert!(refusals(&origin) >= 1, "the scenario needs the limiter to refuse at least once");
    assert!(refusals(&origin) <= 3, "the opening stops at the first refusal: {} refused", refusals(&origin));
    assert_eq!(b.conn_refusals, 0, "a burst refusal is not an answer about connections");
    assert!(b.rate_refusals >= 1);
    assert_eq!(learned.and_then(|l| l.refused_above), None, "no connection ceiling is learned from a rate limiter: {learned:?}");
    let pace = b.pace.get(&InterfaceId::new(LINK)).expect("the origin is paced at the end");
    assert!(pace.interval >= INITIAL_INTERVAL, "{pace:?}");
    assert!(pace.burst >= 2, "the burst the origin served is remembered: {pace:?}");
    assert!(origin.stats().peak_concurrency() >= 3, "the connections the origin served were kept: peak {}", origin.stats().peak_concurrency());
    for g in &gaps {
        assert!(*g >= pace.interval.mul_f64(0.9), "asked faster than the pace after the refusal: {gaps:?}");
    }
    // One connection alone would take about 13.7 s; the line is full at three.
    // The first contact pays for the opening's refusal: the connections it
    // kept run their first requests out and wait a pace each for the next.
    // Since c12 each first request is its connection's whole share (c11:
    // horizon-sized pieces, 10-17 requests and 13.6 s here), and the probe's
    // request is the first worker's.
    assert!(run.elapsed < Duration::from_secs(11), "{:.2} s: the download fell back to too few connections", run.elapsed.as_secs_f64());
    let requests = origin.stats().total_requests.load(Ordering::Relaxed);
    assert!(requests <= 10, "{requests} requests for a 48 MiB file: about one per connection");
}

/// **The next download from a paced origin** (the B1 second round, and a
/// resume) opens the remembered burst at once, paces from its first request,
/// draws no refusal, and runs the connections the origin takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remembered_pace_opens_the_served_burst_at_once_and_draws_no_refusal() {
    let _one_at_a_time = one_at_a_time();
    let origin = TestOrigin::start(rate_limited(48 * MIB)).await.unwrap();
    let out = TempFile::new("remembered");
    let mut cfg = production();
    cfg.start_hints.insert(InterfaceId::new(LINK), 3);
    cfg.start_pace.insert(InterfaceId::new(LINK), PaceHint { interval: INITIAL_INTERVAL, burst: 3 });
    let run = download(&origin, cfg, &out).await;
    let b = &run.summary.boost;
    println!(
        "remembered: {:.2} s, refusals {}, peak served {}, pace {:?}, waits {} ({:.2} s)",
        run.elapsed.as_secs_f64(),
        refusals(&origin),
        origin.stats().peak_concurrency(),
        b.pace.get(&InterfaceId::new(LINK)),
        b.pace_waits,
        b.pace_wait_total.as_secs_f64()
    );
    assert!(run.exact);
    assert_eq!(refusals(&origin), 0, "a remembered pace provokes nothing");
    assert!(origin.stats().peak_concurrency() >= 3, "the burst opened at once: peak {}", origin.stats().peak_concurrency());
    assert!(b.pace.contains_key(&InterfaceId::new(LINK)), "still paced at the end");
    assert!(run.elapsed < Duration::from_secs(8), "{:.2} s", run.elapsed.as_secs_f64());
}

/// **One lone refusal on a paced origin** (B1's first round, then its second
/// round and B4 in the same app). An origin whose sustained rule is slower
/// than the pace the gate starts at refuses a lone, spaced request some
/// seconds after the opening. That says the pace is too fast, and nothing
/// about how many requests the origin takes at once: the interval is
/// tightened and the burst the opening served is kept. (c10 also cut the
/// burst to the requests served in the seconds before the refusal, less
/// one: under a pace that is the pace's own one, so it learned a burst of
/// one. The next download's probe then spent the whole burst and its first
/// worker waited a full interval behind it: 5 s to the first byte against
/// one, measured.) The next download opens the kept burst at once: its first
/// worker's request follows its probe within a round trip, and it draws no
/// refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lone_refusal_on_a_paced_origin_keeps_the_served_burst_and_the_next_download_opens_it_at_once() {
    let _one_at_a_time = one_at_a_time();
    // Long enough to keep asking past the sustained rule's limit, about 7 s
    // in. Since c12 a connection on one link asks once for its share, so the
    // asks after the opening are few: at 48 MiB the first download asked
    // nothing after 4.7 s in 4 runs of 6 and was never refused alone (2 of 6
    // at 72 MiB, none of 6 at 96: 66-…/tests/itg-fl-size.log). 96 is no
    // guarantee either: RC3's g3 gate finished one after two asks, byte-exact,
    // and never met the rule. That is no answer about the engine, so the
    // scenario is set up again on a new origin (its own gate and rules); what
    // is asserted about a run that did meet it is unchanged.
    let out = TempFile::new("lone-first");
    let mut set_up = 1;
    let (origin, first) = loop {
        let origin = TestOrigin::start(sustained_rate_limited(96 * MIB)).await.unwrap();
        let first = download(&origin, production(), &out).await;
        assert!(first.exact, "the file must be byte-exact");
        if lone_refusals(&origin) >= 1 || set_up == 5 {
            break (origin, first);
        }
        println!("lone refusal, set-up {set_up}: no lone request was refused ({}); again", timeline(&origin));
        let _ = std::fs::remove_file(&out.0);
        set_up += 1;
    };
    let b = &first.summary.boost;
    let lone = lone_refusals(&origin);
    println!(
        "lone refusal, first download: {:.2} s, refusals {} (lone {lone}; rate {}, conn {}), peak served {}, pace {:?}, learned {:?}",
        first.elapsed.as_secs_f64(),
        refusals(&origin),
        b.rate_refusals,
        b.conn_refusals,
        origin.stats().peak_concurrency(),
        b.pace.get(&InterfaceId::new(LINK)),
        b.learned.get(&InterfaceId::new(LINK))
    );
    println!("lone refusal, first timeline: {}", timeline(&origin));
    assert!(first.exact, "the file must be byte-exact");
    assert!(lone >= 1, "the scenario needs a lone, paced request to be refused");
    assert_eq!(b.conn_refusals, 0, "the first lone refusal on a paced origin tightens the pace; it is no answer about connections");
    let pace = *b.pace.get(&InterfaceId::new(LINK)).expect("the origin is paced at the end");
    assert!(pace.interval > INITIAL_INTERVAL, "the lone refusal tightened the pace: {pace:?}");

    // The hold between the two (B1's rounds ran a minute apart): the
    // origin's rules drain, and so does the gate's count. The next download
    // is given the pace as the app remembers it; the live gate keeps its own.
    tokio::time::sleep(Duration::from_secs(12)).await;
    let (seen, refused_before) = (origin.stats().limit_req_log().len(), refusals(&origin));
    let out2 = TempFile::new("lone-second");
    let mut cfg = production();
    cfg.start_pace.insert(InterfaceId::new(LINK), pace);
    let second = download(&origin, cfg, &out2).await;
    let log = origin.stats().limit_req_log();
    // Its first request is the probe; the second is its first worker's.
    let probe_to_worker = log[seen + 1].0.saturating_duration_since(log[seen].0);
    println!(
        "lone refusal, second download: {:.2} s, probe to first worker {} ms, refusals {}, pace {:?}",
        second.elapsed.as_secs_f64(),
        probe_to_worker.as_millis(),
        refusals(&origin) - refused_before,
        second.summary.boost.pace.get(&InterfaceId::new(LINK))
    );
    println!(
        "lone refusal, second timeline: {}",
        log[seen..].iter().map(|(t, r)| format!("{}{}", t.saturating_duration_since(log[seen].0).as_millis(), if *r { "!" } else { "" })).collect::<Vec<_>>().join(" ")
    );
    assert!(second.exact, "the file must be byte-exact");
    assert!(pace.burst >= 2, "a lone refusal cut the burst the origin served at once: {pace:?}");
    assert!(probe_to_worker < INITIAL_INTERVAL, "the next download held its first worker {} ms behind its probe", probe_to_worker.as_millis());
    assert_eq!(refusals(&origin), refused_before, "the next download drew a refusal");
}

/// **A true connection limit is still learned.** An origin that takes three
/// responses at once and refuses a fourth whatever its spacing, naming a
/// wait: the opening meets it as a burst with a wait named (a cooldown,
/// honoured once), the next burst is paced, the first lone, paced request
/// refused tightens the pace, and the second is the answer about
/// connections, remembered as a refusal always was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_limit_is_told_from_a_rate_limit_and_learned_as_a_ceiling() {
    let _one_at_a_time = one_at_a_time();
    let mut b = Behaviour::serving(Behaviour::pseudo_random((128 * MIB) as usize));
    b.throttle_bps = Some(3 * MIB);
    b.response_delay = Some(Duration::from_millis(40));
    b.connection_setup = Some(Duration::from_millis(30));
    b.max_concurrent = Some(3);
    b.busy_status = 429;
    b.retry_after_secs = Some(1);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("conn-limit");
    let run = download(&origin, production(), &out).await;
    let boost = &run.summary.boost;
    let learned = boost.learned.get(&InterfaceId::new(LINK)).copied();
    println!(
        "connection limit: {:.2} s, throttled {}, rate {}, conn {}, cooldown {}, peak served {}, learned {:?}",
        run.elapsed.as_secs_f64(),
        origin.stats().throttled_responses.load(Ordering::Relaxed),
        boost.rate_refusals,
        boost.conn_refusals,
        boost.cooldown_refusals,
        origin.stats().peak_concurrency(),
        learned
    );
    assert!(run.exact);
    assert!(boost.cooldown_refusals >= 1, "the opening's burst, refused with a wait named, is a cooldown first");
    // The download runs at the connections the origin serves (three, or one
    // either side: the origin counts a response active a moment before and
    // after its body). A ceiling is learned only from a second lone, paced
    // request refused (c10); a download that ends after the first lone
    // refusal has held the level and learned none. The ceiling a lone
    // refusal sets can sit one below the origin's three (the same counting),
    // and a level proven above it afterwards lifts it (`mark_proven`): the
    // learned level is then the origin's own. Whatever is remembered is
    // never above what the origin takes.
    let l = learned.expect("a level is learned");
    assert!((2..=4).contains(&l.connections), "{learned:?}");
    if let Some(r) = l.refused_above {
        assert!(boost.conn_refusals >= 1, "a ceiling comes only from a lone refusal: {learned:?}");
        assert!((1..=4).contains(&r), "a ceiling above what the origin takes: {learned:?}");
    }
    assert!(origin.stats().peak_concurrency() <= 4);
    assert!(run.elapsed < Duration::from_secs(40), "{:.2} s: a connection-limited origin was paced", run.elapsed.as_secs_f64());
}

/// **A wait named for a burst is a cooldown, not a pace.** An edge that
/// counts requests in a window and answers `429` with `Retry-After` to the
/// window's end (B2's origin): the start level's requests trip it once; the
/// wait is honoured, nothing is cut, no pace is set and no ceiling learned,
/// and after the wait the download runs at its level again, opened two
/// requests per round trip. (c9 answered this with a 2 s pace after the
/// wait: 21 s for 100 MB against 9 s.) Since c12 the opening is eight
/// requests in all (the probe's is the first worker's, and each connection
/// asks once), so the edge here takes seven in four seconds: the eighth
/// trips it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_refused_with_a_wait_named_is_waited_out_and_the_level_kept() {
    let _one_at_a_time = one_at_a_time();
    let mut b = Behaviour::serving(Behaviour::pseudo_random((128 * MIB) as usize));
    b.throttle_bps = Some(3 * MIB);
    b.response_delay = Some(Duration::from_millis(40));
    b.connection_setup = Some(Duration::from_millis(30));
    b.rate_limit = Some(RateLimitRule { requests: 7, window: Duration::from_secs(4), block: Duration::from_secs(3), per_source: false });
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("window-cooldown");
    let run = download(&origin, production(), &out).await;
    let boost = &run.summary.boost;
    let learned = boost.learned.get(&InterfaceId::new(LINK)).copied();
    let blocks = origin.stats().rate_blocks.load(Ordering::Relaxed);
    println!(
        "window cooldown: {:.2} s, blocks {}, refused {}, rate {}, conn {}, cooldown {}, peak served {}, pace {:?}, learned {:?}",
        run.elapsed.as_secs_f64(),
        blocks,
        origin.stats().rate_limited_responses.load(Ordering::Relaxed),
        boost.rate_refusals,
        boost.conn_refusals,
        boost.cooldown_refusals,
        origin.stats().peak_concurrency(),
        boost.pace,
        learned
    );
    assert!(run.exact);
    assert!(blocks >= 1, "the scenario needs the window to be tripped once");
    assert!(boost.cooldown_refusals >= 1, "a burst refused with a wait named is a cooldown");
    assert_eq!(boost.conn_refusals, 0, "a wait named for a burst is not an answer about connections");
    assert_eq!(learned.and_then(|l| l.refused_above), None, "no connection ceiling is learned from a window: {learned:?}");
    if blocks == 1 {
        assert_eq!(boost.rate_refusals, 0, "the first wait named is honoured, not paced");
        assert!(boost.pace.is_empty(), "no pace from a wait named once: {:?}", boost.pace);
    }
    assert!(origin.stats().peak_concurrency() >= 8, "the level was kept through the wait: peak {}", origin.stats().peak_concurrency());
    assert!(run.elapsed < Duration::from_secs(12), "{:.2} s: 128 MiB at 8 x 3 MiB/s plus one 3 s wait", run.elapsed.as_secs_f64());
}

/// **D-b: the refusal at the end of an honoured wait is the same wait, not a
/// pace.** An edge that takes ten responses at once and answers an eleventh
/// with `429, Retry-After: 2` and a two-second lockout (every request inside
/// it refused; the local cooldown10 scenario). The wait is honoured; the first
/// requests sent as it ends can still meet the door (the edge's clock and
/// ours differ by a round trip, and the responses served before it may still
/// be counted; here the lockout outlasts the wait it names by 300 ms, so the
/// first requests after the wait meet it every time). c16 took that second refusal for pressure on the request
/// budget and paced the origin at one request per 2.2 s for the rest of the
/// download (19 s against 8.6 s, about one run in three; 72 §8). It must be
/// waited out like the first: no pace, the level kept, every download fast.
/// Five downloads, each from its own origin (gate), because the edge case
/// does not come every time (unfixed, two of three runs of three were paced).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_as_an_honoured_wait_ends_is_waited_out_again_and_never_paces_the_origin() {
    let _one_at_a_time = one_at_a_time();
    for round in 0..5 {
        let mut b = Behaviour::serving(Behaviour::pseudo_random((128 * MIB) as usize));
        b.throttle_bps = Some(3 * MIB);
        b.origin_capacity_bps = Some(30 * MIB);
        b.response_delay = Some(Duration::from_millis(30));
        b.connection_setup = Some(Duration::from_millis(20));
        b.max_concurrent = Some(10);
        b.busy_cooldown = true;
        b.busy_cooldown_overrun = Duration::from_millis(300);
        b.retry_after_secs = Some(2);
        let origin = TestOrigin::start(b).await.unwrap();
        let out = TempFile::new("door-cooldown");
        let run = download(&origin, production(), &out).await;
        let boost = &run.summary.boost;
        println!(
            "door cooldown r{round}: {:.2} s, lockouts {}, throttled {}, rate {}, conn {}, cooldown {}, peak served {}, pace {:?}",
            run.elapsed.as_secs_f64(),
            origin.stats().busy_blocks.load(Ordering::Relaxed),
            origin.stats().throttled_responses.load(Ordering::Relaxed),
            boost.rate_refusals,
            boost.conn_refusals,
            boost.cooldown_refusals,
            origin.stats().peak_concurrency(),
            boost.pace
        );
        assert!(run.exact);
        assert!(origin.stats().busy_blocks.load(Ordering::Relaxed) >= 1, "the scenario needs the door closed at least once");
        // One lockout: every refusal answered it (inside the wait or as it
        // ended), so nothing may be paced. A second lockout later in the
        // download is still read as request pressure (c12's rule for a
        // window edge, unchanged here) and may be paced, but never with the
        // burst of one that a window emptied by the wait used to teach.
        if origin.stats().busy_blocks.load(Ordering::Relaxed) == 1 {
            assert!(boost.pace.is_empty(), "r{round}: an origin that named its one wait was paced: {:?}", boost.pace);
        }
        assert!(boost.pace.values().all(|p| p.burst > 1), "r{round}: a burst of one learned after a wait: {:?}", boost.pace);
        assert!(run.elapsed < Duration::from_secs(14), "r{round}: {:.2} s: 128 MiB at 10 x 3 MiB/s plus its waits", run.elapsed.as_secs_f64());
    }
}

/// **D-b, the other side: a request-rate limiter that names its wait is
/// still paced, not cut.** [`rate_limited`]'s origin answering its excess
/// with `Retry-After: 2`. After the first wait (a cooldown) the origin serves
/// the first request again and refuses the next: request pressure, paced as
/// before. The D-b edge rule judges a refused burst as a lone request only
/// while nothing was served since the wait; a first version that did so for
/// any refusal in the second after a wait read these as answers about
/// connections and cut the level (74 HTTP/2 fixture `h2-429`: +16 %).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_rate_limiter_naming_its_wait_is_paced_after_its_cooldown_and_never_cut() {
    let _one_at_a_time = one_at_a_time();
    a_rate_limiter_naming_its_wait(Duration::ZERO).await;
}

/// The same with the refusal of two requests sent together always heard
/// before the other is served (103): an origin refuses at once and takes a
/// moment to serve. Which of two answers comes first is no news about the
/// origin. Judged on arrival, the refusal was an answer about connections
/// (the other request, still awaiting its head, counted as served): the
/// level was cut and the pace dropped. It came about by chance in one run in
/// six above, and every time here.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_rate_limiter_heard_before_the_request_it_served_is_not_a_connection_limit() {
    let _one_at_a_time = one_at_a_time();
    a_rate_limiter_naming_its_wait(Duration::from_millis(60)).await;
}

async fn a_rate_limiter_naming_its_wait(served_later: Duration) {
    let mut b = rate_limited(48 * MIB);
    b.limit_req_served_later = served_later;
    b.limit_req = Some(LimitReqRule { rate_per_sec: 0.5, burst: 3, status: 429, retry_after_secs: Some(2), per_source: false });
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("rate-wait");
    let run = download(&origin, production(), &out).await;
    let boost = &run.summary.boost;
    let learned = boost.learned.get(&InterfaceId::new(LINK)).copied();
    println!(
        "rate limiter naming its wait: {:.2} s, refused {}, rate {}, conn {}, cooldown {}, pace {:?}, learned {:?}; {}",
        run.elapsed.as_secs_f64(),
        refusals(&origin),
        boost.rate_refusals,
        boost.conn_refusals,
        boost.cooldown_refusals,
        boost.pace,
        learned,
        timeline(&origin)
    );
    assert!(run.exact);
    assert!(refusals(&origin) >= 1, "the scenario needs the limiter to refuse");
    assert_eq!(boost.conn_refusals, 0, "a request-rate limiter is not an answer about connections");
    assert_eq!(learned.and_then(|l| l.refused_above), None, "no connection ceiling from a request-rate limit: {learned:?}");
}

/// **An origin that never refuses is not slowed.** The opening costs a few
/// round trips and nothing else: the start level is reached, nothing is
/// paced, and the waits at the gate add up to well under a second.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_origin_that_never_refuses_is_opened_in_a_few_round_trips_and_never_paced() {
    let _one_at_a_time = one_at_a_time();
    let origin = TestOrigin::start(open_cdn(64 * MIB)).await.unwrap();
    let out = TempFile::new("open");
    let run = download(&origin, production(), &out).await;
    let b = &run.summary.boost;
    println!(
        "open cdn: {:.2} s, peak served {}, requests {}, pace waits {} ({:.3} s), paced {:?}",
        run.elapsed.as_secs_f64(),
        origin.stats().peak_concurrency(),
        origin.stats().total_requests.load(Ordering::Relaxed),
        b.pace_waits,
        b.pace_wait_total.as_secs_f64(),
        b.pace
    );
    assert!(run.exact);
    assert!(b.pace.is_empty(), "nothing refused, nothing paced");
    assert_eq!(b.rate_refusals + b.conn_refusals, 0);
    assert!(origin.stats().peak_concurrency() >= 8, "the start level was reached: peak {}", origin.stats().peak_concurrency());
    // Summed over the eight workers: a few round trips each.
    assert!(b.pace_wait_total < Duration::from_millis(2500), "the opening cost {:.3} s of waiting", b.pace_wait_total.as_secs_f64());
    // 64 MiB at 16 MiB/s is 4 s; one connection alone would take 43 s.
    assert!(run.elapsed < Duration::from_secs(8), "{:.2} s", run.elapsed.as_secs_f64());
}

/// **Two downloads from one paced origin share its pace.** The second joins
/// after the first was refused: it draws no burst refusal of its own, and the
/// origin is asked no faster than the pace by the two together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_downloads_from_one_paced_origin_share_its_pace() {
    let _one_at_a_time = one_at_a_time();
    let origin = Arc::new(TestOrigin::start(rate_limited(40 * MIB)).await.unwrap());
    let (out_a, out_b) = (TempFile::new("share-a"), TempFile::new("share-b"));
    let a = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out_a.0).unwrap(), production(), vec![iface()]).await.unwrap();
    let first = async { a.run(|_| {}).await };
    let second = async {
        let t0 = Instant::now();
        while refusals(&origin) == 0 {
            assert!(t0.elapsed() < Duration::from_secs(20), "the first download was never refused");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let b = DownloadSession::prepare(DownloadRequest::new(origin.url("/b.bin"), &out_b.0).unwrap(), production(), vec![iface()]).await.unwrap();
        b.run(|_| {}).await
    };
    let (ra, rb) = tokio::time::timeout(Duration::from_secs(120), async { tokio::join!(first, second) }).await.expect("both end");
    let (sa, sb) = (ra.expect("a completes"), rb.expect("b completes"));
    let gaps = served_gaps_after_first_refusal(&origin);
    println!(
        "shared: refusals {}, a rate/conn {}/{}, b rate/conn {}/{}, served gaps {:?}",
        refusals(&origin),
        sa.boost.rate_refusals,
        sa.boost.conn_refusals,
        sb.boost.rate_refusals,
        sb.boost.conn_refusals,
        gaps.iter().map(|d| d.as_millis()).collect::<Vec<_>>()
    );
    println!("shared: pace a {:?}, b {:?}; timeline {}", sa.boost.pace.get(&InterfaceId::new(LINK)), sb.boost.pace.get(&InterfaceId::new(LINK)), timeline(&origin));
    assert_eq!(std::fs::read(&out_a.0).unwrap(), origin.body().as_ref());
    assert_eq!(std::fs::read(&out_b.0).unwrap(), origin.body().as_ref());
    assert!(refusals(&origin) <= 3, "the second download burst into the limiter: {} refused", refusals(&origin));
    assert_eq!(sb.boost.conn_refusals, 0);
    let pace = sa.boost.pace.get(&InterfaceId::new(LINK)).or(sb.boost.pace.get(&InterfaceId::new(LINK))).copied().expect("paced");
    for g in &gaps {
        assert!(*g >= pace.interval.mul_f64(0.9), "the two together asked faster than the pace: {gaps:?}");
    }
}

/// **Pause and resume under a pace** (the B4 shape). Paused after the
/// limiter refused the opening, the resume finds the gate still paced for
/// the process, opens with the tokens the pause refilled, draws no refusal,
/// and the file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_download_resumes_under_the_same_pace_without_a_new_refusal() {
    let _one_at_a_time = one_at_a_time();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("voltget_core::net::pacing=debug,voltget_core::session=debug"))
        .with_test_writer()
        .try_init();
    let origin = TestOrigin::start(rate_limited(64 * MIB)).await.unwrap();
    let out = TempFile::new("resume");
    let s = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), production(), vec![iface()]).await.unwrap();
    let handle = s.handle();
    let kept = handle.clone();
    let pauser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(3000)).await;
        handle.cancel();
    });
    let first = s.run(|_| {}).await;
    pauser.await.unwrap();
    assert!(matches!(first, Err(voltget_core::Error::Cancelled)), "{first:?}");
    let refused_before = refusals(&origin);
    // What the app keeps at the pause for the resume's hint: the pace too.
    let learned = kept.learned().expect("a paused segmented download reports what it learned");
    assert!(learned.pace.contains_key(&InterfaceId::new(LINK)), "the pace is kept at the pause: {learned:?}");
    // The hold: long enough for the bucket (ours and the origin's) to refill.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let s = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), production(), vec![iface()]).await.unwrap();
    let restored = s.restored_bytes();
    assert!(restored > 0 && restored < 64 * MIB, "restored {restored}");
    let summary = s.run(|_| {}).await.expect("the resumed download completes");
    println!(
        "resume: restored {} MiB, refusals before {refused_before} after {}, resume rate/conn {}/{}, peak served {}, learned at pause {learned:?}",
        restored / MIB,
        refusals(&origin),
        summary.boost.rate_refusals,
        summary.boost.conn_refusals,
        origin.stats().peak_concurrency()
    );
    println!("resume timeline: {}", timeline(&origin));
    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "the resumed file is exact");
    assert!(refused_before >= 1, "the scenario needs the opening to be refused");
    assert_eq!(refusals(&origin), refused_before, "the resume drew a refusal of its own");
    assert_eq!(summary.boost.conn_refusals, 0);
}
