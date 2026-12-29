// SPDX-License-Identifier: AGPL-3.0-only
//! What a crash costs.
//!
//! A crash of VoltGet alone is simulated by dropping a running session: its
//! workers are aborted and nothing more is recorded, while every write the
//! operating system already accepted stays in the file, exactly as when the
//! process is killed. (A crash of Windows cannot be simulated in a test; the
//! journal is ignored after one, which `resume::tests` covers with boot
//! stamps.)

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
#[cfg(feature = "test-session-hooks")]
use voltget_core::scheduler::boost::FlightRow;
use voltget_core::session::{DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

fn iface() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(981),
        ipv6_if_index: 981,
        name: "CrashLink".into(),
        description: "synthetic test adapter on 127.0.0.1".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })]
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-ck-{tag}-{}-{n}.bin", std::process::id())))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Production cadence (a durable checkpoint every 10 s, by time only), a
/// quicker supervisor tick so the numbers do not depend on where in a 400 ms
/// tick the crash falls, and two connections at 4 MB/s each: 8 MB/s.
fn cfg(journal: bool) -> SessionConfig {
    SessionConfig {
        telemetry_interval: Duration::from_millis(100),
        written_journal: journal,
        pin_connections: Some(2),
        ..SessionConfig::default()
    }
}

/// Run until `at` bytes are committed, then crash. Returns what the origin
/// had sent by then and what a new attempt restores.
async fn crash_at(origin: &TestOrigin, out: &TempFile, journal: bool, at: u64) -> (u64, u64) {
    crash_with(origin, out, cfg(journal), at, Duration::from_millis(30)).await
}

/// [`crash_at`] with a configuration of its own, crashing `late` after the
/// progress report that reached `at`.
async fn crash_with(origin: &TestOrigin, out: &TempFile, config: SessionConfig, at: u64, late: Duration) -> (u64, u64) {
    let journal = config.written_journal;
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, config, iface()).await.unwrap();
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = Instant::now() + Duration::from_secs(60);
    while committed.load(Ordering::Relaxed) < at {
        assert!(Instant::now() < until, "never reached {at}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Past the report, as a crash lands anywhere in a tick.
    tokio::time::sleep(late).await;
    running.abort();
    let _ = running.await;
    // What the origin had sent when the connections closed: every byte the
    // crashed process could have written, and a little in flight. Losses
    // are measured against this, so they are upper bounds.
    let until = Instant::now() + Duration::from_secs(10);
    while origin.stats().active_responses.load(Ordering::Relaxed) > 0 {
        assert!(Instant::now() < until, "the origin kept sending");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let reported: u64 = origin.stats().spans().iter().map(|s| s.end - s.start).sum();
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let again = DownloadSession::prepare(req, cfg(journal), iface()).await.unwrap();
    (reported, again.restored_bytes())
}

fn origin_body(len: usize) -> (Behaviour, bytes::Bytes) {
    let body = Behaviour::pseudo_random(len);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(4_000_000);
    (b, body)
}

/// A crash of VoltGet alone costs about a supervisor tick of progress, not
/// everything since the last `fsync`, and the resumed file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_of_voltget_alone_costs_about_a_tick_not_a_checkpoint() {
    let (b, body) = origin_body(24 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("journal");
    // 1 s in: the first durable checkpoint (at 10 s) has not happened yet,
    // so without the journal nothing but the start manifest is on record.
    let (reported, restored) = crash_at(&origin, &out, true, 8 * 1024 * 1024).await;
    let lost = reported.saturating_sub(restored);
    println!("journal: sent {reported}, restored {restored}, lost at most {lost}");
    assert!(lost <= 2 * 1024 * 1024, "lost {lost} of {reported} bytes to a crash");

    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg(true), iface()).await.unwrap();
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "the resumed file is exact");
    assert!(summary.checkpoints.journal > 0, "{:?}", summary.checkpoints);
    let store = ResumeStore::for_destination(&out.0);
    assert!(store.written_paths().iter().all(|p| !p.exists()), "nothing is left behind once it finishes");
}

/// With the journal off, the same crash falls back to the last `fsync`.
/// (What the journal changes; the bound above is what it guarantees.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_the_journal_a_crash_falls_back_to_the_last_checkpoint() {
    let (b, _) = origin_body(24 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("nojournal");
    let (reported, restored) = crash_at(&origin, &out, false, 8 * 1024 * 1024).await;
    println!("fsync only: sent {reported}, restored {restored}");
    assert!(restored < reported / 2, "restored {restored} of {reported} without a journal: the test no longer shows the gap");
}

/// The checkpoint steps one download's part file and manifest took, from
/// the session's test seams (RC2 issue 11 F2b), and the most syncs that
/// were ever asked for and not yet back at once.
#[cfg(feature = "test-session-hooks")]
fn steps(marker: &str) -> (Vec<(Instant, voltget_core::session::test_hooks::CheckpointEvent)>, usize) {
    use voltget_core::session::test_hooks::{checkpoint_events, CheckpointEvent};
    let events = checkpoint_events(marker);
    let (mut open, mut most) = (0usize, 0usize);
    for (_, e) in &events {
        match e {
            CheckpointEvent::SyncAsked => {
                open += 1;
                most = most.max(open);
            }
            CheckpointEvent::SyncDone => open = open.saturating_sub(1),
            CheckpointEvent::ManifestSaved => {}
        }
    }
    (events, most)
}

/// The marker naming one download's files to the seams: its file name.
#[cfg(feature = "test-session-hooks")]
fn marker(out: &TempFile) -> String {
    out.0.file_name().unwrap().to_string_lossy().into_owned()
}

/// RC2 issue 11: with the product's checkpoint (every 10 s, or sooner by
/// the flush budget, which before any sync is measured is the 1 GiB
/// probe), a fast download of more than the old 64 MiB byte trigger and
/// less than the probe asks for no durable sync while it transfers, before
/// the interval: only once it is done (and the new download's start
/// manifest's, before its first byte). The file is exact.
#[cfg(feature = "test-session-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fast_download_takes_no_checkpoint_before_the_interval() {
    use voltget_core::session::test_hooks::{hold_syncs, CheckpointEvent};
    const MIB: u64 = 1024 * 1024;
    let body = Behaviour::pseudo_random(96 * MIB as usize);
    let mut b = Behaviour::serving(body.clone());
    // 64 MB/s over the two connections: fast, and slow enough that several
    // reports come after the old trigger's 64 MiB.
    b.throttle_bps = Some(32_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("bytetrigger");
    let marker = marker(&out);
    // Recorded, not held.
    hold_syncs(&marker, Duration::ZERO);
    let config = cfg(true);
    let interval = config.checkpoint_interval;
    assert_eq!((interval, config.checkpoint_bytes), (Duration::from_secs(10), u64::MAX), "the product's checkpoint");
    let size = body.len() as u64;
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, config, iface()).await.unwrap();
    let reports = Arc::new(std::sync::Mutex::new(Vec::<(Instant, u64)>::new()));
    let seen = reports.clone();
    let started = Instant::now();
    let summary = session.run(move |s| seen.lock().unwrap().push((Instant::now(), s.committed_bytes))).await.expect("the download");
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "the file is exact");
    let reports = reports.lock().unwrap().clone();
    // The transfer: up to the last report of a partial file.
    let partial: Vec<_> = reports.iter().filter(|(_, c)| *c < size).copied().collect();
    let last_partial = partial.iter().map(|(t, _)| *t).max().expect("reports while it ran");
    let first_bytes = reports.iter().find(|(_, c)| *c > 0).map(|(t, _)| *t).expect("bytes arrived");
    let past_old_trigger = partial.iter().filter(|(_, c)| *c >= 64 * MIB).count();
    let (events, _) = steps(&marker);
    let early: Vec<Duration> = events
        .iter()
        .filter(|(t, e)| *e == CheckpointEvent::SyncAsked && *t > first_bytes && *t < last_partial && *t < started + interval)
        .map(|(t, _)| *t - started)
        .collect();
    println!(
        "{size} bytes in {:?}, transferring until {:?}, {past_old_trigger} reports past 64 MiB, syncs asked {:?}, {:?}",
        started.elapsed(),
        last_partial - started,
        events.iter().filter(|(_, e)| *e == CheckpointEvent::SyncAsked).map(|(t, _)| *t - started).collect::<Vec<_>>(),
        summary.checkpoints
    );
    // The old 64 MiB trigger would have asked for one before these reports.
    assert!(past_old_trigger >= 2, "only {past_old_trigger} reports past 64 MiB: the test no longer spans the old trigger");
    assert!(early.is_empty(), "syncs asked {early:?} into the transfer, before the {interval:?} interval");
}

/// RC2 issue 11 stop latency: one run of `a_slow_disk_checkpoints_by_its_flush_budget`
/// with the flush budget `budget`. Returns, for each periodic checkpoint
/// (neither the start manifest's nor the final one), the written bytes its
/// sync covered and those written when it returned, and the run's length.
#[cfg(feature = "test-session-hooks")]
async fn flush_budget_run(tag: &str, budget: Duration) -> (Vec<(u64, u64)>, Duration) {
    use voltget_core::session::test_hooks::{checkpoint_bytes, hold_syncs, CheckpointBytes, CheckpointEvent};
    const MIB: u64 = 1024 * 1024;
    let body = Behaviour::pseudo_random(64 * MIB as usize);
    let mut b = Behaviour::serving(body.clone());
    // 32 MB/s over the two connections.
    b.throttle_bps = Some(16_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new(tag);
    let marker = marker(&out);
    // Every sync takes a second, as on a slow disk: the start manifest's too.
    hold_syncs(&marker, Duration::from_millis(1000));
    let config = SessionConfig { checkpoint_flush_budget: budget, checkpoint_probe_bytes: 16 * MIB, ..cfg(true) };
    assert_eq!((config.checkpoint_interval, config.checkpoint_bytes), (Duration::from_secs(10), u64::MAX), "the product's interval");
    let size = body.len() as u64;
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, config, iface()).await.unwrap();
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(90), session.run(|_| {})).await.expect("the download ended").expect("the download");
    let took = started.elapsed();
    hold_syncs(&marker, Duration::ZERO);
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "the file is exact");
    // Each periodic sync's `Covered`, and the `Built` that follows it.
    let amounts = checkpoint_bytes(&marker);
    let covered: Vec<(u64, u64)> = amounts
        .iter()
        .enumerate()
        .filter_map(|(i, (_, b))| match b {
            CheckpointBytes::Covered(n) if *n > 0 && *n < size => amounts[i..].iter().find_map(|(_, b)| match b {
                CheckpointBytes::Built(w) => Some((*n, *w)),
                _ => None,
            }),
            _ => None,
        })
        .collect();
    let (events, most) = steps(&marker);
    assert_eq!(most, 1, "never two syncs asked at once: {events:?}");
    let asked: Vec<Duration> = events.iter().filter(|(_, e)| *e == CheckpointEvent::SyncAsked).map(|(t, _)| t.saturating_duration_since(started)).collect();
    println!("budget {budget:?}: {size} bytes in {took:?}, periodic syncs (covered, written when back) {covered:?}, syncs asked at {asked:?}");
    (covered, took)
}

/// RC2 issue 11 stop latency: on a disk whose syncs are slow (each held a
/// second, as a slow device's flush, on the disk writer's thread, so the
/// writes wait for it as they do for a real one), the flush budget brings
/// checkpoints forward of the 10 s interval: the first once the probe's
/// bytes (16 MiB here) are unsynced, then each once what is unsynced would
/// take the 1.5 s budget to flush at the cost the syncs before it measured,
/// about 25 MiB at a second per 16-odd MiB. Nothing much is written while a
/// sync runs, so the second checkpoint is spaced by the cost the first
/// measured, bounded both ways (RC2 issue 11 review). With the budget off
/// (e3dcbae), by time only: none before the interval. The file is exact
/// either way.
#[cfg(feature = "test-session-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_disk_checkpoints_by_its_flush_budget() {
    const MIB: u64 = 1024 * 1024;
    let (covered, took) = flush_budget_run("budget", Duration::from_millis(1500)).await;
    assert!(took < Duration::from_secs(10), "the run took {took:?}: the interval, not the budget, could have asked");
    assert!(covered.len() >= 2, "periodic checkpoints by the budget: {covered:?}");
    // The probe's: 16 MiB unsynced, seen at a 100 ms tick (3.2 MB at 32 MB/s).
    let (first, back) = covered[0];
    assert!((16 * MIB..24 * MIB).contains(&first), "the first checkpoint covered {} MiB, not the probe's 16", first / MIB);
    // The writes waited for the held sync: what was written by its end is
    // what was queued for the disk when it began, a few MiB at most.
    assert!(back < first + 8 * MIB, "{} MiB written while the sync was held: the writes did not wait for it", (back - first) / MIB);
    // Due once flushing what is unsynced would take the budget at a
    // second (a little more: the sync itself) over `first`: at least
    // 5/4 of `first` more (a sync of up to 1.2 s), at most 3/2 of it more
    // than was written when the first returned, seen within a tick or two
    // (8 MiB).
    let next = covered[1].0;
    assert!(next >= first + first * 5 / 4, "the second checkpoint covered {} MiB, before the cost made one due: {covered:?}", next / MIB);
    assert!(next <= back + first * 3 / 2 + 8 * MIB, "the second checkpoint covered {} MiB, later than the cost made one due: {covered:?}", next / MIB);
    // Then by the measured cost: about 25 MiB more each, never less than a
    // sample (8 MiB), never near the whole rest of the file.
    for w in covered.windows(2) {
        let more = w[1].0 - w[0].0;
        assert!((8 * MIB..40 * MIB).contains(&more), "a checkpoint covered {} MiB more than the one before: {covered:?}", more / MIB);
    }

    let (covered, took) = flush_budget_run("nobudget", Duration::ZERO).await;
    assert!(took < Duration::from_secs(10), "the run took {took:?}");
    assert!(covered.is_empty(), "with the budget off a checkpoint was asked before the interval: {covered:?}");
}

/// RC2 issue 11 F2b: a durable checkpoint's sync, held a whole second as a
/// slow disk holds it, no longer stops the supervisor's ticks. Progress is
/// reported on its cadence all through it (the committed bytes do not move
/// while the writer is held, which is honest), checkpoints due meanwhile are
/// left for later, never a second sync asked beside the first, and the file
/// is exact. With the written journal off or on (the product's), and Volt
/// Boost held at two connections or climbing from two. Returns the held
/// syncs (asked, back), when the loop's first sync was asked for (the new
/// download's start manifest, taken before the loop, is not one), and the
/// summary.
#[cfg(feature = "test-session-hooks")]
async fn ticks_through_held_syncs(tag: &str, len: usize, journal: bool, pinned: bool) -> (Vec<(Instant, Instant)>, Instant, DownloadSummary) {
    use voltget_core::session::test_hooks::{hold_syncs, CheckpointEvent};
    let (b, body) = origin_body(len);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new(tag);
    let marker = marker(&out);
    let hold = Duration::from_millis(1000);
    // Recorded from the start, held from the loop's first report: the start
    // manifest's sync is not one of those looked at, and held like them it
    // kept back a second of writes, which the writer then made in the first
    // window (4.9 MB, 103). On a slow machine that window was the disk's
    // indeed, before any of the loop's syncs.
    hold_syncs(&marker, Duration::ZERO);
    let mut config = SessionConfig {
        // Several windows before the loop's first sync, also when a tick is
        // late: at 300 ms a busy machine left none to look at (103).
        checkpoint_interval: Duration::from_millis(600),
        pin_connections: if pinned { Some(2) } else { None },
        ..cfg(journal)
    };
    if !pinned {
        // Below where it would start for this size, so the climb has steps
        // left to judge while the syncs are held.
        config.start_hints.insert(InterfaceId::new(981), 2);
    }
    let interval = config.telemetry_interval;
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, config, iface()).await.unwrap();
    let ticks = Arc::new(std::sync::Mutex::new(Vec::<(Instant, u64)>::new()));
    let seen = ticks.clone();
    let held = marker.clone();
    let summary = tokio::time::timeout(
        Duration::from_secs(90),
        session.run(move |s| {
            let mut t = seen.lock().unwrap();
            if t.is_empty() {
                hold_syncs(&held, hold);
            }
            t.push((Instant::now(), s.committed_bytes));
        }),
    )
    .await
    .expect("the download ended")
    .expect("the download");
    hold_syncs(&marker, Duration::ZERO);
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "the file is exact");

    let ticks = ticks.lock().unwrap().clone();
    let (events, most) = steps(&marker);
    assert_eq!(most, 1, "never two syncs asked at once: {events:?}");
    // The loop's first sync: the first asked after the start manifest was
    // published (F2b/F3 review: the start manifest's own sync comes before
    // every tick, so a check against it could never fail).
    let start_manifest = events.iter().find(|(_, e)| *e == CheckpointEvent::ManifestSaved).map(|(t, _)| *t).expect("the start manifest");
    let first_sync = events
        .iter()
        .find(|(t, e)| *e == CheckpointEvent::SyncAsked && *t > start_manifest)
        .map(|(t, _)| *t)
        .expect("a sync was asked for in the loop");
    // The syncs held while the loop ran: asked after the first report and
    // back before the last.
    let (first, last) = (ticks.first().unwrap().0, ticks.last().unwrap().0);
    let mut held = Vec::new();
    let mut asked = None;
    for (t, e) in &events {
        match e {
            CheckpointEvent::SyncAsked => asked = Some(*t),
            CheckpointEvent::SyncDone => {
                if let Some(a) = asked.take().filter(|a| *a > first && *t < last) {
                    held.push((a, *t));
                }
            }
            CheckpointEvent::ManifestSaved => {}
        }
    }
    assert!(!held.is_empty(), "no checkpoint ran while the download did: {events:?}");
    for (a, d) in &held {
        assert!(*d - *a >= hold - Duration::from_millis(50), "a sync was not held: {:?}", *d - *a);
        let during = ticks.iter().filter(|(t, _)| t > a && t < d).count();
        assert!(during >= 4, "{during} progress reports in a {:?} sync", *d - *a);
    }
    // Reports on cadence throughout: never a gap of half a held sync. (A
    // checkpoint awaited in the loop left a gap of the whole hold.)
    let worst = ticks.windows(2).map(|w| w[1].0 - w[0].0).max().unwrap();
    println!("{tag}: {} reports, {} held syncs, worst gap {worst:?}, {:?}", ticks.len(), held.len(), summary.checkpoints);
    assert!(worst <= hold / 2, "progress stopped for {worst:?} (tick {interval:?})");
    assert!(summary.checkpoints.skipped > 0, "checkpoints fell due during a held sync: {:?}", summary.checkpoints);
    (held, first_sync, summary)
}

/// F3 at the session (F2b/F3 review): the controller's ticks mapped onto
/// the held syncs by time. A tick whose whole window, from the tick before
/// it, lies inside a held sync is disk-bound (the writer was held all of
/// it); no tick before the loop's first sync is, and there is at least one
/// window before it to check. Returns the disk-bound tick rows.
/// Mapped by each tick's own instant, the one its row's `at_ms` counts from
/// the first frame, so not rounded to a millisecond.
#[cfg(feature = "test-session-hooks")]
fn disk_bound_ticks(held: &[(Instant, Instant)], first_sync: Instant, summary: &DownloadSummary) -> Vec<FlightRow> {
    use voltget_core::scheduler::boost::FlightEvent;
    // The writer reaches a held sync once the writes queued before it are
    // done: a little after it is asked for.
    let margin = Duration::from_millis(20);
    let mut bound = Vec::new();
    let mut inside = 0usize;
    let mut before = 0usize;
    for (link, trace) in &summary.boost.flight {
        let rows = trace.rows();
        let ticks: Vec<(Instant, FlightRow)> = trace
            .frames
            .iter()
            .zip(rows)
            .filter_map(|(f, r)| match f.event {
                FlightEvent::Tick(s) => {
                    assert_eq!(r.disk_bound, s.disk_bound, "the row says what the tick was told");
                    Some((s.now, r))
                }
                _ => None,
            })
            .collect();
        assert!(!ticks.is_empty(), "link {link:?} recorded no tick");
        for w in ticks.windows(2) {
            let ((prev, _), (now, row)) = (w[0], w[1]);
            if held.iter().any(|(a, d)| prev >= *a + margin && now <= *d) {
                inside += 1;
                assert!(row.disk_bound, "link {link:?}: a window inside a held sync was not disk-bound: {row:?}");
            }
        }
        if !trace.truncated {
            // A tick with a window (one before it) that ends before the
            // loop's first sync was asked for.
            for w in ticks.windows(2) {
                let (now, row) = w[1];
                if now < first_sync {
                    before += 1;
                    assert!(!row.disk_bound, "link {link:?}: disk-bound before any sync: {row:?}");
                }
            }
        }
        bound.extend(ticks.iter().filter(|(_, r)| r.disk_bound).map(|(_, r)| *r));
    }
    println!("{inside} tick windows inside held syncs, {before} before the first, {} disk-bound ticks", bound.len());
    assert!(inside > 0, "no tick window lay inside a held sync: {held:?}");
    assert!(before > 0, "no tick window lay before the loop's first sync: the check above showed nothing");
    bound
}

/// What Volt Boost would have judged on the disk-bound ticks without F3's
/// gate (F3 review): each link's recorded inputs fed to a fresh controller
/// with every tick's `disk_bound` cleared (`FlightTrace::replay`). The
/// judging decisions, a probe up or a verdict of no gain or of loss, it
/// takes on ticks the run marked disk-bound: what the gate was there to
/// stop. Each trace is first checked to replay exactly as recorded, so the
/// difference is the gate's alone.
#[cfg(feature = "test-session-hooks")]
fn judged_without_the_gate(summary: &DownloadSummary) -> Vec<(FlightRow, voltget_core::scheduler::boost::Decision)> {
    use voltget_core::scheduler::boost::{ChangeReason, Decision, FlightEvent};
    let mut judged = Vec::new();
    for (link, trace) in &summary.boost.flight {
        assert!(trace.replays_identically(), "link {link:?}: the trace does not replay as recorded (truncated: {})", trace.truncated);
        let mut blind = trace.clone();
        for f in &mut blind.frames {
            if let FlightEvent::Tick(s) = &mut f.event {
                s.disk_bound = false;
            }
        }
        for ((f, d), row) in trace.frames.iter().zip(blind.replay()).zip(trace.rows()) {
            let FlightEvent::Tick(s) = f.event else { continue };
            if s.disk_bound && matches!(d, Decision::Change { reason: ChangeReason::Probe | ChangeReason::NoGain | ChangeReason::Loss, .. }) {
                judged.push((row, d));
            }
        }
    }
    judged
}

#[cfg(feature = "test-session-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkpoint_in_flight_does_not_stop_the_ticks() {
    let (held, first, summary) = ticks_through_held_syncs("inflight", 8 * 1024 * 1024, false, true).await;
    disk_bound_ticks(&held, first, &summary);
}

/// The same with the written journal on, as the product runs.
#[cfg(feature = "test-session-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkpoint_in_flight_does_not_stop_the_ticks_with_the_journal() {
    let (held, first, summary) = ticks_through_held_syncs("inflight-j", 8 * 1024 * 1024, true, true).await;
    disk_bound_ticks(&held, first, &summary);
}

/// F3 with Volt Boost climbing from two: a window a held sync filled is
/// disk-bound, and the controller judges nothing in it, no probe up and no
/// verdict of no gain or of loss. What may still change the level there is
/// not a judgement: a saturated write queue's shed, the disk's own answer
/// (f38e109), and the tail's. And the same inputs without the gate are
/// judged on those ticks (F3 review: the run must give the controller a
/// judgement to wrongly make, or it shows nothing).
#[cfg(feature = "test-session-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disk_bound_window_is_not_judged_by_a_climbing_boost() {
    use voltget_core::scheduler::boost::ChangeReason;
    // Long enough that more than one judgement falls due while syncs are
    // held (24 MiB gave one).
    let (held, first, summary) = ticks_through_held_syncs("inflight-auto", 48 * 1024 * 1024, true, false).await;
    let bound = disk_bound_ticks(&held, first, &summary);
    assert!(!bound.is_empty(), "no disk-bound tick while syncs were held: {held:?}");
    let changes: Vec<_> = bound.iter().filter(|r| r.reason.is_some()).collect();
    println!("{} disk-bound ticks, changes on them: {changes:?}; {} changes in all", bound.len(), summary.boost.connection_changes);
    for r in changes {
        assert!(
            matches!(r.reason, Some(ChangeReason::DiskPressure | ChangeReason::LittleRemaining)),
            "a disk-bound window was judged: {r:?}"
        );
        assert!(r.to < r.from, "a disk-bound window raised the level: {r:?}");
    }
    let blind = judged_without_the_gate(&summary);
    println!("without the gate, judged on {} disk-bound ticks: {:?}", blind.len(), blind.iter().map(|(r, d)| (r.at_ms, *d)).collect::<Vec<_>>());
    assert!(!blind.is_empty(), "nothing was due to be judged on a disk-bound tick: the run does not show the gate");
}

/// RC2 issue 11 F2b: a Pause while a checkpoint's sync is held waits for
/// it, then saves its own: every manifest is published after the sync that
/// covers it, the last one published is the final checkpoint's (never
/// overwritten by the earlier one ending late), nothing is recorded after
/// the run returned, and what the manifest names is on disk, exactly. And
/// d529d63 on this path (F2b review): each manifest names no more than the
/// bytes written when its own sync was asked for, though writes queued
/// behind the held sync land and are committed before its manifest's set
/// is built (the checkpoint waits a little after each held sync returns,
/// so that they are, and the run shows it).
#[cfg(feature = "test-session-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_during_a_checkpoint_waits_for_it() {
    use voltget_core::session::test_hooks::{checkpoint_bytes, hold_syncs, linger_after_syncs, CheckpointBytes, CheckpointEvent};
    let (b, body) = origin_body(24 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("pausesync");
    let marker = marker(&out);
    let hold = Duration::from_millis(1500);
    let config = SessionConfig { checkpoint_interval: Duration::from_millis(300), ..cfg(false) };
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, config, iface()).await.unwrap();
    let handle = session.handle();
    // Its steps recorded from the start, none held yet.
    hold_syncs(&marker, Duration::ZERO);
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    // Under way before the syncs are held: the start manifest is not the
    // checkpoint this is about.
    let until = Instant::now() + Duration::from_secs(60);
    while committed.load(Ordering::Relaxed) < 2 * 1024 * 1024 {
        assert!(Instant::now() < until, "the download never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let hold_at = Instant::now();
    linger_after_syncs(&marker, Duration::from_millis(150));
    hold_syncs(&marker, hold);
    // A checkpoint's sync asked after the hold, so held.
    let asked = loop {
        assert!(Instant::now() < until, "no checkpoint was asked for");
        let (events, _) = steps(&marker);
        if let Some((t, _)) = events.iter().find(|(t, e)| *e == CheckpointEvent::SyncAsked && *t > hold_at) {
            break *t;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let at_pause = committed.load(Ordering::Relaxed);
    let paused = Instant::now();
    handle.cancel();
    let result = running.await.unwrap();
    let returned = Instant::now();
    assert!(matches!(result, Err(voltget_core::Error::Cancelled)), "the paused run ended {result:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    hold_syncs(&marker, Duration::ZERO);
    linger_after_syncs(&marker, Duration::ZERO);

    let (all, most) = steps(&marker);
    assert_eq!(most, 1, "never two syncs asked at once: {all:?}");
    assert!(all.iter().all(|(t, _)| *t <= returned), "recorded after the run returned: {all:?}");
    let events: Vec<_> = all.into_iter().skip_while(|(t, _)| *t < asked).collect();
    println!("asked {:?} before the pause, returned {:?} after it: {events:?}", paused - asked, returned - paused);
    // The held one's sync, its manifest, then the final checkpoint's sync
    // and manifest, in that order. (What the paused run records after it,
    // a sync of everything and the paused download's manifest, follows as
    // it always did.) Every manifest comes right after the sync that
    // covers it, and the last step is a manifest.
    let kinds: Vec<CheckpointEvent> = events.iter().map(|(_, e)| *e).collect();
    use CheckpointEvent::*;
    assert!(kinds.len() >= 6, "{events:?}");
    assert_eq!(kinds[..6], [SyncAsked, SyncDone, ManifestSaved, SyncAsked, SyncDone, ManifestSaved], "{events:?}");
    assert!(kinds.windows(2).all(|w| w[1] != ManifestSaved || w[0] == SyncDone), "{events:?}");
    assert_eq!(kinds.last(), Some(&ManifestSaved), "{events:?}");
    assert!(events[1].0 - events[0].0 >= hold - Duration::from_millis(50), "the first sync was held");
    assert!(events[1].0 > paused && returned > events[1].0, "the pause waited for the held sync");

    // Each manifest published from the held one on names no more than its
    // sync covered: the written bytes taken as that sync was asked for (the
    // last `Covered` before it), though the set it was built from was taken
    // later (the last `Built` before it). The held one first.
    let amounts = checkpoint_bytes(&marker);
    let last_before = |i: usize, pick: fn(&CheckpointBytes) -> Option<u64>| amounts[..i].iter().rev().find_map(|(_, b)| pick(b));
    let mut pairs = Vec::new();
    for (i, (t, b)) in amounts.iter().enumerate() {
        let CheckpointBytes::Published(named) = *b else { continue };
        if *t < asked {
            continue;
        }
        let covered = last_before(i, |b| match b {
            CheckpointBytes::Covered(c) => Some(*c),
            _ => None,
        })
        .expect("a manifest after a sync");
        let built = last_before(i, |b| match b {
            CheckpointBytes::Built(w) => Some(*w),
            _ => None,
        })
        .expect("a manifest built after its sync");
        assert!(named <= covered, "a manifest names {named} bytes, its sync covered {covered} (written when built: {built}): {amounts:?}");
        pairs.push((named, covered, built));
    }
    assert!(pairs.len() >= 2, "the held and the final checkpoints' manifests: {amounts:?}");
    let (held_named, held_covered, held_built) = pairs[0];
    println!("the held checkpoint named {held_named} of the {held_covered} its sync covered, {held_built} written when its set was built: {pairs:?}");
    // Written behind the held sync and committed after it returned, before
    // its manifest's set was built: the bytes that manifest had to leave
    // out. Without them the check above shows nothing (F2b review).
    assert!(held_built > held_covered, "nothing was committed between the held sync's return and its manifest, so the test shows nothing: {pairs:?}");

    // What the manifest names is on disk, as the origin served it, and it
    // is all the run had committed when paused.
    let manifest = ResumeStore::for_destination(&out.0).load().await.unwrap().expect("a manifest");
    assert!(manifest.bytes_committed >= at_pause, "the manifest names {} of the {at_pause} committed at the pause", manifest.bytes_committed);
    let part = std::fs::read(voltget_core::partial::part_path(&out.0)).unwrap();
    for r in manifest.committed.iter() {
        let (s, e) = (r.start as usize, r.end as usize);
        assert!(part[s..e] == body[s..e], "bytes {s}..{e} named by the manifest are not the origin's");
    }
    // And the paused download resumes from it to the exact file.
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let again = DownloadSession::prepare(req, cfg(false), iface()).await.unwrap();
    assert_eq!(again.restored_bytes(), manifest.bytes_committed);
    again.run(|_| {}).await.expect("the resumed download");
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "the resumed file is exact");
}

/// F2b review: two versions of the file found while a checkpoint's sync is
/// held (as a boundary witness finds them). What that sync covers is no
/// version's for certain: the checkpoint publishes nothing when its sync
/// returns, and the only manifests after it are the rollback's, which
/// names no byte.
#[cfg(feature = "test-session-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_versions_seen_during_a_held_sync_publish_nothing() {
    use voltget_core::session::test_hooks::{checkpoint_bytes, hold_syncs, witness_two_versions, CheckpointBytes, CheckpointEvent};
    let (b, _) = origin_body(24 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("twoversions");
    let marker = marker(&out);
    let hold = Duration::from_millis(1500);
    let config = SessionConfig { checkpoint_interval: Duration::from_millis(300), ..cfg(true) };
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, config, iface()).await.unwrap();
    hold_syncs(&marker, Duration::ZERO);
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = Instant::now() + Duration::from_secs(60);
    while committed.load(Ordering::Relaxed) < 2 * 1024 * 1024 {
        assert!(Instant::now() < until, "the download never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let hold_at = Instant::now();
    hold_syncs(&marker, hold);
    let asked = loop {
        assert!(Instant::now() < until, "no checkpoint was asked for");
        let (events, _) = steps(&marker);
        if let Some((t, _)) = events.iter().find(|(t, e)| *e == CheckpointEvent::SyncAsked && *t > hold_at) {
            break *t;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let witnessed = Instant::now();
    witness_two_versions(&marker);
    let result = tokio::time::timeout(Duration::from_secs(60), running).await.expect("the run ended").unwrap();
    let returned = Instant::now();
    hold_syncs(&marker, Duration::ZERO);
    assert!(matches!(result, Err(voltget_core::Error::InconsistentSource(_))), "the run ended {result:?}");

    let (events, _) = steps(&marker);
    let done = events.iter().find(|(t, e)| *e == CheckpointEvent::SyncDone && *t > asked).map(|(t, _)| *t).expect("the held sync returned");
    assert!(done - asked >= hold - Duration::from_millis(50), "the sync was held: {:?}", done - asked);
    assert!(done > witnessed, "the two versions were seen while the sync was held");
    let after: Vec<u64> = checkpoint_bytes(&marker)
        .iter()
        .filter(|(t, _)| *t > asked && *t <= returned)
        .filter_map(|(_, b)| match b {
            CheckpointBytes::Published(n) => Some(*n),
            _ => None,
        })
        .collect();
    println!("held {:?}, seen {:?} into it; manifests after it name {after:?}", done - asked, witnessed - asked);
    assert!(!after.is_empty(), "the rollback was published");
    assert!(after.iter().all(|n| *n == 0), "a manifest named bytes after two versions were seen: {after:?}");
    let manifest = ResumeStore::for_destination(&out.0).load().await.unwrap().expect("the rollback");
    assert_eq!((manifest.bytes_committed, manifest.inconsistent_restarts), (0, 1), "the rollback is what is on record");
}

/// F2b review: VoltGet crashes while a checkpoint's sync is held, the run
/// dropped mid-hold as a process kill drops it, its checkpoint never
/// published. A new attempt restores at least what the last manifest and
/// the written journal named, and finishes the file exactly. Journal on
/// (the product) and off.
#[cfg(feature = "test-session-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_during_a_held_sync_resumes_from_what_was_recorded() {
    use voltget_core::resume::BootStamp;
    use voltget_core::session::test_hooks::{hold_syncs, CheckpointEvent};
    for journal in [true, false] {
        let (b, body) = origin_body(12 * 1024 * 1024);
        let origin = TestOrigin::start(b).await.unwrap();
        let out = TempFile::new(if journal { "crashheld-j" } else { "crashheld" });
        let marker = marker(&out);
        let hold = Duration::from_millis(1000);
        let config = SessionConfig { checkpoint_interval: Duration::from_millis(300), ..cfg(journal) };
        let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
        let session = DownloadSession::prepare(req, config, iface()).await.unwrap();
        hold_syncs(&marker, Duration::ZERO);
        let running = tokio::spawn(session.run(|_| {}));
        let store = ResumeStore::for_destination(&out.0);
        // A checkpoint with bytes in it is on record before the hold.
        let until = Instant::now() + Duration::from_secs(60);
        while store.load().await.ok().flatten().map_or(0, |m| m.bytes_committed) == 0 {
            assert!(Instant::now() < until, "no checkpoint was published");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let hold_at = Instant::now();
        hold_syncs(&marker, hold);
        let asked = loop {
            assert!(Instant::now() < until, "no checkpoint was asked for");
            let (events, _) = steps(&marker);
            if let Some((t, _)) = events.iter().find(|(t, e)| *e == CheckpointEvent::SyncAsked && *t > hold_at) {
                break *t;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        running.abort();
        let _ = running.await;
        // The writer's thread sleeps out the hold, syncs, and lets the file
        // go; the crashed run records nothing more.
        tokio::time::sleep(hold).await;
        let until = Instant::now() + Duration::from_secs(10);
        while origin.stats().active_responses.load(Ordering::Relaxed) > 0 {
            assert!(Instant::now() < until, "the origin kept sending");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (events, _) = steps(&marker);
        hold_syncs(&marker, Duration::ZERO);
        assert!(
            !events.iter().any(|(t, e)| *e == CheckpointEvent::ManifestSaved && *t > asked),
            "the held checkpoint published after the crash: {events:?}"
        );
        let manifest = store.load().await.unwrap().map_or(0, |m| m.bytes_committed);
        let named = store.load_with_written(BootStamp::current()).await.unwrap().map_or(0, |m| m.bytes_committed);
        let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
        let again = DownloadSession::prepare(req, cfg(journal), iface()).await.unwrap();
        let restored = again.restored_bytes();
        println!("journal {journal}: the manifest names {manifest}, with the journal {named}, restored {restored}");
        assert!(manifest > 0, "the checkpoint before the hold is on record");
        assert!(named >= manifest, "the journal only adds");
        assert!(restored >= named, "restored {restored} of the {named} on record (manifest {manifest})");
        again.run(|_| {}).await.expect("the resumed download");
        assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "the resumed file is exact (journal {journal})");
    }
}

/// RC2 issue 11 stop latency: a cancel whose files the caller deletes next
/// (`SessionHandle::cancel_discard`) makes nothing durable once it lands: no
/// sync asked, no manifest published, and the part file let go unsynced,
/// at once deletable. A plain cancel, which is a Pause, still ends with its
/// final checkpoint (a sync, then the manifest, the last step) and lets go
/// of the file synced, and the paused download resumes to the exact file.
#[cfg(feature = "test-session-hooks")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_that_discards_takes_no_final_checkpoint() {
    use voltget_core::session::test_hooks::{closes, hold_syncs, CheckpointEvent};
    for discard in [true, false] {
        let (b, body) = origin_body(24 * 1024 * 1024);
        let origin = TestOrigin::start(b).await.unwrap();
        let out = TempFile::new(if discard { "discard" } else { "keep" });
        let marker = marker(&out);
        // Recorded, not held.
        hold_syncs(&marker, Duration::ZERO);
        let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
        let session = DownloadSession::prepare(req, cfg(true), iface()).await.unwrap();
        let handle = session.handle();
        let committed = Arc::new(AtomicU64::new(0));
        let seen = committed.clone();
        let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
        let until = Instant::now() + Duration::from_secs(60);
        while committed.load(Ordering::Relaxed) < 4 * 1024 * 1024 {
            assert!(Instant::now() < until, "the download never got going");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let at_stop = committed.load(Ordering::Relaxed);
        let stopped = Instant::now();
        if discard {
            handle.cancel_discard();
        } else {
            handle.cancel();
        }
        let result = tokio::time::timeout(Duration::from_secs(30), running).await.expect("the run ended").unwrap();
        assert!(matches!(result, Err(voltget_core::Error::Cancelled)), "the run ended {result:?}");
        let (events, _) = steps(&marker);
        let before = events.iter().filter(|(t, e)| *t < stopped && *e == CheckpointEvent::SyncAsked).count();
        let after: Vec<CheckpointEvent> = events.iter().filter(|(t, _)| *t >= stopped).map(|(_, e)| *e).collect();
        let closed = closes(&marker);
        println!("discard {discard}: {at_stop} bytes at the stop; {before} syncs before it; after it {after:?}; let go {closed:?}");
        // The new download's start manifest was synced before the stop: the
        // seams see this download's syncs.
        assert!(before >= 1, "no sync was recorded before the stop: {events:?}");
        let part = voltget_core::partial::part_path(&out.0);
        if discard {
            assert!(after.is_empty(), "the discarding cancel made something durable: {after:?}");
            assert_eq!(closed, vec![false], "the part file is let go once, unsynced");
            std::fs::remove_file(&part).expect("the part file is let go: it can be deleted");
        } else {
            use CheckpointEvent::*;
            assert!(after.contains(&SyncAsked), "the Pause took no final sync: {after:?}");
            assert_eq!(after.last(), Some(&ManifestSaved), "the Pause's last step is its manifest: {after:?}");
            assert_eq!(closed.last(), Some(&true), "the paused part file is let go synced: {closed:?}");
            let manifest = ResumeStore::for_destination(&out.0).load().await.unwrap().expect("a manifest");
            assert!(manifest.bytes_committed >= at_stop, "the final checkpoint names {} of the {at_stop} committed at the stop", manifest.bytes_committed);
            let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
            let again = DownloadSession::prepare(req, cfg(true), iface()).await.unwrap();
            assert!(again.restored_bytes() >= manifest.bytes_committed);
            again.run(|_| {}).await.expect("the resumed download");
            assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "the resumed file is exact");
        }
    }
}

/// The table in `PARTIAL-FILES.md`: loss at three crash points, journal on
/// and off, and what recording cost over a whole download.
///
/// ```text
/// cargo test -p voltget-core --test checkpoints -- --ignored --nocapture --test-threads=1
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark: run with --ignored --nocapture --test-threads=1"]
async fn crash_loss_benchmark() {
    let len = 48 * 1024 * 1024;
    println!("| Crash at | Journal | Sent before the crash | Restored | Lost (at most) |");
    println!("|---|---|---|---|---|");
    for fraction in [0.25f64, 0.5, 0.75] {
        for journal in [false, true] {
            let (b, _) = origin_body(len);
            let origin = TestOrigin::start(b).await.unwrap();
            let out = TempFile::new("bench");
            let at = (len as f64 * fraction) as u64;
            let (reported, restored) = crash_at(&origin, &out, journal, at).await;
            let lost = reported.saturating_sub(restored);
            println!(
                "| {:.0} % | {} | {:.1} MiB | {:.1} MiB | {:.2} MiB |",
                fraction * 100.0,
                if journal { "on" } else { "off" },
                reported as f64 / 1048576.0,
                restored as f64 / 1048576.0,
                lost as f64 / 1048576.0
            );
        }
    }
    // Production timings (a 400 ms supervisor tick, the journal every
    // 100 ms), crashing 300 ms after a progress report: what the journal
    // cannot know is what arrived since its last save.
    for fraction in [0.25f64, 0.5, 0.75] {
        let (b, _) = origin_body(len);
        let origin = TestOrigin::start(b).await.unwrap();
        let out = TempFile::new("bench-prod");
        let at = (len as f64 * fraction) as u64;
        let prod = SessionConfig { written_journal: true, pin_connections: Some(2), ..SessionConfig::default() };
        let (reported, restored) = crash_with(&origin, &out, prod, at, Duration::from_millis(300)).await;
        let lost = reported.saturating_sub(restored);
        println!(
            "| {:.0} % | on, production timings, crash 300 ms after a report | {:.1} MiB | {:.1} MiB | {:.2} MiB |",
            fraction * 100.0,
            reported as f64 / 1048576.0,
            restored as f64 / 1048576.0,
            lost as f64 / 1048576.0
        );
    }
    println!();
    println!("| Journal | Time (s) | Durable checkpoints | Journal saves | Recording time (ms) | CPU (s) |");
    println!("|---|---|---|---|---|---|");
    for journal in [false, true] {
        let (b, _) = origin_body(len);
        let origin = TestOrigin::start(b).await.unwrap();
        let out = TempFile::new("cost");
        let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
        let session = DownloadSession::prepare(req, cfg(journal), iface()).await.unwrap();
        let cpu = process_cpu();
        let started = Instant::now();
        let s = session.run(|_| {}).await.unwrap();
        println!(
            "| {} | {:.1} | {} | {} | {:.1} | {:.2} |",
            if journal { "on" } else { "off" },
            started.elapsed().as_secs_f64(),
            s.checkpoints.durable,
            s.checkpoints.journal,
            s.checkpoints.busy_micros as f64 / 1000.0,
            process_cpu() - cpu
        );
    }
}

/// CPU time of this process, seconds (Windows); 0 elsewhere.
fn process_cpu() -> f64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
        // SAFETY: the pseudo-handle is always valid; the out-pointers are live.
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) as f64 / 1e7;
        t(k) + t(u)
    }
    #[cfg(not(windows))]
    {
        0.0
    }
}

/// What a checkpoint's sync costs the download it runs in, on this machine's
/// disk (103): one large file at a steady 60 MB/s, the start of write-back
/// left to the kernel and asked for by the writer, in turn. Prints; asserts
/// only that the file is exact. `VOLTGET_WRITEBACK_MIB` (600),
/// `VOLTGET_WRITEBACK_DIR` (the temporary folder): point it at a slow disk.
#[cfg(all(target_os = "linux", feature = "test-session-hooks"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, several minutes"]
async fn what_a_checkpoint_costs_with_write_back_started_early() {
    use voltget_core::session::test_hooks::leave_writeback_to_the_kernel;
    let mib: usize = std::env::var("VOLTGET_WRITEBACK_MIB").ok().and_then(|v| v.parse().ok()).unwrap_or(600);
    let rate: u64 = std::env::var("VOLTGET_WRITEBACK_BPS").ok().and_then(|v| v.parse().ok()).unwrap_or(60_000_000);
    let body = Behaviour::pseudo_random(mib * 1024 * 1024);
    for round in 0..3 {
        for kernel in [true, false] {
            leave_writeback_to_the_kernel(kernel);
            let mut b = Behaviour::serving(body.clone());
            b.throttle_bps = Some(rate / 4);
            let origin = TestOrigin::start(b).await.unwrap();
            let mut out = TempFile::new(if kernel { "wbk" } else { "wbe" });
            if let Ok(d) = std::env::var("VOLTGET_WRITEBACK_DIR") {
                out.0 = PathBuf::from(d).join(out.0.file_name().unwrap());
            }
            let config = SessionConfig { pin_connections: Some(4), ..SessionConfig::default() };
            let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
            let session = DownloadSession::prepare(req, config, iface()).await.unwrap();
            let seen = Arc::new(std::sync::Mutex::new(Vec::<(Instant, u64)>::new()));
            let s2 = seen.clone();
            let started = Instant::now();
            let s = session.run(move |p| s2.lock().unwrap().push((Instant::now(), p.committed_bytes))).await.unwrap();
            let took = started.elapsed();
            // The longest time in which nothing was written.
            let seen = seen.lock().unwrap().clone();
            let (mut still, mut since) = (Duration::ZERO, seen[0]);
            for r in &seen {
                if r.1 > since.1 {
                    since = *r;
                }
                still = still.max(r.0 - since.0);
            }
            println!(
                "round {round} {}: {:.2} s, {} syncs {:.0} ms in all, longest write {:.0} ms, longest standstill {:.0} ms, checkpoints {:?}",
                if kernel { "kernel" } else { "early " },
                took.as_secs_f64(),
                s.disk.syncs,
                s.disk.sync_micros as f64 / 1000.0,
                s.disk.run_worst_write_micros as f64 / 1000.0,
                still.as_secs_f64() * 1000.0,
                s.checkpoints
            );
            assert!(std::fs::read(&out.0).unwrap() == body.as_ref(), "the file is exact");
        }
    }
}

/// Round 107: a phone restarted VoltGet while it shut down, and after the boot only the first run's manifest was
/// there. Here: a first run crashes; a second run resumes it (the journal applied), writes into its gaps and crashes;
/// its records are then lost (the first run's manifest and backup put back, the journal gone, as after a reboot) while
/// its bytes stay in the part file without a record. The third run must finish with the origin's bytes exactly, and
/// what it restores must be the origin's too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_run_whose_records_are_lost_leaves_the_file_exact() {
    for (i, (first, more)) in [(4u64 << 20, 2u64 << 20), (8 << 20, 1 << 20), (12 << 20, 3 << 20)].into_iter().enumerate() {
        let (b, body) = origin_body(24 * 1024 * 1024);
        let origin = TestOrigin::start(b).await.unwrap();
        let out = TempFile::new(&format!("lost{i}"));
        let store = ResumeStore::for_destination(&out.0);
        crash_at(&origin, &out, true, first).await;
        let kept: Vec<(PathBuf, Vec<u8>)> = [store.manifest_path(), store.backup_path()]
            .iter()
            .filter_map(|p| std::fs::read(p).ok().map(|b| (p.to_path_buf(), b)))
            .collect();
        assert!(!kept.is_empty(), "case {i}: the first run left no manifest");
        crash_at(&origin, &out, true, first + more).await;
        for p in store.written_paths() {
            let _ = std::fs::remove_file(p);
        }
        for (p, b) in &kept {
            std::fs::write(p, b).unwrap();
        }
        // What the third run will trust must already be the origin's.
        let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
        let session = DownloadSession::prepare(req, cfg(true), iface()).await.unwrap();
        let restored = session.restored_bytes();
        let manifest = store.load().await.unwrap().expect("a manifest");
        let part = std::fs::read(voltget_core::partial::part_path(&out.0)).unwrap();
        for r in manifest.committed.iter() {
            let (s, e) = (r.start as usize, r.end as usize);
            assert!(part[s..e] == body[s..e], "case {i}: restored bytes {s}..{e} are not the origin's");
        }
        let summary = session.run(|_| {}).await.unwrap();
        let file = std::fs::read(&out.0).unwrap();
        let wrong = file.iter().zip(body.iter()).filter(|(a, b)| a != b).count();
        println!("case {i}: first {first}, second to {}, restored {restored}, {wrong} bytes wrong, {:?}", first + more, summary.checkpoints);
        assert_eq!(wrong, 0, "case {i}: the finished file is not the origin's");
        assert_eq!(file.len(), body.len());
    }
}
