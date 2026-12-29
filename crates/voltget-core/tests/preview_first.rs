// SPDX-License-Identifier: AGPL-3.0-only
//! The start of the file first, while a preview waits for it
//! ([`SessionHandle::want_prefix`]), through a real session against the test
//! origin: the start arrives at the download's pace instead of one
//! connection's share of it, the file is exact, a download nobody previews is
//! untouched, and a download stopped while it was making room resumes without
//! asking for a byte it already had.
//!
//! The origin caps itself as a whole at 2 MiB/s, as a line would: there, a
//! 12 MiB file started at eight connections (Advanced E) fetches its first
//! MiB at an eighth of the line.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::session::{DownloadRequest, DownloadSession, DownloadSummary, SessionConfig, SessionHandle};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
/// What the app asks for: `voltget_app_api::preview::MIN_PREVIEW_BYTES`.
const PREVIEW: u64 = MIB;

/// The preview's size in the benchmark: `PF_PREVIEW_MIB` (default 1 MiB, the
/// app's own `MIN_PREVIEW_BYTES`).
fn preview_bytes() -> u64 {
    std::env::var("PF_PREVIEW_MIB").ok().and_then(|v| v.parse::<u64>().ok()).map_or(PREVIEW, |m| m * MIB)
}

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
    vec![iface(961, "Ethernet", "127.0.0.1")]
}

fn two_links() -> Vec<Arc<NetInterface>> {
    vec![iface(961, "Ethernet", "127.0.0.1"), iface(962, "Wi-Fi", "127.0.0.2")]
}

fn aliases() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

/// The download and everything a session leaves beside it.
struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("voltget-prefix-{tag}-{}-{}", std::process::id(), rand_tag()));
        let t = Self(p);
        t.clean();
        t
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn clean(&self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        self.clean();
    }
}

fn rand_tag() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

fn streams() -> SessionConfig {
    SessionConfig {
        continuous_streams: true,
        telemetry_interval: Duration::from_millis(50),
        checkpoint_interval: Duration::from_millis(100),
        ..SessionConfig::default()
    }
}

/// The origin as a line: the whole of it at `bps`, shared by every
/// connection.
fn line(len: usize, bps: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len));
    b.origin_capacity_bps = Some(bps);
    b
}

/// What one download did about its start.
struct Seen {
    summary: DownloadSummary,
    /// When the first `PREVIEW` bytes were written without a gap, from the
    /// start of the run, and how much of the file was written by then.
    start_at: Duration,
    written_then: u64,
    /// From the moment the preview was asked for, when it was.
    ready_after: Option<Duration>,
}

/// Run a download to the end, asking for the start `ask` after it begins
/// (`None`: never), watching when the start is written.
async fn run(origin: &TestOrigin, out: &TempFile, cfg: SessionConfig, links: Vec<Arc<NetInterface>>, ask: Option<Duration>) -> Seen {
    run_at(&origin.file_url(), out, cfg, links, ask, PREVIEW).await
}

/// [`run`] at `url` (the origin itself, or a relay in front of it), with a
/// preview of `preview` bytes.
async fn run_at(url: &str, out: &TempFile, cfg: SessionConfig, links: Vec<Arc<NetInterface>>, ask: Option<Duration>, preview: u64) -> Seen {
    let req = DownloadRequest::new(url, out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, links).await.unwrap();
    let handle = session.handle();
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let began = Instant::now();
    if ask == Some(Duration::ZERO) {
        handle.want_prefix(preview);
    }
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let watch = watch_start(handle.clone(), committed.clone(), began, ask, preview);
    let summary = running.await.unwrap().unwrap();
    let (start_at, written_then, ready_after) = watch.await.unwrap();
    assert_eq!(handle.written_prefix(), summary.total_bytes, "a finished download's start is all of it");
    Seen { summary, start_at, written_then, ready_after }
}

fn watch_start(
    handle: SessionHandle,
    committed: Arc<AtomicU64>,
    began: Instant,
    ask: Option<Duration>,
    preview: u64,
) -> tokio::task::JoinHandle<(Duration, u64, Option<Duration>)> {
    tokio::spawn(async move {
        let mut asked_at = (ask == Some(Duration::ZERO)).then_some(began);
        let deadline = began + Duration::from_secs(60);
        loop {
            if let (Some(after), None) = (ask, asked_at) {
                if began.elapsed() >= after {
                    handle.want_prefix(preview);
                    asked_at = Some(Instant::now());
                }
            }
            if handle.written_prefix() >= preview {
                return (began.elapsed(), committed.load(Ordering::Relaxed), asked_at.map(|t| t.elapsed()));
            }
            assert!(Instant::now() < deadline, "the start never arrived");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_start_comes_first_when_a_preview_waits_for_it() {
    let origin = TestOrigin::start(line(12 * MIB as usize, 2 * MIB)).await.unwrap();
    let out = TempFile::new("first");
    let seen = run(&origin, &out, streams(), one_link(), Some(Duration::ZERO)).await;
    assert_eq!(std::fs::read(out.path()).unwrap(), origin.body().as_ref(), "the file is exact");
    let t = &seen.summary.boost.transfer;
    println!("start written at {:?} with {} of {} bytes written; {:?}", seen.start_at, seen.written_then, seen.summary.total_bytes, t.placements);
    assert!(t.placements.prefix >= 2, "the start was shared among requests: {:?}", t.placements);
    // In bytes, not seconds, so a loaded machine cannot blur it: fetched at
    // the line's pace, the start is written long before most of the file.
    // At an eighth of it, the file is two thirds written by then.
    assert!(
        seen.written_then < seen.summary.total_bytes * 2 / 5,
        "the start was written only with {} of {} bytes written",
        seen.written_then,
        seen.summary.total_bytes
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_nobody_previews_is_placed_as_before() {
    let origin = TestOrigin::start(line(12 * MIB as usize, 4 * MIB)).await.unwrap();
    let out = TempFile::new("untouched");
    let seen = run(&origin, &out, streams(), one_link(), None).await;
    assert_eq!(std::fs::read(out.path()).unwrap(), origin.body().as_ref());
    let p = &seen.summary.boost.transfer.placements;
    assert_eq!((p.prefix, p.prefix_released, p.prefix_released_bytes), (0, 0, 0), "{p:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_preview_asked_mid_download_makes_room_without_moving_a_written_byte() {
    let origin = TestOrigin::start(line(12 * MIB as usize, 2 * MIB)).await.unwrap();
    let out = TempFile::new("mid");
    let seen = run(&origin, &out, streams(), one_link(), Some(Duration::from_millis(700))).await;
    assert_eq!(std::fs::read(out.path()).unwrap(), origin.body().as_ref(), "the file is exact");
    let t = &seen.summary.boost.transfer;
    println!("asked at 700 ms, start written {:?} later; {:?}", seen.ready_after, t.placements);
    assert!(t.placements.prefix_released >= 1, "requests past the start gave back their future: {:?}", t.placements);
    // Every byte the origin sent was either written once or is accounted
    // for as cut short: no byte of the file was written twice.
    let w = &seen.summary.boost.wire;
    assert_eq!(w.useful_bytes, seen.summary.total_bytes, "{w:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_stopped_while_making_room_resumes_exactly_without_refetching() {
    let origin = TestOrigin::start(line(12 * MIB as usize, 2 * MIB)).await.unwrap();
    let out = TempFile::new("resume");
    {
        let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
        let session = DownloadSession::prepare(req, streams(), one_link()).await.unwrap();
        let handle = session.handle();
        let committed = Arc::new(AtomicU64::new(0));
        let seen = committed.clone();
        let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
        let until = Instant::now() + Duration::from_secs(30);
        while committed.load(Ordering::Relaxed) < 2 * MIB {
            assert!(Instant::now() < until, "the first run never got going");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Asked for, and stopped while its workers are coming back for the
        // start: requests cut short, others just placed.
        handle.want_prefix(PREVIEW);
        tokio::time::sleep(Duration::from_millis(150)).await;
        running.abort();
        let _ = running.await;
    }
    // From before the resume's preparation: its probe's request is its first
    // worker's (c12), from the first byte it is missing.
    let resumed_at = Instant::now();
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, streams(), one_link()).await.unwrap();
    let restored = session.restored_bytes();
    let kept = session.restored_ranges();
    let total = origin.body().len() as u64;
    assert!(restored > 0 && restored < total, "restored {restored}");
    origin.set(|b| b.origin_capacity_bps = None);
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), origin.body().as_ref(), "resumed file must be exact");
    // What was asked for after resuming covers exactly what was missing,
    // but for the 16 KiB before each boundary it resumed from, each once
    // (B-28's witness of the bytes kept there).
    let spans: Vec<(u64, u64)> = origin
        .stats()
        .spans()
        .into_iter()
        .filter(|s| !(s.start == 0 && s.end <= 1) && s.requested.is_some_and(|t| t >= resumed_at))
        .map(|s| (s.start, s.end))
        .collect();
    let (mut spans, _) = voltget_testserver::without_resume_witnesses(&spans, &kept, total).unwrap_or_else(|e| panic!("{e}"));
    spans.sort();
    let mut union = 0u64;
    let mut cur: Option<(u64, u64)> = None;
    for (a, b) in spans {
        match cur {
            Some((s, e)) if a <= e => cur = Some((s, e.max(b))),
            Some((s, e)) => {
                union += e - s;
                cur = Some((a, b));
            }
            None => cur = Some((a, b)),
        }
    }
    union += cur.map_or(0, |(s, e)| e - s);
    assert_eq!(union, total - restored, "the resumed download asked for bytes it already had");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_links_fetch_the_start_together_and_write_each_byte_once() {
    if !aliases() {
        eprintln!("skipping: needs 127.0.0.2");
        return;
    }
    let origin = TestOrigin::start(line(12 * MIB as usize, 2 * MIB)).await.unwrap();
    let out = TempFile::new("two-links");
    let seen = run(&origin, &out, streams(), two_links(), Some(Duration::ZERO)).await;
    assert_eq!(std::fs::read(out.path()).unwrap(), origin.body().as_ref(), "the file is exact");
    let s = &seen.summary;
    assert_eq!(s.per_interface_bytes.values().sum::<u64>(), s.total_bytes, "each byte credited once: {:?}", s.per_interface_bytes);
    assert!(s.boost.transfer.placements.prefix >= 2, "{:?}", s.boost.transfer.placements);
}

// ── benchmark ───────────────────────────────────────────────────────────

/// The start of the file first, measured: when the first MiB is written,
/// when the file is, and what it cost on the wire, with no preview asked for
/// (`none`, what every download did before), asked for as the download
/// starts (`start`) and asked for a second in (`mid`). A diagnostic,
/// `#[ignore]`d.
///
/// ```text
/// PF_TRIALS=5 cargo test --release -p voltget-core --test preview_first -- --ignored --nocapture --test-threads=1
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "diagnostic: run with --release -- --ignored --nocapture --test-threads=1"]
async fn preview_first_benchmark() {
    let trials: usize = std::env::var("PF_TRIALS").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    let only = std::env::var("PF_SCEN").ok();
    type Shape = fn() -> Behaviour;
    let mut scenarios: Vec<(&str, Shape, bool)> = vec![
        // The app's own preview scenario: a 12 MiB video on a 2 MiB/s line.
        ("line-12m-2m", || line(12 * MIB as usize, 2 * MIB), false),
        ("line-48m-4m", || line(48 * MIB as usize, 4 * MIB), false),
        // Each connection capped, not the line: more connections on the
        // start fetch it faster still.
        ("perconn-12m-256k", || {
            let mut b = Behaviour::serving(Behaviour::pseudo_random(12 * MIB as usize));
            b.throttle_bps = Some(256 * 1024);
            b
        }, false),
    ];
    if aliases() {
        scenarios.push(("mw-12m-1.5m+0.5m", || {
            let mut b = Behaviour::serving(Behaviour::pseudo_random(12 * MIB as usize));
            b.link_capacity_by_source = vec![
                ("127.0.0.1".parse().unwrap(), 3 * MIB / 2),
                ("127.0.0.2".parse().unwrap(), MIB / 2),
            ];
            b
        }, true));
        // MP3 Phase E: two links of other shares (KiB/s).
        fn two(a_kib: u64, b_kib: u64) -> Behaviour {
            let mut b = Behaviour::serving(Behaviour::pseudo_random(12 * MIB as usize));
            b.link_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), a_kib * 1024), ("127.0.0.2".parse().unwrap(), b_kib * 1024)];
            b
        }
        scenarios.push(("mw-12m-1m+1m", || two(1024, 1024), true));
        scenarios.push(("mw-12m-1.6m+0.4m", || two(1638, 410), true));
        scenarios.push(("mw-12m-1.9m+0.1m", || two(1946, 102), true));
        // The second link 300 ms away, the first 20 ms (through a relay).
        scenarios.push(("mw-12m-hirtt", || two(1024, 1024), true));
    }
    let modes: [(&str, Option<Duration>); 3] = [("none", None), ("start", Some(Duration::ZERO)), ("mid", Some(Duration::from_secs(1)))];
    for (name, shape, two) in scenarios {
        if only.as_deref().is_some_and(|o| o != name) {
            continue;
        }
        for trial in 0..trials {
            for k in 0..modes.len() {
                let (mode, ask) = modes[(k + trial) % modes.len()];
                let origin = TestOrigin::start(shape()).await.unwrap();
                let out = TempFile::new(&format!("bench-{mode}"));
                let links = if two { two_links() } else { one_link() };
                let relay = if name.ends_with("hirtt") {
                    let by_source = vec![("127.0.0.2".parse().unwrap(), Duration::from_millis(300))];
                    Some(voltget_testserver::LatencyProxy::start_by_source(origin.addr(), by_source, Duration::from_millis(20), 4 * MIB as usize).await.unwrap())
                } else {
                    None
                };
                let url = relay.as_ref().map_or_else(|| origin.file_url(), |r| format!("http://127.0.0.1:{}/file", r.port()));
                let began = Instant::now();
                let seen = run_at(&url, &out, streams(), links, ask, preview_bytes()).await;
                let total = began.elapsed();
                let exact = std::fs::read(out.path()).unwrap() == origin.body().as_ref();
                let s = &seen.summary;
                let served: u64 = origin.stats().spans().iter().filter(|x| !(x.start == 0 && x.end <= 1)).map(|x| x.end - x.start).sum();
                let p = &s.boost.transfer.placements;
                println!(
                    "RUN scen={name} mode={mode} trial={trial} start_ms={} ready_after_ms={} written_then_mb={:.2} total_ms={} requests={} sockets={} server_conns={} served_over_mb={:.3} redundant_mb={:.3} abandoned_mb={:.3} prefix_placed={} prefix_released={} prefix_released_mb={:.2} exact={exact}",
                    seen.start_at.as_millis(),
                    seen.ready_after.map_or("-".to_string(), |d| d.as_millis().to_string()),
                    seen.written_then as f64 / MIB as f64,
                    total.as_millis(),
                    s.boost.requests,
                    s.boost.connections_opened,
                    origin.stats().connections_total(),
                    served.saturating_sub(s.total_bytes) as f64 / MIB as f64,
                    s.boost.wire.redundant_bytes as f64 / MIB as f64,
                    s.boost.wire.abandoned_estimate_bytes as f64 / MIB as f64,
                    p.prefix,
                    p.prefix_released,
                    p.prefix_released_bytes as f64 / MIB as f64,
                );
                if std::env::var_os("PF_SPANS").is_some() {
                    // Who served the start, and when (ms from the run's start).
                    let ms = |t: Option<Instant>| t.map_or("-".to_string(), |t| t.saturating_duration_since(began).as_millis().to_string());
                    let mut spans: Vec<_> = origin.stats().spans().into_iter().filter(|x| x.start < preview_bytes() && x.end > x.start).collect();
                    spans.sort_by_key(|x| x.start);
                    for x in spans {
                        println!("  SPAN src={} conn={} [{} KiB, {} KiB) req={} first={} last={}", x.source, x.conn, x.start / 1024, x.end / 1024, ms(x.requested), ms(x.first_byte), ms(x.last_byte));
                    }
                }
                assert!(exact, "{name} {mode} trial {trial}: the file is not exact");
            }
        }
    }
}
