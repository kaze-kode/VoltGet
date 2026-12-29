// SPDX-License-Identifier: AGPL-3.0-only
//! The tail stall (RC2, fixed by F1-F3) and its wider cases (ENG-007): a
//! flow that collapses near the end of a download must not hold it. In a
//! binary of their own, run one at a time: each is timed against real
//! pacing, and beside other tests it would time the machine, not the engine.
//! Moved here from `continuous_streams.rs` unchanged, with three new cases:
//! two flows collapsing, a single link, and production's own 64 MiB tail
//! threshold on a 256 MiB file.

#[path = "reading/mod.rs"]
mod reading;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: usize = 1024 * 1024;

fn loopback_iface(if_index: u32, name: &str, ip: &str) -> Arc<NetInterface> {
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

fn one_iface() -> Vec<Arc<NetInterface>> {
    vec![loopback_iface(971, "OnlyLink", "127.0.0.1")]
}

fn aliases() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

/// The two-link cases need the loopback alias 127.0.0.2 (ENG-007). Without
/// it they would measure nothing, and a test that measured nothing must not
/// pass: it fails, and says why.
fn need_aliases() {
    assert!(aliases(), "needs the loopback alias 127.0.0.2 for its second link; nothing could be measured");
}

fn two_ifaces() -> Vec<Arc<NetInterface>> {
    vec![loopback_iface(972, "LinkA", "127.0.0.1"), loopback_iface(973, "LinkB", "127.0.0.2")]
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("voltget-tail-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&p));
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        // A download stopped before it finished keeps its manifest and
        // journal beside it: every cancelled run left them in TEMP.
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn streams() -> SessionConfig {
    SessionConfig {
        continuous_streams: true,
        telemetry_interval: Duration::from_millis(50),
        checkpoint_interval: Duration::from_millis(100),
        ..SessionConfig::default()
    }
}

/// The spans the origin served for range requests (not the 1-byte probe).
fn range_spans(origin: &TestOrigin) -> Vec<voltget_testserver::ServedSpan> {
    origin.stats().spans().into_iter().filter(|s| !(s.start == 0 && s.end <= 1)).collect()
}

/// How the end of a two-link download went when one flow collapsed near it.
struct TailRun {
    /// From the first progress report at 98 % or more to the end.
    last_two_percent: Duration,
    /// Disjoint stretches the origin served after the (re)start: the holes a
    /// resume had to fill, or 1 for a fresh download.
    holes: usize,
    collapsed: u64,
    /// The links the download had, and the collapses it was given.
    links: usize,
    collapses: usize,
    /// The spans served in the last 2 % (see `tail_run`).
    timeline: String,
    summary: voltget_core::session::DownloadSummary,
}

/// One tail scenario (ENG-007): the file, its links and their capacity, where
/// flows collapse (bytes before the end), and the tail threshold (`None`:
/// production's 64 MiB).
struct Tail {
    len: usize,
    links: Vec<Arc<NetInterface>>,
    bps_per_link: u64,
    collapses_before_end: Vec<u64>,
    tail_threshold: Option<u64>,
    resume: bool,
    /// The most connections one link may have (`None`: production's).
    per_link: Option<usize>,
}

/// RC2's tail stall: two links, and 300 KiB before the end of the file the
/// one response carrying that byte collapses to 10 kB/s while every other
/// flow carries on. `resume`: the download is first cut at about half,
/// after both links have fragmented what is left, and resumed.
fn rc2_tail(resume: bool) -> Tail {
    // Production rules, scaled as Volt Boost's own tests scale them: the
    // tail is the last 4 MiB, not 64.
    Tail { len: 24 * MIB, links: two_ifaces(), bps_per_link: 8_000_000, collapses_before_end: vec![300 * 1024], tail_threshold: Some(4 * MIB as u64), resume, per_link: None }
}

async fn tail_run(t: Tail, tag: &str) -> TailRun {
    // One tail scenario at a time: each is timed, and the 256 MiB one beside
    // another would time the machine, not the engine.
    static ONE_AT_A_TIME: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    let _alone = ONE_AT_A_TIME.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    let len = t.len;
    let body = Behaviour::pseudo_random(len);
    let mut b = Behaviour::serving(body.clone());
    b.link_capacity_by_source = t.links.iter().map(|l| (std::net::IpAddr::V4(l.ipv4[0]), t.bps_per_link)).collect();
    b.response_delay = Some(Duration::from_millis(30));
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new(tag);
    let threshold = t.tail_threshold;
    let per_link = t.per_link;
    let cfg = || {
        let mut c = streams();
        if let Some(at) = threshold {
            c.chunk_policy.tail_threshold = at;
        }
        if let Some(n) = per_link {
            c.limits.per_interface = n;
        }
        c
    };
    let links = t.links.clone();
    let resume = t.resume;
    if resume {
        let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
        let session = DownloadSession::prepare(req, cfg(), links.clone()).await.unwrap();
        let committed = Arc::new(AtomicU64::new(0));
        let seen = committed.clone();
        let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while committed.load(Ordering::Relaxed) < len as u64 / 2 {
            assert!(std::time::Instant::now() < until, "the first run never reached half");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        running.abort();
        let _ = running.await;
    }
    // The first as `collapse_at`, as RC2's stall was reproduced; any others
    // each collapse the first flow to reach them.
    let at = |before: u64| (len as u64 - before, 10_000);
    let first = t.collapses_before_end.first().map(|b| at(*b));
    let more: Vec<_> = t.collapses_before_end.iter().skip(1).map(|b| at(*b)).collect();
    origin.set(move |b| {
        b.collapse_at = first;
        b.more_collapses = more.clone();
    });
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg(), links.clone()).await.unwrap();
    let restored = session.restored_bytes();
    assert_eq!(restored > 0, resume, "restored {restored}");
    let started = std::time::Instant::now();
    let at_98: Arc<std::sync::Mutex<Option<std::time::Instant>>> = Arc::default();
    let mark = at_98.clone();
    let summary = session
        .run(move |s| {
            if s.committed_bytes * 100 >= len as u64 * 98 {
                mark.lock().unwrap().get_or_insert_with(std::time::Instant::now);
            }
        })
        .await
        .unwrap();
    let done = std::time::Instant::now();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref(), "exact file");
    let mut spans: Vec<(u64, u64)> = range_spans(&origin)
        .into_iter()
        .filter(|s| s.requested.is_some_and(|t| t >= started))
        .map(|s| (s.start, s.end))
        .collect();
    spans.sort();
    let mut holes = 0;
    let mut reach = None;
    for (s, e) in spans {
        if reach.is_none_or(|r| s > r) {
            holes += 1;
        }
        reach = Some(reach.map_or(e, |r: u64| r.max(e)));
    }
    let at_98 = at_98.lock().unwrap().expect("progress reached 98 %");
    // Where the last 2 % went: every span still being served at 98 %, its
    // link, its stretch in KiB before the end, and when it was asked for,
    // began and ended, in ms from 98 % (negative: before).
    let ms = |t: Option<std::time::Instant>| {
        t.map_or("-".to_string(), |t| match t.checked_duration_since(at_98) {
            Some(d) => d.as_millis().to_string(),
            None => format!("-{}", at_98.duration_since(t).as_millis()),
        })
    };
    let mut late: Vec<_> = range_spans(&origin)
        .into_iter()
        .filter(|s| s.requested.is_some_and(|t| t >= started) && s.last_byte.is_none_or(|l| l >= at_98))
        .collect();
    late.sort_by_key(|s| s.requested);
    let timeline = late
        .iter()
        .map(|s| {
            let link = match s.source { std::net::IpAddr::V4(ip) => ip.octets()[3], _ => 0 };
            let kib = |at: u64| (len as u64 - at) / 1024;
            format!("{link}:{}-{} asked {} first {} last {}", kib(s.start), kib(s.end), ms(s.requested), ms(s.first_byte), ms(s.last_byte))
        })
        .collect::<Vec<_>>()
        .join("; ");
    TailRun {
        timeline: format!("{timeline}; done {}", ms(Some(done))),
        last_two_percent: done.saturating_duration_since(at_98).saturating_sub(reading::at_publish(&summary)),
        holes,
        collapsed: origin.stats().collapsed_responses.load(Ordering::Relaxed),
        links: t.links.len(),
        collapses: t.collapses_before_end.len(),
        summary,
    }
}

/// What the last 2 % of a download with a collapsed flow may take. Taken
/// from the collapsed flow, what it keeps on the wire (16 KiB) takes 1.6 s
/// at its 10 kB/s, and it is found within a rate window or two: typically
/// 1.6-2 s. A stall is another order: RC1, and RC2 at 075f796 before F1-F3,
/// held these 9-31 s (`p3-engine/eng007-before/`).
const TYPICAL: Duration = Duration::from_millis(2500);
const STALL: Duration = Duration::from_secs(4);

/// Run a tail scenario and judge it as a measurement, not one sample
/// (ENG-007). One run is a sample of a busy machine: the gated engine
/// (a44dc8c) passed 83 of 90 single runs at 2.5 s here, and no run of it or
/// of this head took over 3.5 s in 180 (`p3-engine/tail-ab/`). So a run
/// within `TYPICAL` passes; any run past `STALL` fails at once, as a stall;
/// in between, more runs (`ATTEMPTS` at most), and their median must be
/// within `TYPICAL`, every one within `STALL`.
///
/// Nine, not five: a slow run is the engine's, not only the machine's. A
/// straggler released while its rate window still holds the bytes from
/// before its collapse keeps a wire priced at that rate (26-33 KiB, not the
/// 16 KiB a 10 kB/s flow has), trickles it, and what is left, under two
/// wires, was not cut again. One fragmented resume in eleven after c12 (16 of
/// 180 alone, up to 3.57 s; a44dc8c 5 of 90), and slow runs come together
/// under load: five failed one on 2.71, 1.91, 1.97, 3.36, 3.26 s. Since c13
/// a takeover takes what lies past the present wire once that much pays for
/// its own request (`ChunkLedger::reclaim_economical`). At one in
/// eleven, five fail a sound run once in about 260, nine once in about 3300;
/// a tail slow every time (each wire floored at 32 KiB, about 3.3 s) fails
/// either way, on five runs. `TYPICAL` and `STALL` are as they were.
async fn judged(what: &str, tag: &str, scenario: impl Fn() -> Tail, check: impl Fn(&TailRun)) {
    const ATTEMPTS: usize = 9;
    let mut times = Vec::new();
    for attempt in 0..ATTEMPTS {
        let run = tail_run(scenario(), &format!("{tag}-{attempt}")).await;
        let p = &run.summary.boost.transfer.placements;
        println!(
            "{what}: 98 % -> done {:?}, holes {}, collapsed {}, released {} ({} B), reclaimed {} ({} B)\n  tail: {}",
            run.last_two_percent, run.holes, run.collapsed, p.released, p.released_bytes, p.reclaimed, p.reclaimed_bytes, run.timeline
        );
        assert_eq!(run.collapsed, run.collapses as u64, "{what}: every collapse happened");
        assert_eq!(run.summary.per_interface_bytes.values().filter(|b| **b > 0).count(), run.links, "{what}: every link carried bytes");
        check(&run);
        let took = run.last_two_percent;
        assert!(took <= STALL, "{what}: the last 2 % took {took:?}, a stall; {p:?}");
        times.push(took);
        // Settled: the first run within it, or most of the nine (the median)
        // either way.
        let most = ATTEMPTS / 2 + 1;
        let within = times.iter().filter(|t| **t <= TYPICAL).count();
        if (times.len() == 1 && within == 1) || within >= most || times.len() - within >= most {
            break;
        }
    }
    times.sort();
    let median = times[times.len() / 2];
    assert!(median <= TYPICAL, "{what}: the last 2 % took {times:?}, median {median:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flow_collapsing_at_the_end_of_a_fresh_download_does_not_hold_it() {
    need_aliases();
    judged("fresh", "tail-fresh", || rc2_tail(false), |_| {}).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flow_collapsing_at_the_end_of_a_fragmented_resume_does_not_hold_it() {
    need_aliases();
    judged("resume", "tail-resume", || rc2_tail(true), |run| {
        assert!(run.holes >= 2, "the resume had a fragmented remainder to fill: {} holes", run.holes);
    })
    .await;
}

/// ENG-007: two flows collapse near the end, each holding work the other
/// links could finish, and neither holds the download.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_flows_collapsing_near_the_end_do_not_hold_it() {
    need_aliases();
    judged("two collapses", "tail-two-collapses", || Tail { collapses_before_end: vec![300 * 1024, 1536 * 1024], ..rc2_tail(false) }, |_| {}).await;
}

/// ENG-007: one link only. Its other flows on the same link take the
/// collapsed flow's work; there is no second link to lean on. Since c13 a
/// request on the only link is not released for its rate (its future would
/// come back to its own worker): the link's idle workers take it over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flow_collapsing_at_the_end_of_a_single_link_download_does_not_hold_it() {
    judged("one link", "tail-one-link", || Tail { links: one_iface(), bps_per_link: 16_000_000, ..rc2_tail(false) }, |_| {}).await;
}

/// 81: the only link's last request collapses. Once the tail has shed the
/// link to one connection, only its first worker is admitted to work, and
/// W2-F13 admitted another only to replace a request with no progress. When
/// the request that collapsed (to 10 kB/s) was the first worker's own, the
/// others stayed parked and it trickled to the end: 30 s at `rc2_tail`'s
/// 300 KiB (3 single-link runs in 40, `81-reliability-hardening`). Here, on
/// two workers, the first worker's request (the probe's, the first half of
/// the file) collapses 100 KiB before its end as the second worker
/// finishes the other half: the old engine waited the 10 s every time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_only_link_s_last_request_collapsing_does_not_hold_it() {
    for attempt in 0..4 {
        let scenario = Tail {
            links: one_iface(),
            bps_per_link: 16_000_000,
            collapses_before_end: vec![12 * MIB as u64 + 100 * 1024],
            per_link: Some(2),
            ..rc2_tail(false)
        };
        let run = tail_run(scenario, &format!("tail-last-request-{attempt}")).await;
        let p = &run.summary.boost.transfer.placements;
        println!(
            "last request {attempt}: 98 % -> done {:?}, took over {}, reclaimed {}\n  tail: {}",
            run.last_two_percent, p.took_over, p.reclaimed, run.timeline
        );
        assert_eq!(run.collapsed, 1, "the collapse happened");
        assert!(run.last_two_percent <= STALL, "the last 2 % took {:?}, a stall; {p:?}", run.last_two_percent);
    }
}

/// RC3: the same on a download too short for Volt Boost to judge a level
/// before its tail. The takeover's room was bounded by the highest level
/// *proven*, which is 0 until one is judged: on such a download no worker was
/// ever let in, and the collapsed request trickled to the end (10 s here).
/// The longer case above met it only when its first level was judged late.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_short_download_s_collapsed_last_request_does_not_hold_it() {
    for attempt in 0..3 {
        let scenario = Tail {
            len: 12 * MIB,
            links: one_iface(),
            bps_per_link: 16_000_000,
            collapses_before_end: vec![6 * MIB as u64 + 100 * 1024],
            per_link: Some(2),
            ..rc2_tail(false)
        };
        let run = tail_run(scenario, &format!("tail-short-{attempt}")).await;
        let p = &run.summary.boost.transfer.placements;
        println!(
            "short, last request {attempt}: 98 % -> done {:?}, took over {}, reclaimed {}\n  tail: {}",
            run.last_two_percent, p.took_over, p.reclaimed, run.timeline
        );
        assert_eq!(run.collapsed, 1, "the collapse happened");
        assert!(run.last_two_percent <= STALL, "the last 2 % took {:?}, a stall; {p:?}", run.last_two_percent);
    }
}

/// ENG-007: production's own 64 MiB tail threshold, unscaled, on a file
/// four times its size.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_collapse_under_the_production_tail_threshold_does_not_hold_a_256_mib_download() {
    need_aliases();
    assert_eq!(SessionConfig::default().chunk_policy.tail_threshold, 64 * MIB as u64, "production's threshold, unscaled");
    judged(
        "256 MiB, 64 MiB tail",
        "tail-production",
        || Tail { len: 256 * MIB, bps_per_link: 24_000_000, tail_threshold: None, ..rc2_tail(false) },
        |_| {},
    )
    .await;
}
