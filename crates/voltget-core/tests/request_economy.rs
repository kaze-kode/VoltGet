// SPDX-License-Identifier: AGPL-3.0-only
//! Request economy (perf/v2-speed-recovery, c12): a download asks the origin
//! about once per connection, the way IDM does.
//!
//! * **A.** The first request of a segmented download is its first worker's:
//!   it asks from the first byte the download needs, open-ended, and its body
//!   is the file's. No separate one-byte probe goes ahead of the workers, so
//!   on a paced origin the burst opens two data connections, not one.
//! * **B.** Each connection asks once for its whole share of what is free,
//!   from the first request on, not only after an origin has refused.
//! * **E2.** The end of the download is shared out by splitting live
//!   requests at what a split really costs, so connections that finish early
//!   take work instead of sitting idle.
//! * The download's summary is logged at INFO, so every run carries it.
//!
//! Each test has its own origin (port), so its gate, deadlines and bucket are
//! its own. Timing tests: run with `--test-threads 1`.

#[path = "reading/mod.rs"]
mod reading;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::pacing::PaceHint;
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_testserver::{Behaviour, LimitReqRule, RequestRecord, TestOrigin};

const MIB: u64 = 1024 * 1024;
const LINK: u32 = 947;

fn iface() -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(LINK),
        ipv6_if_index: LINK,
        name: "EconomyEthernet".to_string(),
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

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-economy-{tag}-{}-{nanos}.bin", std::process::id())))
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

// ── the log, captured (INFO and up: what the app's log file keeps) ─────────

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

/// The production engine, with its own permits.
fn production() -> SessionConfig {
    let mut c = SessionConfig { boost: BoostMode::Auto, ..SessionConfig::default() };
    c.permits = ConnectionPermits::new(c.limits);
    c
}

/// A CDN that limits nothing: 1.5 MiB/s per response, 16 MiB/s in all, 25 ms
/// away (as `request_pacing`'s).
fn open_cdn(size: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.throttle_bps = Some(3 * MIB / 2);
    b.origin_capacity_bps = Some(16 * MIB);
    b.response_delay = Some(Duration::from_millis(25));
    b.connection_setup = Some(Duration::from_millis(30));
    b
}

/// The shape of B3 (dl.google.com): eight connections fill a 20 MiB/s line
/// at 2.5 MiB/s each, 25 ms away, and every flow's rate wanders by up to a
/// third, four times a second, as flows sharing a path do. Connections then
/// finish their work at different times, and the end of the download is
/// what the ones that finish first do next.
fn wandering_cdn(size: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.throttle_bps = Some(5 * MIB / 2);
    b.origin_capacity_bps = Some(20 * MIB);
    b.response_delay = Some(Duration::from_millis(25));
    b.connection_setup = Some(Duration::from_millis(30));
    b.rate_jitter = Some((0.35, Duration::from_millis(250)));
    b
}

/// The shape of B5 (cdn.kernel.org, c13): the line binds, not the
/// connections. 1 MiB/s per response up to an 11 MiB/s line, 25 ms away:
/// sixteen connections fill it, and IDM's 32 get no more. Flows sharing it
/// are uneven for seconds at a time (each response's own pace between a
/// quarter and 1.75 times its rate, drawn every two seconds), so a flow at
/// under half the others' rate comes up again and again, as B5's do.
fn line_bound_cdn(size: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.throttle_bps = Some(MIB);
    b.origin_capacity_bps = Some(11 * MIB);
    b.response_delay = Some(Duration::from_millis(25));
    b.connection_setup = Some(Duration::from_millis(30));
    b.flow_jitter = Some((0.75, Duration::from_secs(2)));
    b
}

/// What a response has sent past what has reached the client on B5's line
/// (c14): the CDN's socket buffer and the line's queue, which a cut throws
/// away. The audit measured 0.4-0.95 MB a cut on B2/B3 (E4), and B5 received
/// 1.09-1.13 times the file with c13 where IDM and FDM took 1.06-1.08.
const PIPE: u64 = 512 * 1024;

/// [`line_bound_cdn`] with [`PIPE`] on its way past every response's read
/// point: a response read to its end costs nothing more, one cut short
/// costs up to half a MiB of the origin's and the line's.
fn line_bound_cdn_with_a_pipe(size: u64) -> Behaviour {
    let mut b = line_bound_cdn(size);
    b.send_ahead = Some(PIPE);
    b
}

/// `request_pacing`'s paced origin: a 10.5 MiB/s line, 3.5 MiB/s per
/// response, 60 ms away, four requests at once from an idle bucket and then
/// one per two seconds; the excess is answered `429` with no `Retry-After`.
fn rate_limited(size: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.throttle_bps = Some(7 * MIB / 2);
    b.origin_capacity_bps = Some(21 * MIB / 2);
    b.response_delay = Some(Duration::from_millis(60));
    b.connection_setup = Some(Duration::from_millis(40));
    b.limit_req = Some(LimitReqRule { rate_per_sec: 0.5, burst: 3, status: 429, retry_after_secs: None, per_source: false });
    b
}

struct Run {
    elapsed: Duration,
    /// Of `elapsed`, the second reading of the finished file ([`reading`]).
    reading: Duration,
    summary: DownloadSummary,
    exact: bool,
}

async fn download(origin: &TestOrigin, cfg: SessionConfig, out: &TempFile) -> Run {
    let _ = log_buffer();
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, vec![iface()]).await.unwrap();
    let start = Instant::now();
    let summary = session.run(|_| {}).await.expect("download should complete");
    let elapsed = start.elapsed();
    let exact = std::fs::read(&out.0).unwrap() == origin.body().as_ref();
    let reading = reading::at_publish(&summary);
    Run { elapsed, reading, summary, exact }
}

/// Every request the origin saw for the file, in arrival order.
fn file_requests(origin: &TestOrigin) -> Vec<RequestRecord> {
    let mut r: Vec<RequestRecord> = origin.stats().requests().into_iter().filter(|r| r.path_and_query == "/file").collect();
    r.sort_by_key(|r| r.arrived);
    r
}

/// The requests as the origin saw them: milliseconds since the first, what
/// each asked for, and its status when it was not a 206.
fn request_timeline(reqs: &[RequestRecord]) -> String {
    let Some(t0) = reqs.first().map(|r| r.arrived) else { return String::new() };
    reqs.iter()
        .map(|r| {
            let status = if r.status == 206 { String::new() } else { format!(" {}", r.status) };
            format!("{}ms[{}]{status}", r.arrived.saturating_duration_since(t0).as_millis(), r.range.as_deref().unwrap_or("-").trim_start_matches("bytes="))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The responses as the origin sent them: when each was asked for, its file
/// offsets in MiB, and the connection that carried it.
fn served_timeline(origin: &TestOrigin) -> String {
    let mut spans = origin.stats().spans();
    spans.sort_by_key(|s| s.requested);
    let Some(t0) = spans.first().and_then(|s| s.requested) else { return String::new() };
    spans
        .iter()
        .map(|s| {
            let at = s.requested.map_or(0, |t| t.saturating_duration_since(t0).as_millis());
            format!("{at}ms:{:.1}-{:.1}@c{}", s.start as f64 / MIB as f64, s.end as f64 / MIB as f64, s.conn)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// When each connection carried its last byte, in ms after the first byte
/// of the download: how evenly the work ended.
fn connection_ends(origin: &TestOrigin) -> Vec<u128> {
    let spans = origin.stats().spans();
    let Some(first) = spans.iter().filter_map(|s| s.first_byte).min() else { return Vec::new() };
    let mut by_conn: std::collections::BTreeMap<u64, Instant> = std::collections::BTreeMap::new();
    for s in &spans {
        if let Some(last) = s.last_byte {
            let e = by_conn.entry(s.conn).or_insert(last);
            *e = (*e).max(last);
        }
    }
    let mut ends: Vec<u128> = by_conn.values().map(|t| t.saturating_duration_since(first).as_millis()).collect();
    ends.sort_unstable();
    ends
}

/// The requests asked inside an earlier request's range, as the origin saw
/// them: a split's thief, whose victim's response is cut at its first byte.
/// When each arrived (ms after the first request) and from which offset. The
/// open-ended first request, which covers the whole file, is no victim here.
/// A range past the file's start is asked from [`WITNESS_BYTES`] before its
/// own first byte (B-42, files this large): its own is held to the others'.
fn splits_asked(reqs: &[RequestRecord]) -> Vec<(u128, u64)> {
    let Some(t0) = reqs.first().map(|r| r.arrived) else { return Vec::new() };
    let range = |r: &RequestRecord| -> Option<(u64, Option<u64>)> {
        let (a, b) = r.range.as_deref()?.strip_prefix("bytes=")?.split_once('-')?;
        Some((a.parse().ok()?, b.parse().ok()))
    };
    reqs.iter()
        .enumerate()
        .filter_map(|(i, r)| {
            let (asked_from, _) = range(r)?;
            let start = if asked_from > 0 { asked_from + voltget_core::session::WITNESS_BYTES } else { 0 };
            let inside = reqs[..i].iter().filter_map(range).any(|(s, e)| e.is_some_and(|e| s < start && start <= e));
            inside.then(|| (r.arrived.saturating_duration_since(t0).as_millis(), start))
        })
        .collect()
}

fn is_one_byte_probe(r: &RequestRecord) -> bool {
    r.range.as_deref() == Some("bytes=0-0")
}

fn report(tag: &str, origin: &TestOrigin, run: &Run) {
    let b = &run.summary.boost;
    let t = &b.transfer;
    let reqs = file_requests(origin);
    println!(
        "{tag}: {:.2} s, requests {} (worker {}, one-byte probes {}), connections opened {}, peak served {}, tail {:?}, splits {}, released {}, redundant {} KiB",
        run.elapsed.as_secs_f64(),
        reqs.len(),
        t.range_requests,
        reqs.iter().filter(|r| is_one_byte_probe(r)).count(),
        b.connections_opened,
        origin.stats().peak_concurrency(),
        b.tail.map(|d| d.as_millis()),
        t.placements.reclaimed,
        t.placements.released,
        b.redundant_bytes / 1024
    );
    println!("{tag} requests: {}", request_timeline(&reqs));
    println!("{tag} served: {}", served_timeline(origin));
    println!("{tag} connection ends (ms after the first byte): {:?}", connection_ends(origin));
    // Where a run over its time spent it: the transfer, or the disk after it.
    let (s, d) = (&run.summary, &run.summary.disk);
    println!("{tag} time: transfer {} ms, finishing {} ms, {} syncs {} ms, worst write {} ms", s.transfer_ms, s.finishing_ms, d.syncs, d.sync_micros / 1000, d.run_worst_write_micros / 1000);
}

/// **A. The probe's request is the first worker's.** The download's first
/// request asks from byte 0, open-ended, and what it brings is the file's
/// start: no one-byte request goes ahead of the workers, and every request
/// the origin saw was one of the download's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_request_brings_the_files_first_bytes() {
    let origin = TestOrigin::start(open_cdn(32 * MIB)).await.unwrap();
    let out = TempFile::new("first-request");
    let run = download(&origin, production(), &out).await;
    report("first request", &origin, &run);
    let reqs = file_requests(&origin);
    assert!(run.exact, "the file must be byte-exact");
    assert_eq!(reqs.first().and_then(|r| r.range.as_deref()), Some("bytes=0-"), "the first request asks from byte 0, open-ended");
    assert!(!reqs.iter().any(is_one_byte_probe), "no one-byte probe: {}", request_timeline(&reqs));
    let mut spans = origin.stats().spans();
    spans.sort_by_key(|s| s.requested);
    let first = spans.first().expect("a response");
    assert_eq!(first.start, 0);
    assert!(first.end - first.start >= MIB, "the first response carried the file's start: {} bytes", first.end - first.start);
    assert_eq!(reqs.len() as u64, run.summary.boost.transfer.range_requests, "every request the origin saw was a worker's: {}", request_timeline(&reqs));
}

/// **B. One request per connection on a CDN.** Each connection asks once for
/// its whole share; a level step takes its new connections' work by
/// splitting live requests, and the end by splitting at what a split costs.
/// About one request per connection, where c11 asked for horizon-sized
/// pieces (3-6 per connection on B2/B3).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cdn_download_asks_about_once_per_connection() {
    let origin = TestOrigin::start(open_cdn(64 * MIB)).await.unwrap();
    let out = TempFile::new("cdn-once");
    let run = download(&origin, production(), &out).await;
    report("cdn once", &origin, &run);
    let reqs = file_requests(&origin);
    let opened = run.summary.boost.connections_opened;
    assert!(run.exact, "the file must be byte-exact");
    assert!(origin.stats().peak_concurrency() >= 8, "the start level was reached: peak {}", origin.stats().peak_concurrency());
    // A request per connection, and a few more for the level's steps and the
    // end: never the horizon's piece by piece.
    assert!(reqs.len() as u64 <= opened + opened / 2 + 2, "{} requests on {opened} connections: {}", reqs.len(), request_timeline(&reqs));
    // 64 MiB at 16 MiB/s is 4 s.
    assert!(run.elapsed < Duration::from_secs(6), "{:.2} s", run.elapsed.as_secs_f64());
}

/// **E2. The end of a download keeps its connections busy.** Flows wander,
/// so connections finish their shares at different times; the ones that
/// finish first split what the others have left, at what a split costs (a
/// turnaround and what a cut throws away), not at half a second of a
/// connection's time. The last tenth of the file then takes about what the
/// line needs for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_end_of_a_download_is_shared_out_to_the_last_connection() {
    let origin = TestOrigin::start(wandering_cdn(80 * MIB)).await.unwrap();
    let out = TempFile::new("tail");
    let run = download(&origin, production(), &out).await;
    report("tail", &origin, &run);
    let reqs = file_requests(&origin);
    let tail = run.summary.boost.tail.expect("the tail is timed").saturating_sub(run.reading);
    assert!(run.exact, "the file must be byte-exact");
    // The last 8 MiB at the line's 20 MiB/s is 0.4 s; c11 took 0.70 s.
    assert!(tail < Duration::from_millis(600), "the last tenth took {} ms", tail.as_millis());
    let opened = run.summary.boost.connections_opened;
    assert!(reqs.len() as u64 <= 2 * opened + 2, "{} requests on {opened} connections: {}", reqs.len(), request_timeline(&reqs));
    // 80 MiB at 20 MiB/s is 4 s.
    let took = run.elapsed.saturating_sub(run.reading);
    assert!(took < Duration::from_millis(5600), "{:.2} s, and {:?} reading the file again", took.as_secs_f64(), run.reading);
}

/// **c13. On one link a slow flow keeps its work until a worker has none.**
/// B5's shape: the line binds and flows wander, so with whole shares a flow
/// at under half the others' rate came up again and again, and its future
/// was given back as a straggler's. On the only link its own worker asked
/// for it again at once, on the same connection: B5 gave back 11-47 futures
/// a download, ran 41-95 requests on 16-32 connections, and received
/// 1.10-1.17 times the file (IDM 1.05-1.07). Here nothing is given back for
/// its rate; the end is shared out by splits, the extra bytes the origin
/// sends are what the end's cuts cost, and the line is used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_a_line_bound_cdn_slow_flows_keep_their_work_until_a_worker_has_none() {
    let size = 96 * MIB;
    let origin = TestOrigin::start(line_bound_cdn(size)).await.unwrap();
    let out = TempFile::new("line-bound");
    let run = download(&origin, production(), &out).await;
    report("line bound", &origin, &run);
    let b = &run.summary.boost;
    let p = &b.transfer.placements;
    let sent = origin.stats().body_bytes_sent.load(std::sync::atomic::Ordering::Relaxed);
    let levels: Vec<String> = b.decisions.iter().filter(|d| d.from != d.to).map(|d| format!("{}->{} {:?} at {} ms", d.from, d.to, d.why, d.at.as_millis())).collect();
    println!(
        "line bound: sent {:.3} of the file, released {} ({} untouched, {} KiB), splits {} ({} KiB), peak {}, ends {:?}, levels {levels:?}",
        sent as f64 / size as f64,
        p.released,
        p.released_untouched,
        p.released_bytes / 1024,
        p.reclaimed,
        p.reclaimed_bytes / 1024,
        b.peak_connections,
        b.transfer.ends
    );
    let reqs = file_requests(&origin);
    assert!(run.exact, "the file must be byte-exact");
    assert_eq!(p.released - p.released_untouched, 0, "a future given back for its rate on the only link: {p:?}");
    let opened = b.connections_opened;
    assert!(reqs.len() as u64 <= 2 * opened + 2, "{} requests on {opened} connections: {}", reqs.len(), request_timeline(&reqs));
    assert!(sent as f64 <= size as f64 * 1.03, "the origin sent {:.3} of the file", sent as f64 / size as f64);
    // 96 MiB at the 11 MiB/s line is 8.7 s.
    let took = run.elapsed.saturating_sub(run.reading);
    assert!(took < Duration::from_millis(10_500), "{:.2} s, and {:?} reading the file again", took.as_secs_f64(), run.reading);
}

/// **c14. What the origin sends past each cut.** B5's line with the pipe a
/// real path has ([`PIPE`]): every response cut short before its end (a
/// split's victim reaching its seam, a connection stood down above the
/// level, a future given back) throws away what the origin had already
/// sent past the cut, and the line carries it all the same. With one
/// request per connection (c12) every level step and every split of the end
/// cut a live response. An earlier download from the origin held 8 and was
/// never refused, so the climb leaves room for its step to 16. Measured:
/// the bytes the origin sent against the file, each cut response and how far
/// past its kept bytes it had gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn from_a_remembered_eight_the_climbs_step_cuts_no_live_request() {
    let size = 96 * MIB;
    let origin = TestOrigin::start(line_bound_cdn_with_a_pipe(size)).await.unwrap();
    let out = TempFile::new("pipe");
    let mut cfg = production();
    cfg.start_hints.insert(InterfaceId::new(LINK), 8);
    let run = download(&origin, cfg, &out).await;
    report("pipe", &origin, &run);
    let b = &run.summary.boost;
    let e = &b.transfer.ends;
    let sent = origin.stats().body_bytes_sent.load(Ordering::Relaxed);
    let lives = origin.stats().lives();
    let cut: Vec<u64> = lives.iter().filter(|l| l.abandoned()).map(|l| l.requested - l.sent).collect();
    let mut spans = origin.stats().spans();
    spans.sort_by_key(|s| s.requested);
    let past: Vec<String> = spans.iter().filter(|s| s.sent_end > s.end).map(|s| format!("{:.1}+{}K", s.end as f64 / MIB as f64, (s.sent_end - s.end) / 1024)).collect();
    let levels: Vec<String> = b.decisions.iter().filter(|d| d.from != d.to).map(|d| format!("{}->{} {:?} at {} ms", d.from, d.to, d.why, d.at.as_millis())).collect();
    println!(
        "pipe: sent {:.3} of the file ({} KiB past it), {} responses cut short ({} KiB unread of what they asked), cut at (MiB+past) {past:?}, ends {e:?}, splits {}, released {}, levels {levels:?}",
        sent as f64 / size as f64,
        sent.saturating_sub(size) / 1024,
        cut.len(),
        cut.iter().sum::<u64>() / 1024,
        b.transfer.placements.reclaimed,
        b.transfer.placements.released,
    );
    assert!(run.exact, "the file must be byte-exact");
    // The climb's steps start on the room the requests left: nothing is
    // asked inside a live request before the end. c13's 8 → 16 step split
    // all 8 live requests at once, and its 16 → 32 step all 16, a pipe each.
    let reqs = file_requests(&origin);
    let half = run.elapsed.as_millis() / 2;
    let climb: Vec<(u128, u64)> = splits_asked(&reqs).into_iter().filter(|(at, _)| *at < half).collect();
    assert!(levels.iter().any(|l| l.contains("RampUp")), "the scenario needs the climb to step: {levels:?}");
    assert!(climb.is_empty(), "live requests split in the first half (ms, offset): {climb:?}, levels {levels:?}");
    // c13: 1.111 of the file from a remembered 8, 1.057-1.059 from 8 at first
    // contact; c14 1.030-1.046. What is left is the end's splits and the
    // probe's own request (asked open-ended before the size was known, it
    // ends cut wherever its share ends).
    assert!(sent as f64 <= size as f64 * 1.06, "the origin sent {:.3} of the file: {} cuts, {past:?}", sent as f64 / size as f64, cut.len());
    // 96 MiB at the 11 MiB/s line is 8.7 s, and what is thrown away takes
    // its share of the line.
    let took = run.elapsed.saturating_sub(run.reading);
    assert!(took < Duration::from_millis(10_500), "{:.2} s, and {:?} reading the file again", took.as_secs_f64(), run.reading);
}

/// **c14, from a remembered 16.** As above, an origin an earlier download
/// left at 16 without refusing: its climb's first step goes to 32, which on
/// c13's engine split all 16 live requests (1.093-1.103 times the file).
/// B5's second round in sitting r13 started from a remembered 8 (the
/// profile), and in every build (c12, merged, c13) stopped 8 live requests
/// at once after its step (`above_level=8`) and received the most of any
/// round (1.124-1.148 times the file).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn from_a_remembered_level_the_origin_sends_little_past_what_the_download_keeps() {
    let size = 96 * MIB;
    let origin = TestOrigin::start(line_bound_cdn_with_a_pipe(size)).await.unwrap();
    let out = TempFile::new("pipe-hint");
    let mut cfg = production();
    cfg.start_hints.insert(InterfaceId::new(LINK), 16);
    let run = download(&origin, cfg, &out).await;
    report("pipe hint", &origin, &run);
    let b = &run.summary.boost;
    let e = &b.transfer.ends;
    let sent = origin.stats().body_bytes_sent.load(Ordering::Relaxed);
    let cut = origin.stats().lives().iter().filter(|l| l.abandoned()).count();
    let mut spans = origin.stats().spans();
    spans.sort_by_key(|s| s.requested);
    let past: Vec<String> = spans.iter().filter(|s| s.sent_end > s.end).map(|s| format!("{:.1}+{}K", s.end as f64 / MIB as f64, (s.sent_end - s.end) / 1024)).collect();
    let levels: Vec<String> = b.decisions.iter().map(|d| format!("{}->{} {:?} at {} ms", d.from, d.to, d.why, d.at.as_millis())).collect();
    println!(
        "pipe hint: sent {:.3} of the file, {cut} responses cut short, cut at (MiB+past) {past:?}, ends {e:?}, splits {}, released {}, levels {levels:?}",
        sent as f64 / size as f64,
        b.transfer.placements.reclaimed,
        b.transfer.placements.released,
    );
    assert!(run.exact, "the file must be byte-exact");
    let reqs = file_requests(&origin);
    let half = run.elapsed.as_millis() / 2;
    let climb: Vec<(u128, u64)> = splits_asked(&reqs).into_iter().filter(|(at, _)| *at < half).collect();
    assert!(levels.iter().any(|l| l.contains("RampUp")), "the scenario needs the climb to step: {levels:?}");
    assert!(climb.is_empty(), "live requests split in the first half (ms, offset): {climb:?}, levels {levels:?}");
    // c13 1.093-1.103 of the file; c14 1.031-1.039.
    assert!(sent as f64 <= size as f64 * 1.06, "the origin sent {:.3} of the file: {cut} cuts, {past:?}", sent as f64 / size as f64);
    let took = run.elapsed.saturating_sub(run.reading);
    assert!(took < Duration::from_millis(10_500), "{:.2} s, and {:?} reading the file again", took.as_secs_f64(), run.reading);
}

/// **c14. Over HTTP/2 a cut's cost is measured.** On HTTP/2 a response left
/// before its end is reset, and its connection goes on: everything its
/// origin had already sent of it arrives before the next response's head on
/// the same TCP stream. What the connection receives in between is what the
/// cut threw away, counted below TLS as the adapter counts it
/// (`cut_measured_bytes`), where the engine prices a cut at a rate times a
/// latency (`cut_estimate_bytes`). B2, B3 and B5 are HTTP/2. Here the origin
/// is ahead of the client by its pacing step only, so a cut costs little;
/// the measurement must agree with what the origin sent past the file.
/// Needs `--features test-trust-roots` (a local HTTPS origin).
#[cfg(feature = "test-trust-roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn over_http2_what_a_cut_threw_away_is_measured() {
    let size = 96 * MIB;
    let (origin, ca) = TestOrigin::start_tls(line_bound_cdn(size)).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let out = TempFile::new("h2-cuts");
    let mut cfg = production();
    // From the level remembered, as B5's second round: its 16 → 32 step and
    // the end cut responses.
    cfg.start_hints.insert(InterfaceId::new(LINK), 16);
    let run = download(&origin, cfg, &out).await;
    report("h2 cuts", &origin, &run);
    let w = &run.summary.boost.wire;
    let sent = origin.stats().body_bytes_sent.load(Ordering::Relaxed);
    let past = sent.saturating_sub(size);
    println!(
        "h2 cuts: {} h2 connections, {} cuts, {} measured: {} KiB received past them, estimated {} KiB; the origin sent {} KiB past the file",
        origin.stats().h2_connections.load(Ordering::Relaxed),
        w.cuts,
        w.cuts_measured,
        w.cut_measured_bytes / 1024,
        w.abandoned_estimate_bytes / 1024,
        past / 1024
    );
    assert!(run.exact, "the file must be byte-exact");
    assert!(origin.stats().h2_connections.load(Ordering::Relaxed) > 0, "the origin spoke HTTP/2");
    assert!(w.cuts > 0, "responses were cut");
    assert!(w.cuts_measured > 0 && w.cuts_measured <= w.cuts, "{} of {} cuts measured", w.cuts_measured, w.cuts);
    // What the origin sent past the file arrives, with TLS records and the
    // start of the next body read with the head (a read or two a cut).
    assert!(w.cut_measured_bytes <= past + w.cuts_measured * 64 * 1024, "measured {} past {} cuts, the origin sent {past} past the file", w.cut_measured_bytes, w.cuts_measured);
}

/// **A on a paced origin (B1's second round).** The app's gate already paces
/// the origin (two requests at once, then one per four seconds), as it does
/// after B1's first round in the same process. The probe used to spend one
/// of the two, so one data connection ran for the first interval; now both
/// of the burst's requests carry data, and the download needs no request
/// beyond one per connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remembered_pace_opens_two_data_connections_at_once() {
    let origin = TestOrigin::start(rate_limited(48 * MIB)).await.unwrap();
    let out = TempFile::new("remembered-two");
    let pace = PaceHint { interval: Duration::from_secs(4), burst: 2 };
    let uri: http::Uri = origin.file_url().parse().unwrap();
    voltget_core::net::pacing::seed(InterfaceId::new(LINK), &uri, pace, Instant::now());
    let mut cfg = production();
    cfg.start_hints.insert(InterfaceId::new(LINK), 4);
    cfg.start_pace.insert(InterfaceId::new(LINK), pace);
    let run = download(&origin, cfg, &out).await;
    report("remembered two", &origin, &run);
    let reqs = file_requests(&origin);
    assert!(run.exact, "the file must be byte-exact");
    assert_eq!(origin.stats().limit_req_refused.load(Ordering::Relaxed), 0, "a remembered pace provokes nothing");
    assert!(!reqs.iter().any(is_one_byte_probe), "no one-byte probe: {}", request_timeline(&reqs));
    let mut spans = origin.stats().spans();
    spans.sort_by_key(|s| s.requested);
    assert!(spans.len() >= 2);
    let gap = spans[1].requested.unwrap().saturating_duration_since(spans[0].requested.unwrap());
    assert!(gap < Duration::from_millis(500), "the burst's second request came {} ms after the first", gap.as_millis());
    for s in &spans[..2] {
        assert!(s.end - s.start >= 4 * MIB, "each of the burst's requests carried data: {}", served_timeline(&origin));
    }
    assert!(reqs.len() <= 5, "{} requests: {}", reqs.len(), request_timeline(&reqs));
    // c11's shape (one data connection for 4.4 s, then two) takes about 9 s;
    // two from the start, about 7. That is the transfer, which the pace
    // sets. Reading the file again to check it is the processor's time: on a
    // machine with none to spare it took 1.2 s instead of 0.3, and the whole
    // 8.2 s, over the 7.8 s once asked of both together, while the transfer
    // kept to 7.02-7.05 s (103).
    assert!(run.summary.transfer_ms > 0, "the transfer is timed");
    assert!(run.summary.transfer_ms < 7450, "{} ms to transfer", run.summary.transfer_ms);
    assert!(run.summary.finishing_ms < 3000, "{} ms to finish", run.summary.finishing_ms);
}

/// **A at a resume (B4's second half).** Paused and resumed under the pace:
/// the resume's first request asks from the first byte the download still
/// needs, open-ended, and its body is written; no one-byte probe, and no
/// request beyond one per connection the resume runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_asks_from_the_first_byte_it_needs() {
    let _ = log_buffer();
    let origin = TestOrigin::start(rate_limited(64 * MIB)).await.unwrap();
    let out = TempFile::new("resume");
    let mut cfg = production();
    cfg.start_hints.insert(InterfaceId::new(LINK), 4);
    cfg.start_pace.insert(InterfaceId::new(LINK), PaceHint { interval: Duration::from_secs(4), burst: 2 });
    let s = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), cfg.clone(), vec![iface()]).await.unwrap();
    let handle = s.handle();
    let pauser = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(3000)).await;
        handle.cancel();
    });
    let first = s.run(|_| {}).await;
    pauser.await.unwrap();
    assert!(matches!(first, Err(voltget_core::Error::Cancelled)), "{first:?}");
    // B4's hold: the bucket refills.
    tokio::time::sleep(Duration::from_secs(10)).await;
    // The first byte the resume record lacks.
    let first_gap = {
        let m = voltget_core::resume::ResumeStore::for_destination(&out.0).load().await.unwrap().expect("the pause's resume record");
        let mut at = 0u64;
        for r in m.committed.iter() {
            if r.start > at {
                break;
            }
            at = at.max(r.end);
        }
        at
    };
    let before = file_requests(&origin).len();
    let s = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), cfg, vec![iface()]).await.unwrap();
    let restored = s.restored_bytes();
    let started = Instant::now();
    let summary = s.run(|_| {}).await.expect("the resumed download completes");
    let elapsed = started.elapsed();
    let reqs = file_requests(&origin);
    let resumed = &reqs[before..];
    println!(
        "resume: restored {:.1} MiB, resumed in {:.2} s, requests {} (worker {}), connections opened {}, refusals {}",
        restored as f64 / MIB as f64,
        elapsed.as_secs_f64(),
        resumed.len(),
        summary.boost.transfer.range_requests,
        summary.boost.connections_opened,
        origin.stats().limit_req_refused.load(Ordering::Relaxed)
    );
    println!("resume requests: {}", request_timeline(resumed));
    println!("resume served: {}", served_timeline(&origin));
    assert_eq!(std::fs::read(&out.0).unwrap(), origin.body().as_ref(), "the resumed file is exact");
    assert!(restored > 0 && restored < 64 * MIB, "restored {restored}");
    // Its first request asks for the first bytes it is missing: from the
    // first byte its record lacks to the next it holds (or to the end).
    let first = resumed.first().and_then(|r| r.range.as_deref()).expect("the resume asked");
    let from: u64 = first.trim_start_matches("bytes=").split('-').next().and_then(|n| n.parse().ok()).unwrap_or(0);
    assert!(from > 0 && from >= first_gap, "the resume's first request asks from the first byte it needs ({first_gap} or later, as its written journal adds): {first}");
    assert!(!resumed.iter().any(is_one_byte_probe), "no one-byte probe at the resume: {}", request_timeline(resumed));
    // Every request of the resume was a worker's, but one 16 KiB comparison
    // at publish for each boundary no request went on from (B-28: the seam
    // its probe's own response resumed from is compared once, not witnessed).
    let seam_checks = summary.integrity.seam_checks;
    assert!(seam_checks <= 1, "{:?}", summary.integrity);
    assert_eq!(resumed.len() as u64, summary.boost.transfer.range_requests + seam_checks, "every request of the resume was a worker's or a seam's check");
}

/// **The summary is in the log at INFO**, with the numbers a benchmark run
/// needs: requests, connections, how requests were left, waste, the tail,
/// pace waits and the disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_download_logs_its_summary_at_info() {
    let size = 12 * MIB + 4321;
    let origin = TestOrigin::start(open_cdn(size)).await.unwrap();
    let out = TempFile::new("summary");
    let run = download(&origin, production(), &out).await;
    assert!(run.exact);
    let log = String::from_utf8_lossy(&log_buffer().lock().unwrap()).into_owned();
    let line = log
        .lines()
        .find(|l| l.contains("download summary") && l.contains(&format!("total_bytes={size}")))
        .unwrap_or_else(|| panic!("no INFO summary for this download in the log"));
    println!("{line}");
    for field in [
        "requests=",
        "range_requests=",
        "connections_opened=",
        "peak_connections=",
        "exact_ends=",
        "tail_taken=",
        "above_level=",
        "failed=",
        "splits=",
        "released=",
        "cuts=",
        "cut_estimate_bytes=",
        "cuts_measured=",
        "cut_measured_bytes=",
        "redundant_bytes=",
        "tail_ms=",
        "pace_waits=",
        "disk_writes=",
        "disk_write_ms=",
        "disk_syncs=",
    ] {
        assert!(line.contains(field), "the summary has no {field}: {line}");
    }
    assert!(!line.contains(&origin.file_url()), "no address in the summary");
}
