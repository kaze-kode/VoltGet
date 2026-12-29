// SPDX-License-Identifier: AGPL-3.0-only
//! Continuous streams (Stage 1) through a real session against the test
//! origin: requests end exactly and go straight on over one reused
//! connection, parked workers wake on events rather than polls, and the
//! behaviours the production loop guarantees (byte-exact files, resume,
//! cancellation, a silent link, two links sharing one ledger) still hold.

use std::collections::{BTreeMap, BTreeSet};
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

fn two_ifaces() -> Vec<Arc<NetInterface>> {
    vec![loopback_iface(972, "LinkA", "127.0.0.1"), loopback_iface(973, "LinkB", "127.0.0.2")]
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("voltget-streams-{tag}-{}", std::process::id()));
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

/// One connection on one link asks once for the whole file (c12: one
/// request per connection, and the probe's request is the first worker's),
/// reads it to its end, and the origin serves each byte once. Before c12 the
/// same connection went straight on from one horizon-sized request to the
/// next; a download on two or more links still does.
#[tokio::test]
async fn one_connection_asks_once_for_the_whole_file_and_reads_it_to_its_end() {
    let body = Behaviour::pseudo_random(24 * MIB);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let out = TempFile::new("straight-on");
    let mut cfg = streams();
    cfg.pin_connections = Some(1);

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, one_iface()).await.unwrap();
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());

    let t = &summary.boost.transfer;
    assert!(t.continuous_streams);
    assert_eq!(t.range_requests, 1, "{t:?}");
    // It ended exactly where it asked to: the end of the file.
    assert_eq!(t.exact_ends, 1, "{t:?}");
    assert_eq!(t.sockets_used, 1, "{t:?}");
    // And the origin saw it too: one TCP connection carried every byte, once.
    let spans = range_spans(&origin);
    let conns: BTreeSet<u64> = spans.iter().map(|s| s.conn).collect();
    assert_eq!(conns.len(), 1, "range requests arrived on {} connections", conns.len());
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), 1, "one request in all");
    let served: u64 = spans.iter().map(|s| s.end - s.start).sum();
    assert_eq!(served, body.len() as u64, "no byte sent twice");
    assert_eq!(summary.boost.wire.received_bytes, summary.boost.wire.useful_bytes);
}

#[tokio::test]
async fn the_production_loop_is_unchanged_and_reports_the_same_diagnostics() {
    let body = Behaviour::pseudo_random(8 * MIB);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let out = TempFile::new("base-diag");
    let cfg = SessionConfig { continuous_streams: false, pin_connections: Some(2), ..streams() };
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, one_iface()).await.unwrap();
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    let t = &summary.boost.transfer;
    assert!(!t.continuous_streams);
    assert_eq!(t.placements.continued + t.placements.took_over + t.placements.midpoint + t.placements.gap_start, 0);
    assert!(t.placements.earliest_free >= 1);
    assert_eq!(t.event_wakes + t.fallback_wakes, 0, "the production loop polls, as before");
    assert_eq!(t.range_requests, range_spans(&origin).len() as u64);
}

#[tokio::test]
async fn parked_workers_wake_on_events_and_never_spin() {
    // Two connections pinned out of many slots: the rest stay parked for
    // the whole download.
    let body = Behaviour::pseudo_random(32 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(12_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("parked");
    let mut cfg = streams();
    cfg.pin_connections = Some(2);
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, one_iface()).await.unwrap();
    let started = std::time::Instant::now();
    let summary = session.run(|_| {}).await.unwrap();
    let elapsed = started.elapsed().as_secs_f64();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());

    let t = &summary.boost.transfer;
    let parked = 32 - 2;
    // Admission is published at the first tick: every parked worker is woken
    // by that event, not found by a poll.
    assert!(t.event_wakes >= parked, "{} event wakes for {parked} parked workers", t.event_wakes);
    // No poll: at most about one fallback per parked worker per second
    // (the production loop polled ten times a second).
    let bound = (parked as f64 * (elapsed + 2.0)) as u64;
    assert!(
        t.event_wakes + t.fallback_wakes <= bound + parked,
        "{} wakes in {elapsed:.1} s for {parked} parked workers",
        t.event_wakes + t.fallback_wakes
    );
}

/// What one interrupted and resumed download sent after resuming.
struct Resumed {
    /// Bytes the origin sent, and the bytes that were missing.
    sent: u64,
    missing: u64,
    /// Bytes whose ownership moved while the response that had asked for
    /// them was still open: tails split off, futures released, requests taken
    /// over. As the engine itself counted them.
    moved: u64,
    spans: Vec<(u64, u64)>,
    /// Bytes asked for again to compare a range's start (B-42).
    compared: u64,
}

/// Interrupt a download a third of the way, resume it, and report what the
/// origin sent after resuming against what was missing.
async fn resume_once(stream: bool, tag: &str) -> Resumed {
    let body = Behaviour::pseudo_random(16 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(3_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new(tag);
    // Two connections, pinned, in both modes. A Volt Boost level change
    // stands a response down for a reason that is not an ownership move, and
    // the level is not what this test is about (Stage 7 resumes at a learned
    // level; `volt_boost` tests the controller).
    let cfg = || SessionConfig { continuous_streams: stream, pin_connections: Some(2), ..streams() };
    {
        let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
        let session = DownloadSession::prepare(req, cfg(), one_iface()).await.unwrap();
        let committed = Arc::new(AtomicU64::new(0));
        let seen = committed.clone();
        let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while committed.load(Ordering::Relaxed) < body.len() as u64 / 3 {
            assert!(std::time::Instant::now() < until, "the first run never reached a third");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        running.abort();
        let _ = running.await;
    }
    // From before the resume's preparation: its probe's request is its first
    // worker's (c12), from the first byte it is missing.
    let resumed_at = std::time::Instant::now();
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg(), one_iface()).await.unwrap();
    let restored = session.restored_bytes();
    let kept = session.restored_ranges();
    assert!(restored > 0 && restored < body.len() as u64, "restored {restored}");
    origin.set(|b| b.throttle_bps = None);
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref(), "resumed file must be exact");
    let spans: Vec<(u64, u64)> = range_spans(&origin)
        .into_iter()
        .filter(|s| s.requested.is_some_and(|t| t >= resumed_at))
        .map(|s| (s.start, s.end))
        .collect();
    // The 16 KiB before each boundary the resume went on from, each once
    // (B-28's witness of the bytes kept there), are the only kept bytes a
    // resume asks for again; everything below is about the rest.
    let (spans, resumed_from) = voltget_testserver::without_resume_witnesses(&spans, &kept, body.len() as u64).unwrap_or_else(|e| panic!("{tag}: {e}"));
    let p = &summary.boost.transfer.placements;
    // Compared at the starts of its other ranges (B-42), by its own count:
    // what it compared in all, less the windows taken out above.
    let compared = (summary.integrity.witness_bytes + summary.integrity.seam_check_bytes)
        .checked_sub(resumed_from as u64 * voltget_core::session::WITNESS_BYTES)
        .unwrap_or_else(|| panic!("{tag}: {resumed_from} windows asked for, not all compared: {:?}", summary.integrity));
    Resumed {
        compared,
        sent: spans.iter().map(|(a, b)| b - a).sum(),
        missing: body.len() as u64 - restored,
        moved: p.took_over_bytes + p.reclaimed_bytes + p.released_bytes + p.prefix_released_bytes,
        spans,
    }
}

#[tokio::test]
async fn a_stream_download_resumes_exactly_without_refetching() {
    let s = resume_once(true, "resume-s").await;
    let b = resume_once(false, "resume-b").await;
    println!(
        "stream: sent {} for {} missing, {} moved; base: sent {} for {} missing, {} moved",
        s.sent, s.missing, s.moved, b.sent, b.missing, b.moved
    );
    let (missing_s, spans_s) = (s.missing, s.spans.clone());
    // Nothing restored is asked for again: the bytes requested after resuming
    // are exactly the bytes that were missing. Requests are only ever placed
    // in bytes not written, so this holds however the tails below split, and
    // it is exact, not bounded.
    let mut v = spans_s.clone();
    v.sort();
    let mut union = 0u64;
    let mut cur: Option<(u64, u64)> = None;
    for (a, b) in v {
        match cur {
            Some((s, e)) if a <= e => cur = Some((s, e.max(b))),
            Some((s, e)) => {
                union += e - s;
                cur = Some((a, b));
            }
            None => cur = Some((a, b)),
        }
    }
    union += cur.map(|(s, e)| e - s).unwrap_or(0);
    assert_eq!(union, missing_s, "the resumed download asked for bytes it already had");
    // The wire may still carry some missing bytes twice, with every byte on
    // disk exact. When the tail of a live request is split off (or its future
    // released, or the request taken over), the ledger moves those bytes to
    // their new owner at once, but the first response is still open: the
    // origin goes on sending past the seam until its worker reads the frame
    // that crosses it and walks away. The ledger refuses that worker the
    // bytes, so they are only ever written once.
    //
    // How many bytes that is varies from run to run and with machine load:
    // how often the two connections' tails are split, and how big each split
    // is, depends on which finishes first and how much the other still owes
    // then; how much of a cut response the origin had already sent depends
    // on how far it ran ahead of its reader (on an unthrottled loopback,
    // usually all of it). Comparing two single runs was noise, and once failed
    // on it (stream 560 KB against base 539 KB).
    //
    // What does not vary is where it can come from: a byte asked for twice is
    // a byte whose ownership moved while the response that had asked for it
    // was open, and the engine counts every such byte. A byte that never
    // changed owner is asked for once and sent at most once. So the margin is
    // the engine's own record of what changed hands, in the same run: exact
    // geometry, not a tolerance (here it is usually met with equality).
    // The one other reason is the bytes a range's start is compared on
    // (B-42), which the engine counts too.
    for (mode, r) in [("streams", &s), ("the production loop", &b)] {
        let extra = r.sent.saturating_sub(r.missing);
        assert!(extra <= r.moved + r.compared, "{mode} sent {extra} bytes twice, but only {} changed hands and {} were compared", r.moved, r.compared);
    }
}

#[tokio::test]
async fn dropping_a_stream_download_stops_its_workers_and_connections() {
    let body = Behaviour::pseudo_random(16 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(1_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("dropped");
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, streams(), one_iface()).await.unwrap();
    let handle = session.handle();
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = std::time::Instant::now() + Duration::from_secs(20);
    while committed.load(Ordering::Relaxed) < 512 * 1024 {
        assert!(std::time::Instant::now() < until, "the download never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    running.abort();
    let _ = running.await;
    // Parked workers wait on events: dropping must still end every one.
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while handle.live_workers() > 0 {
        assert!(std::time::Instant::now() < until, "{} workers outlived their session", handle.live_workers());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let until = std::time::Instant::now() + Duration::from_secs(3);
    while handle.open_connections() > 0 && std::time::Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(handle.open_connections(), 0, "a connection outlived its session");
}

#[tokio::test]
async fn cancelling_a_stream_download_returns_promptly() {
    let body = Behaviour::pseudo_random(16 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(1_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("cancel");
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, streams(), one_iface()).await.unwrap();
    let handle = session.handle();
    let running = tokio::spawn(session.run(|_| {}));
    tokio::time::sleep(Duration::from_millis(800)).await;
    let asked = std::time::Instant::now();
    handle.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), running).await;
    assert!(result.is_ok(), "cancel did not return within 5 s");
    assert!(asked.elapsed() < Duration::from_secs(3), "cancel took {:?}", asked.elapsed());
}

#[tokio::test]
async fn a_silent_link_never_carries_bytes_and_does_not_hold_up_the_other() {
    if !aliases() {
        eprintln!("skipping: needs 127.0.0.2");
        return;
    }
    let body = Behaviour::pseudo_random(12 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.hold_sources = vec!["127.0.0.2".parse().unwrap()];
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("silent");
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, streams(), two_ifaces()).await.unwrap();
    let started = std::time::Instant::now();
    let summary = tokio::time::timeout(Duration::from_secs(30), session.run(|_| {})).await.expect("finished").unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    let silent = InterfaceId::new(973);
    assert_eq!(summary.per_interface_bytes.get(&silent).copied().unwrap_or(0), 0, "the silent link carried bytes");
    assert!(started.elapsed() < Duration::from_secs(15), "took {:?}", started.elapsed());
}

/// A link that answers nothing is benched by the run of requests it gives
/// back unanswered: they count against it, and it stops being given work.
/// A request given back used to count for nothing, so a silent adapter kept
/// taking parts of the file for seconds at a time, all download long.
#[tokio::test]
async fn a_link_that_answers_nothing_stops_being_given_work() {
    if !aliases() {
        eprintln!("skipping: needs 127.0.0.2");
        return;
    }
    // 1 MiB/s a connection, 128 MiB: long enough for rounds of given-back
    // requests. A silent lease is taken back whole only when the delivering
    // link has no free work left; at 64 MiB the download (4.7 s) left room
    // for one or two, and one in three runs saw a single failure (c11 and
    // c12 alike). At 128 MiB (5.6 s) the silent link failed 5 or 6 times in
    // every one of six runs (66-…/tests/itg-benched-size.log).
    let body = Behaviour::pseudo_random(128 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.hold_sources = vec!["127.0.0.2".parse().unwrap()];
    b.throttle_bps = Some(MIB as u64);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("benched");
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, streams(), two_ifaces()).await.unwrap();
    // The silent link's most errors seen, and whether it was ever left with
    // no work to take after counting some.
    let errors = Arc::new(AtomicU64::new(0));
    let idle = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (seen_errors, seen_idle) = (errors.clone(), idle.clone());
    let summary = tokio::time::timeout(
        Duration::from_secs(60),
        session.run(move |p| {
            if let Some(l) = p.links.iter().find(|l| l.interface_id == 973) {
                seen_errors.fetch_max(l.errors, Ordering::Relaxed);
                if l.errors > 0 && l.target_connections == 0 {
                    seen_idle.store(true, Ordering::Relaxed);
                }
            }
        }),
    )
    .await
    .expect("finished")
    .unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    assert_eq!(summary.per_interface_bytes.get(&InterfaceId::new(973)).copied().unwrap_or(0), 0);
    eprintln!(
        "MEASURE benched errors={} idle={} elapsed={:.2}s released={} untouched={} ranged={}",
        errors.load(Ordering::Relaxed),
        idle.load(Ordering::Relaxed),
        summary.elapsed.as_secs_f64(),
        summary.boost.transfer.placements.released,
        summary.boost.transfer.placements.released_untouched,
        summary.boost.transfer.range_requests
    );
    assert!(errors.load(Ordering::Relaxed) >= 2, "its unanswered requests did not count against it");
    assert!(idle.load(Ordering::Relaxed), "it was never left without work");
}

/// The adapter that answered the probe starts at the download's whole
/// starting level, as it would alone; the others share it until they
/// deliver. An even split halved a live adapter's start beside a silent one.
#[tokio::test]
async fn the_adapter_that_answered_starts_at_the_whole_starting_level() {
    if !aliases() {
        eprintln!("skipping: needs 127.0.0.2");
        return;
    }
    let body = Behaviour::pseudo_random(64 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.hold_sources = vec!["127.0.0.2".parse().unwrap()];
    b.throttle_bps = Some(4 * MIB as u64);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("start-split");
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, streams(), two_ifaces()).await.unwrap();
    // Each link's level in the first snapshot, before any level is judged.
    let first: Arc<std::sync::Mutex<Option<(usize, usize)>>> = Arc::default();
    let seen = first.clone();
    session
        .run(move |p| {
            let level = |id: u32| p.links.iter().find(|l| l.interface_id == id).map_or(0, |l| l.target_connections);
            seen.lock().unwrap().get_or_insert((level(972), level(973)));
        })
        .await
        .unwrap();
    let whole = voltget_core::scheduler::boost::initial_connections(64 * MIB as u64, 1);
    let shared = voltget_core::scheduler::boost::initial_connections(64 * MIB as u64, 2);
    assert!(whole > shared, "the file is large enough for the rule to show");
    assert_eq!(*first.lock().unwrap(), Some((whole, shared)), "answered link at the whole start, the other at its share");
}

#[tokio::test]
async fn work_owned_by_a_link_that_collapses_leaves_it_without_waiting_for_its_requests() {
    if !aliases() {
        eprintln!("skipping: needs 127.0.0.2");
        return;
    }
    // Two equal links. At 1.5 s one collapses to a 24th of its speed, for
    // what is in flight too. The requests it then owns hold several MiB:
    // at its new rate that is most of a minute. Given back, the other link
    // finishes them.
    let body = Behaviour::pseudo_random(48 * MIB);
    let mut b = Behaviour::serving(body.clone());
    let (fast, slow): (std::net::IpAddr, std::net::IpAddr) = ("127.0.0.2".parse().unwrap(), "127.0.0.1".parse().unwrap());
    b.link_capacity_by_source = vec![(slow, 6 * MIB as u64), (fast, 6 * MIB as u64)];
    b.live_link_capacity = true;
    b.response_delay = Some(Duration::from_millis(20));
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("collapse");
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, streams(), two_ifaces()).await.unwrap();
    let running = tokio::spawn(session.run(|_| {}));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    origin.set(move |b| b.link_capacity_by_source = vec![(slow, MIB as u64 / 4), (fast, 6 * MIB as u64)]);
    let changed = std::time::Instant::now();
    let summary = tokio::time::timeout(Duration::from_secs(90), running)
        .await
        .expect("the download finished")
        .unwrap()
        .unwrap();
    let took = changed.elapsed();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref(), "exact file");
    let p = &summary.boost.transfer.placements;
    assert!(p.released > 0 && p.released_bytes > 0, "the collapsed link's future was given back: {p:?}");
    // What was left at the change, about 30 MiB, at the healthy link's 6 MiB/s
    // is about 5 s. Waiting for the collapsed link's requests would be most
    // of a minute.
    assert!(took < Duration::from_secs(20), "took {took:?} after the collapse; {p:?}");
}

#[tokio::test]
async fn two_links_share_one_ledger_without_writing_a_byte_twice() {
    if !aliases() {
        eprintln!("skipping: needs 127.0.0.2");
        return;
    }
    let body = Behaviour::pseudo_random(24 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.link_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), 6_000_000), ("127.0.0.2".parse().unwrap(), 4_000_000)];
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("two-links");
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, streams(), two_ifaces()).await.unwrap();
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    let per: BTreeMap<_, _> = summary.per_interface_bytes.clone();
    assert!(per.values().all(|b| *b > 0), "both links carried bytes: {per:?}");
    assert_eq!(per.values().sum::<u64>(), body.len() as u64, "credit adds up to the file exactly");
    let w = &summary.boost.wire;
    // Useful-byte efficiency: what was read is what was kept, or compared at a
    // range's start (B-42: at most 16 KiB for each range past the file's
    // start), bar the few bytes a tail split may read past its seam.
    let compared = summary.integrity.witness_bytes;
    let ranges = range_spans(&origin).iter().filter(|s| s.start > 0).count() as u64;
    assert!(compared <= ranges * voltget_core::session::WITNESS_BYTES, "{compared} bytes compared at {ranges} range starts");
    println!("two links: useful {}, compared {compared} at {ranges} range starts, of {} received", w.useful_bytes, w.received_bytes);
    assert!(
        (w.useful_bytes + compared) as f64 / w.received_bytes.max(1) as f64 > 0.97,
        "useful {} and compared {compared} of {} received",
        w.useful_bytes,
        w.received_bytes
    );
}
