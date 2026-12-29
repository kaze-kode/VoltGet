// SPDX-License-Identifier: AGPL-3.0-only
//! The Hybrid Integrity Guard on downloads nothing else tells versions apart
//! in: no ETag, no Last-Modified, no digest.
//!
//! * Boundary witnesses: a request that starts after bytes already written
//!   asks 16 KiB early and compares them as they arrive, while the download
//!   runs.
//! * The end check: four windows asked again, each over an adapter that did
//!   not write it, waiting out a busy origin a bounded number of times.
//! * The ladder: every byte let go on a detected mix; the first restart
//!   segmented, the second one stream on one adapter, a third detection stops.
//! * The honest state: what a published file's consistency rests on, never
//!   more than was compared. A detected mix is never published.
//!
//! Every case checks the file byte for byte and that the per-adapter credit
//! sums to its size (no byte committed twice). Two-path cases need the
//! loopback alias 127.0.0.2 and say so when it is missing.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{ConnectionPermits, Consistency, DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_core::source::{spread_windows, SAMPLE_WINDOW};
use voltget_core::Error;
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const SIZE: u64 = 8 * MIB;
/// What a boundary witness compares, and a download's witness budget at this
/// size (`max(512 KiB, SIZE / 256)`).
const WITNESS: u64 = voltget_core::session::WITNESS_BYTES;
const WITNESS_BUDGET: u64 = voltget_core::session::witness_budget_for(SIZE);

const PATH_A: &str = "127.0.0.1";
const PATH_B: &str = "127.0.0.2";

fn adapter(if_index: u32, name: &str, ip: &str) -> Arc<NetInterface> {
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

fn one_path() -> Vec<Arc<NetInterface>> {
    vec![adapter(5401, "GuardEthernet", PATH_A)]
}

const ID_A: u32 = 5501;
const ID_B: u32 = 5502;

/// Two adapters, two source addresses: two WAN paths the origin can tell
/// apart. The first in the list answers the probe first (it is probed first,
/// the second only after a stagger), so the order says which path a
/// single-stream attempt takes.
fn two_paths() -> Vec<Arc<NetInterface>> {
    vec![adapter(ID_A, "PathA", PATH_A), adapter(ID_B, "PathB", PATH_B)]
}

fn two_paths_b_first() -> Vec<Arc<NetInterface>> {
    two_paths().into_iter().rev().collect()
}

fn alias_available() -> bool {
    std::net::TcpListener::bind(format!("{PATH_B}:0")).is_ok()
}

/// Production rules on shorter clocks, with requests of at most 512 KiB: the
/// file comes in many responses.
fn quick() -> SessionConfig {
    let mut c = SessionConfig {
        boost: BoostMode::Auto,
        telemetry_interval: Duration::from_millis(100),
        checkpoint_interval: Duration::from_millis(300),
        ..SessionConfig::default()
    };
    c.controller.observation_window = Duration::from_millis(900);
    c.controller.settle = Duration::from_millis(300);
    c.controller.min_segment = 256 * KIB;
    c.chunk_policy.min_chunk = 256 * KIB;
    c.chunk_policy.max_chunk = 512 * KIB;
    c.chunk_policy.target_chunk_duration = Duration::from_millis(500);
    c.chunk_policy.tail_threshold = 4 * MIB;
    c.min_steal_bytes = 128 * KIB;
    c.permits = ConnectionPermits::new(c.limits);
    c
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        Self(std::env::temp_dir().join(format!("voltget-hybrid-{tag}-{}.bin", std::process::id())))
    }

    fn read(&self) -> Vec<u8> {
        std::fs::read(&self.0).unwrap()
    }

    async fn manifest(&self) -> Option<voltget_core::resume::ResumeManifest> {
        ResumeStore::for_destination(&self.0).load().await.unwrap()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
            let _ = std::fs::remove_dir(p);
        }
    }
}

/// An origin that names no validator at all, at 2 MiB/s a connection.
fn validator_less(body: Bytes) -> Behaviour {
    let mut b = Behaviour::serving(body);
    b.etag = None;
    b.last_modified = None;
    b.throttle_bps = Some(2 * MIB);
    b
}

/// Two edges under one identity: path A gets `a`, path B `b_version`, each
/// path a 2 MiB/s link, so neither alone carries the file and both do.
fn two_edges(a: &Bytes, b_version: Bytes) -> Behaviour {
    let mut b = validator_less(a.clone());
    b.throttle_bps = None;
    b.link_capacity_by_source = vec![(PATH_A.parse().unwrap(), 2 * MIB), (PATH_B.parse().unwrap(), 2 * MIB)];
    b.body_by_source = vec![(PATH_B.parse().unwrap(), b_version)];
    b
}

async fn origin(b: Behaviour) -> Arc<TestOrigin> {
    Arc::new(TestOrigin::start(b).await.unwrap())
}

/// The same length, every byte different.
fn another_version(body: &Bytes, key: u8) -> Bytes {
    Bytes::from(body.iter().map(|b| b ^ key).collect::<Vec<u8>>())
}

async fn prepare(o: &TestOrigin, out: &TempFile, links: Vec<Arc<NetInterface>>) -> DownloadSession {
    prepare_with(o, out, links, quick()).await
}

async fn prepare_with(o: &TestOrigin, out: &TempFile, links: Vec<Arc<NetInterface>>, cfg: SessionConfig) -> DownloadSession {
    DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), cfg, links).await.unwrap()
}

/// [`quick`] resuming on weak evidence (`strict_resume: false`), as the app
/// does for a file with no validator once its bytes are sampled: the bytes
/// on disk are then sampled over the probe's path (`verify_on_disk`), kept
/// when they are that path's and let go when they are not.
fn resuming() -> SessionConfig {
    SessionConfig { strict_resume: false, ..quick() }
}

/// [`quick`] with one connection: requests one after another, each starting
/// where the one before it ended.
fn one_connection() -> SessionConfig {
    let mut c = quick();
    c.limits.per_download = 1;
    c.limits.per_interface = 1;
    c.permits = ConnectionPermits::new(c.limits);
    c
}

async fn finish(session: DownloadSession) -> Result<DownloadSummary, Error> {
    tokio::time::timeout(Duration::from_secs(120), session.run(|_| {})).await.expect("the attempt ends")
}

async fn attempt(o: &TestOrigin, out: &TempFile, links: Vec<Arc<NetInterface>>) -> Result<DownloadSummary, Error> {
    finish(prepare(o, out, links).await).await
}

/// Run `session`, switching the origin to `next` once it has sent `after`
/// more body bytes than when this was called.
async fn finish_switching(o: &TestOrigin, session: DownloadSession, after: u64, next: Bytes) -> Result<DownloadSummary, Error> {
    let from = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let switch = async {
        let t0 = Instant::now();
        while o.stats().body_bytes_sent.load(Ordering::Relaxed) < from + after {
            assert!(t0.elapsed() < Duration::from_secs(60), "the attempt never got that far");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        o.set(move |b| b.body = next);
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(120), async { tokio::join!(session.run(|_| {}), switch) })
        .await
        .expect("the attempt ends");
    result
}

fn partial_responses(o: &TestOrigin) -> usize {
    o.stats().requests().iter().filter(|r| r.status == 206).count()
}

fn answered(o: &TestOrigin, status: u16) -> usize {
    o.stats().requests().iter().filter(|r| r.status == status).count()
}

/// The offset a witness's "different bytes at offset N" names.
fn offset_in(why: &str) -> u64 {
    let rest = why.split("at offset ").nth(1).unwrap_or_else(|| panic!("no offset in {why:?}"));
    rest.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap()
}

/// The file whole, every byte credited to one adapter once.
fn assert_exact(summary: &DownloadSummary, out: &TempFile, want: &Bytes) {
    assert_eq!(out.read(), want.as_ref(), "the file, byte for byte");
    assert_eq!(summary.per_interface_bytes.values().sum::<u64>(), SIZE, "every byte credited once: {:?}", summary.per_interface_bytes);
}

fn adapters_used(summary: &DownloadSummary) -> Vec<u32> {
    summary.per_interface_bytes.iter().filter(|(_, b)| **b > 0).map(|(id, _)| id.if_index).collect()
}

/// The file republished between two requests (from the sixth on): a request
/// that continues bytes the earlier version wrote carries a witness over
/// them, and the difference is seen there, at its offset, while the
/// download runs. The first restart is segmented: Volt Boost intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_republish_between_two_requests_is_caught_by_a_witness_at_its_offset() {
    let first = Behaviour::pseudo_random(SIZE as usize);
    let second = another_version(&first, 0x5A);
    let mut b = validator_less(first.clone());
    b.body_from_request = Some((6, second.clone()));
    let o = origin(b).await;
    let out = TempFile::new("witness");

    // One connection for this attempt, so each request starts right after the
    // bytes the one before it wrote: the sixth (second version) continues the
    // fifth's (first version) - the case a witness is for. Left to the
    // scheduler, a fast disk had the later requests start at offsets not yet
    // written, so only the end check could see the change (S3 2026-10-21, TEMP
    // on the NVMe: caught at the end with 8 MiB let go - safe, but not this
    // test's mechanism). The restart below is segmented as usual.
    let why = match finish(prepare_with(&o, &out, one_path(), one_connection()).await).await {
        Err(Error::InconsistentSource(why)) => why,
        Err(e) => panic!("the attempt ended for another reason: {e}"),
        Ok(s) => panic!("two versions were published as one file: {:?}", s.integrity),
    };
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    eprintln!("MEASURE witness caught: {why} body_bytes_sent={sent} size={SIZE}");
    assert!(why.contains("two requests received different bytes at offset"), "seen by a witness, not at the end: {why}");
    let at = offset_in(&why);
    // A response's span is recorded when the origin lets go of its body,
    // which can be a moment after the client closed it.
    let deadline = Instant::now() + Duration::from_secs(3);
    while !o.stats().spans().iter().any(|s| s.start <= at && at < s.start + WITNESS) {
        assert!(Instant::now() < deadline, "offset {at} is in the first {WITNESS} bytes of no response: not a witness's");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(sent < SIZE, "seen while the download ran, before the whole file was sent ({sent} of {SIZE})");
    assert!(!out.0.exists(), "the file never took its name");
    let m = out.manifest().await.expect("the rollback is recorded");
    assert_eq!((m.inconsistent_restarts, m.single_stream, m.bytes_committed), (1, false, 0), "first rung: segmented, nothing kept");

    // The first restart: segmented, the version the origin serves now, whole.
    let before = partial_responses(&o);
    let again = prepare(&o, &out, one_path()).await;
    assert_eq!(again.restored_bytes(), 0, "nothing of either version was kept");
    let summary = finish(again).await.unwrap_or_else(|e| panic!("the restart completes: {e}"));
    assert_exact(&summary, &out, &second);
    let ranged = partial_responses(&o) - before;
    let witnessed = summary.integrity.witness_bytes;
    eprintln!("MEASURE witness restart_206s={ranged} witness_bytes={witnessed} spread_bytes={}", summary.integrity.spread_bytes);
    assert!(ranged > 2, "the first restart is segmented, not one stream: {ranged} ranged responses");
    assert_eq!(summary.integrity.consistency, Consistency::Sampled);
    assert!(witnessed > 0 && witnessed <= WITNESS_BUDGET && witnessed % WITNESS == 0, "witness bytes {witnessed}");
    assert_eq!(summary.integrity.spread_bytes, 4 * SAMPLE_WINDOW, "and the four end windows");
}

/// A same-size edit of 4 KiB in no end-check window (and, most likely, in
/// no witness): what a sample cannot promise to see (design §5, limit 1).
/// Whatever is published says `Sampled` — a sample, never "verified" — and
/// a mix any comparison saw is never published.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_no_window_covers_is_published_only_as_sampled() {
    const EDIT: u64 = 5 * MIB + 200 * KIB;
    const EDIT_LEN: u64 = 4 * KIB;
    let edit = EDIT..EDIT + EDIT_LEN;
    assert!(
        spread_windows(SIZE, SAMPLE_WINDOW).iter().all(|(s, l)| s + l <= edit.start || edit.end <= *s),
        "the edit is outside every end-check window"
    );
    let first = Behaviour::pseudo_random(SIZE as usize);
    let mut edited = first.to_vec();
    for b in &mut edited[edit.start as usize..edit.end as usize] {
        *b ^= 0xA5;
    }
    let second = Bytes::from(edited);
    let mut b = validator_less(first.clone());
    b.body_from_request = Some((4, second.clone()));
    let o = origin(b).await;
    let out = TempFile::new("edit");

    match attempt(&o, &out, one_path()).await {
        Err(Error::InconsistentSource(why)) => eprintln!("MEASURE edit caught: {why}"),
        Err(e) => panic!("the attempt ended for another reason: {e}"),
        Ok(summary) => {
            let got = out.read();
            let which = if got == first.as_ref() {
                "first"
            } else if got == second.as_ref() {
                "second"
            } else {
                "a mix"
            };
            eprintln!(
                "MEASURE edit published={which} witness_bytes={} seam_bytes={} spread_bytes={}",
                summary.integrity.witness_bytes, summary.integrity.seam_bytes, summary.integrity.spread_bytes
            );
            assert_eq!(summary.integrity.consistency, Consistency::Sampled, "nothing tells versions apart: a sample, never verified");
            assert_eq!(summary.integrity.spread_bytes, 4 * SAMPLE_WINDOW);
            assert_eq!(summary.per_interface_bytes.values().sum::<u64>(), SIZE);
            assert_eq!(&got[..edit.start as usize], &first[..edit.start as usize], "outside the edit both versions agree");
            assert_eq!(&got[edit.end as usize..], &first[edit.end as usize..]);
        }
    }
}

/// Two WAN paths that reach two edges serving two versions under one
/// identity. Never published as one file: each end-check window is asked
/// over an adapter that did not write it, so the paths are compared
/// directly. The ladder: segmented again, then one stream on the adapter
/// that answered the probe — and the next download still uses both paths.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_paths_serving_two_versions_climb_the_ladder_and_multiwan_stays_on() {
    if !alias_available() {
        eprintln!("skipping: needs the loopback alias {PATH_B}");
        return;
    }
    let a = Behaviour::pseudo_random(SIZE as usize);
    let b_version = another_version(&a, 0x3C);
    let o = origin(two_edges(&a, b_version.clone())).await;
    let out = TempFile::new("paths");

    for rung in 1..=2u8 {
        match attempt(&o, &out, two_paths()).await {
            Err(Error::InconsistentSource(why)) => eprintln!("MEASURE paths attempt={rung}: {why}"),
            Err(e) => panic!("attempt {rung} ended for another reason: {e}"),
            Ok(s) => panic!("attempt {rung}: two paths' versions were published as one file: {:?}", s.integrity),
        }
        assert!(!out.0.exists(), "the file never took its name");
        let m = out.manifest().await.expect("the rollback is recorded");
        assert_eq!((m.inconsistent_restarts, m.single_stream), (rung, rung >= 2), "the ladder after attempt {rung}");
    }

    // The second rung: one stream, on one adapter — the one probed first.
    let summary = attempt(&o, &out, two_paths()).await.unwrap_or_else(|e| panic!("one stream completes: {e}"));
    assert_exact(&summary, &out, &a);
    assert_eq!(adapters_used(&summary), vec![ID_A], "one adapter, path A's version whole");
    assert!(
        matches!(summary.integrity.consistency, Consistency::OneResponse | Consistency::Sampled),
        "{:?}",
        summary.integrity.consistency
    );

    // MultiWAN is this download's only casualty: the next one uses both paths.
    let next = origin(two_edges(&a, a.clone())).await;
    let next_out = TempFile::new("paths-next");
    let s = attempt(&next, &next_out, two_paths()).await.unwrap_or_else(|e| panic!("the next download completes: {e}"));
    assert_exact(&s, &next_out, &a);
    assert!(s.contributing_interfaces() >= 2, "MultiWAN carries the next download: {:?}", s.per_interface_bytes);
}

/// Climb two rungs on two paths serving two versions, then pause the
/// single stream once `at_least` bytes are committed.
async fn one_stream_paused(o: &TestOrigin, out: &TempFile, at_least: u64) {
    for rung in 1..=2 {
        match attempt(o, out, two_paths()).await {
            Err(Error::InconsistentSource(_)) => {}
            other => panic!("attempt {rung}: {:?}", other.map(|s| s.integrity)),
        }
    }
    let session = prepare(o, out, two_paths()).await;
    let handle = session.handle();
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = Instant::now() + Duration::from_secs(60);
    while committed.load(Ordering::Relaxed) < at_least {
        assert!(Instant::now() < until, "the single stream never got going");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    handle.cancel();
    match tokio::time::timeout(Duration::from_secs(60), running).await.expect("the pause ends").unwrap() {
        Err(Error::Cancelled) => {}
        other => panic!("paused: {:?}", other.map(|s| s.integrity)),
    }
    let m = out.manifest().await.expect("the paused stream's manifest");
    assert!(m.single_stream && m.inconsistent_restarts == 2 && m.bytes_committed >= at_least, "{m:?}");
}

/// After the fallback, a pause and a resume on the same path: one adapter
/// still, the bytes on disk kept, and the file exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_stream_paused_after_the_fallback_resumes_on_its_path_exact() {
    if !alias_available() {
        eprintln!("skipping: needs the loopback alias {PATH_B}");
        return;
    }
    let a = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(two_edges(&a, another_version(&a, 0x3C))).await;
    let out = TempFile::new("pause");
    one_stream_paused(&o, &out, 2 * MIB).await;

    let resumed = prepare_with(&o, &out, two_paths(), resuming()).await;
    assert!(resumed.restored_bytes() >= 2 * MIB, "resumed, not started over");
    let summary = finish(resumed).await.unwrap_or_else(|e| panic!("the resumed stream completes: {e}"));
    assert_eq!(out.read(), a.as_ref(), "the file, byte for byte");
    assert_eq!(adapters_used(&summary), vec![ID_A], "still one adapter");
    assert_eq!(summary.integrity.consistency, Consistency::Sampled, "a resume is two responses: sampled at the end");
}

/// After the fallback, a resume whose probe goes over the other path (its
/// adapter first): the bytes on disk are not what that path serves, so the
/// resume check starts over there — the other path's version, whole. Never a
/// mix of the two.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_stream_resumed_over_the_other_path_starts_over_and_never_mixes() {
    if !alias_available() {
        eprintln!("skipping: needs the loopback alias {PATH_B}");
        return;
    }
    let a = Behaviour::pseudo_random(SIZE as usize);
    let b_version = another_version(&a, 0x3C);
    let o = origin(two_edges(&a, b_version.clone())).await;
    let out = TempFile::new("other-path");
    one_stream_paused(&o, &out, 2 * MIB).await;

    // Resuming on weak evidence, as for the same path above: what decides is
    // the sample of the bytes on disk over path B.
    let moved = prepare_with(&o, &out, two_paths_b_first(), resuming()).await;
    assert_eq!(moved.restored_bytes(), 0, "path A's bytes are not resumed over path B");
    let summary = finish(moved).await.unwrap_or_else(|e| panic!("the stream over path B completes: {e}"));
    assert_exact(&summary, &out, &b_version);
    assert_eq!(adapters_used(&summary), vec![ID_B], "one adapter: path B");
}

/// A file that keeps changing: republished during the first attempt, again
/// during the segmented restart, and again while the single stream is cut
/// and continued. The continuation's witness sees the third change, and
/// the ladder ends: not fetched again by itself, nothing left to resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_keeps_changing_ends_the_ladder() {
    let v0 = Behaviour::pseudo_random(SIZE as usize);
    let o = origin(validator_less(v0.clone())).await;
    let out = TempFile::new("changing");

    for (rung, key) in [(1u8, 0x11u8), (2, 0x22)] {
        let before = partial_responses(&o);
        let session = prepare(&o, &out, one_path()).await;
        match finish_switching(&o, session, 3 * MIB, another_version(&v0, key)).await {
            Err(Error::InconsistentSource(why)) => eprintln!("MEASURE changing attempt={rung}: {why}"),
            other => panic!("attempt {rung}: {:?}", other.map(|s| s.integrity)),
        }
        if rung == 2 {
            assert!(partial_responses(&o) - before > 2, "the first restart was segmented");
        }
    }
    assert!(out.manifest().await.is_some_and(|m| m.single_stream && m.inconsistent_restarts == 2));

    // One stream, cut every 2 MiB and continued; the file changes after 1 MiB.
    o.set(|b| b.fail_after_bytes = Some(2 * MIB));
    let session = prepare(&o, &out, one_path()).await;
    match finish_switching(&o, session, MIB, another_version(&v0, 0x33)).await {
        Err(Error::ResourceChanged(why)) => {
            eprintln!("MEASURE changing attempt=3: {why}");
            assert!(why.contains("not fetched again by itself"), "{why}");
        }
        other => panic!("the third detection stops the ladder: {:?}", other.map(|s| s.integrity)),
    }
    assert!(!out.0.exists(), "the file never took its name");
    assert!(out.manifest().await.is_none(), "nothing known to hold two versions is left to resume");
}

/// The end check met with "busy, again in 1 s" twice on one window: waited
/// out (bounded), then compared — `Sampled`, not `Unverified`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_window_during_the_end_check_is_waited_out_and_compared() {
    let body = Behaviour::pseudo_random(SIZE as usize);
    let (s, l) = spread_windows(SIZE, SAMPLE_WINDOW)[1];
    let mut b = validator_less(body.clone());
    b.status_for_exact_ranges = vec![((s, s + l - 1), 503, 2)];
    b.retry_after_secs = Some(1);
    let o = origin(b).await;
    let out = TempFile::new("busy");

    let summary = attempt(&o, &out, one_path()).await.unwrap_or_else(|e| panic!("the download completes: {e}"));
    assert_exact(&summary, &out, &body);
    assert_eq!(answered(&o, 503), 2, "the window was refused twice");
    assert_eq!(summary.integrity.consistency, Consistency::Sampled, "then asked again and compared");
    assert_eq!(summary.integrity.spread_bytes, 4 * SAMPLE_WINDOW);
}

/// Busy on every try (three): the end check gives up and the file is
/// published as before (policy P1, design §6), saying it was not verified
/// and why — never as a pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_origin_busy_through_the_end_check_is_published_as_unverified() {
    let body = Behaviour::pseudo_random(SIZE as usize);
    let (s, l) = spread_windows(SIZE, SAMPLE_WINDOW)[1];
    let mut b = validator_less(body.clone());
    b.status_for_exact_ranges = vec![((s, s + l - 1), 503, 3)];
    b.retry_after_secs = Some(1);
    let o = origin(b).await;
    let out = TempFile::new("busy-through");

    let summary = attempt(&o, &out, one_path()).await.unwrap_or_else(|e| panic!("the download completes: {e}"));
    assert_exact(&summary, &out, &body);
    assert_eq!(answered(&o, 503), 3, "three tries, then no more");
    assert_eq!(summary.integrity.consistency, Consistency::Unverified("busy"));
    assert_eq!(summary.integrity.spread_bytes, 0, "nothing claimed as compared");
}

/// The rollback cannot be saved (the manifest's temporary copy is made a
/// directory while the end check waits out a "busy"; the file is
/// republished in the same moment): the whole resume state goes, so the
/// next attempt restores nothing, and completes with the version served now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollback_that_cannot_be_saved_leaves_nothing_to_resume() {
    let first = Behaviour::pseudo_random(SIZE as usize);
    let second = another_version(&first, 0x5A);
    let (s, l) = spread_windows(SIZE, SAMPLE_WINDOW)[0];
    let mut b = validator_less(first.clone());
    b.status_for_exact_ranges = vec![((s, s + l - 1), 503, 1)];
    b.retry_after_secs = Some(2);
    let o = origin(b).await;
    let out = TempFile::new("rollback");
    let blocker = ResumeStore::for_destination(&out.0).written_paths()[1].to_path_buf();

    let session = prepare(&o, &out, one_path()).await;
    let sabotage = async {
        let t0 = Instant::now();
        while answered(&o, 503) == 0 {
            assert!(t0.elapsed() < Duration::from_secs(60), "the end check never asked");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The main loop and its last checkpoint are over: the next save is
        // the rollback's.
        let second = second.clone();
        o.set(move |b| b.body = second);
        std::fs::create_dir(&blocker).unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(120), async { tokio::join!(session.run(|_| {}), sabotage) })
        .await
        .expect("the attempt ends");
    match result {
        Err(Error::InconsistentSource(why)) => eprintln!("MEASURE rollback: {why}"),
        other => panic!("the end check sees the republish: {:?}", other.map(|s| s.integrity)),
    }
    assert!(!out.0.exists(), "the file never took its name");
    assert!(out.manifest().await.is_none(), "a rollback that could not be saved leaves no resume state");

    std::fs::remove_dir(&blocker).unwrap();
    let again = prepare(&o, &out, one_path()).await;
    assert_eq!(again.restored_bytes(), 0, "nothing of either version was kept");
    let summary = finish(again).await.unwrap_or_else(|e| panic!("the next attempt completes: {e}"));
    assert_exact(&summary, &out, &second);
    assert_eq!(summary.integrity.consistency, Consistency::Sampled);
}

/// Bytes compared at range starts are at most one [`WITNESS`] per response that
/// began past the file's start, and there were some (B-42).
fn assert_only_range_starts(o: &TestOrigin, s: &voltget_core::session::DownloadSummary) {
    let ranges = o.stats().spans().iter().filter(|s| s.start > 0).count() as u64;
    let bytes = s.integrity.witness_bytes;
    assert!(bytes > 0 && bytes <= ranges * WITNESS, "{bytes} witness bytes for {ranges} ranges past the start");
    assert_eq!((s.integrity.spread_bytes, s.integrity.seam_check_bytes), (0, 0), "no window asked for on its own");
}

/// A download with a strong validator: each range's start is compared (B-42),
/// and nothing is asked for on its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_protected_download_compares_only_its_range_starts() {
    let body = Behaviour::pseudo_random(SIZE as usize);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(2 * MIB);
    let o = origin(b).await;
    let out = TempFile::new("protected");
    let summary = attempt(&o, &out, one_path()).await.unwrap_or_else(|e| panic!("the download completes: {e}"));
    assert_exact(&summary, &out, &body);
    assert_only_range_starts(&o, &summary);
    assert_eq!(summary.integrity.consistency, Consistency::ValidatorHeld);
}

/// Many steals, one version: downloads at once from origins that each serve
/// one file, at a pace that makes requests split and give their tails away.
/// Every seam is compared and every file publishes exact — none is taken for
/// two versions. (Verification sprint: a worker that was granted less than it
/// read went on reading, and the next frame's dropped bytes were noted a
/// dropped tail too early, so the end check found "two versions" at a seam.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seams_of_a_file_that_never_changed_are_never_two_versions() {
    // The pace and the session settings the block-integrity tests met it at.
    let cfg = || SessionConfig { telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(100), ..SessionConfig::default() };
    let mut runs = tokio::task::JoinSet::new();
    for k in 0..10u8 {
        runs.spawn(async move {
            let body = another_version(&Behaviour::pseudo_random(SIZE as usize), k.wrapping_mul(37));
            // Half validator-held, half with no validator at all.
            let mut b = if k % 2 == 0 { Behaviour::serving(body.clone()) } else { validator_less(body.clone()) };
            b.throttle_bps = Some(3_000_000);
            let o = origin(b).await;
            let out = TempFile::new(&format!("many-seams-{k}"));
            let summary = finish(prepare_with(&o, &out, one_path(), cfg()).await).await.unwrap_or_else(|e| panic!("download {k} completes: {e}"));
            assert_exact(&summary, &out, &body);
            summary.integrity.seam_bytes
        });
    }
    let mut seams = 0;
    while let Some(r) = runs.join_next().await {
        seams += r.unwrap();
    }
    eprintln!("seam bytes compared across the downloads: {seams}");
}

/// A strong ETag the probe saw that no part repeats, from an origin that
/// ignores `If-Range` (the test origin by default): the `If-Range` sent then
/// proves nothing, so no part is held to the tag. The download is sampled as
/// unprotected (witnesses, the end check), never reported `ValidatorHeld`, and
/// a republish mid-download is caught, never published as one file (O5 side
/// finding, S3 2026-10-21: such parts were counted held because `If-Range` was
/// sent, so nothing compared them).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_strong_etag_no_part_repeats_holds_nothing_because_if_range_was_sent() {
    let first = Behaviour::pseudo_random(SIZE as usize);
    let tagged_on_the_probe_only = |body: Bytes| {
        let mut b = Behaviour::serving(body);
        b.throttle_bps = Some(2 * MIB);
        b.omit_validators_on_ranges = true;
        b
    };

    // One version throughout: complete, exact, and a sample, not held.
    let o = origin(tagged_on_the_probe_only(first.clone())).await;
    let out = TempFile::new("ifrange-unheld");
    let s = attempt(&o, &out, one_path()).await.unwrap_or_else(|e| panic!("the download completes: {e}"));
    assert_exact(&s, &out, &first);
    assert_eq!(s.integrity.consistency, Consistency::Sampled, "no part carried the tag: a sample, never validator-held");
    assert_eq!(s.integrity.spread_bytes, 4 * SAMPLE_WINDOW, "the end check ran");
    drop(out);

    // Republished mid-download under the same tag (every byte different).
    let second = another_version(&first, 0x3C);
    let o = origin(tagged_on_the_probe_only(first.clone())).await;
    let out = TempFile::new("ifrange-republish");
    let session = prepare(&o, &out, one_path()).await;
    match finish_switching(&o, session, 2 * MIB, second.clone()).await {
        Err(Error::InconsistentSource(why)) => eprintln!("MEASURE ifrange-republish caught: {why}"),
        Err(e) => panic!("the attempt ended for another reason: {e}"),
        Ok(s) => panic!("two versions were published as one file ({:?}, exact first {}, exact second {})", s.integrity.consistency, out.read() == first.as_ref(), out.read() == second.as_ref()),
    }
    assert!(!out.0.exists(), "the file never took its name");
}

/// A Last-Modified only the first answer names: no part of the file is held
/// to it (a Last-Modified is never sent as If-Range), so the download is
/// sampled as unprotected — witnesses from the first such part on, the end
/// check — and never reported `ValidatorHeld`. With the header on every part,
/// only its range starts are compared (B-42; review of the Hybrid).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_last_modified_only_the_first_answer_names_is_sampled_not_held() {
    let body = Behaviour::pseudo_random(SIZE as usize);
    let last_modified_only = |omit_on_ranges: bool| {
        let mut b = Behaviour::serving(body.clone());
        b.etag = None;
        b.throttle_bps = Some(2 * MIB);
        b.omit_validators_on_ranges = omit_on_ranges;
        b
    };

    let o = origin(last_modified_only(false)).await;
    let out = TempFile::new("lm-held");
    let held = attempt(&o, &out, one_path()).await.unwrap_or_else(|e| panic!("the download completes: {e}"));
    assert_exact(&held, &out, &body);
    assert_eq!(held.integrity.consistency, Consistency::ValidatorHeld, "every part carried the Last-Modified");
    assert_only_range_starts(&o, &held);
    drop(out);

    let o = origin(last_modified_only(true)).await;
    let out = TempFile::new("lm-unheld");
    let s = attempt(&o, &out, one_path()).await.unwrap_or_else(|e| panic!("the download completes: {e}"));
    assert_exact(&s, &out, &body);
    let witnessed = s.integrity.witness_bytes;
    eprintln!("MEASURE unheld witness_bytes={witnessed} spread_bytes={} 206s={}", s.integrity.spread_bytes, partial_responses(&o));
    assert_eq!(s.integrity.consistency, Consistency::Sampled, "held to nothing: a sample, never validator-held");
    assert_eq!(s.integrity.spread_bytes, 4 * SAMPLE_WINDOW, "the end check ran");
    // Those of the ranges asked for before the first part showed it held to
    // nothing are range starts (B-42), not the budget's.
    let ranges = o.stats().spans().iter().filter(|s| s.start > 0).count() as u64;
    assert!(witnessed <= WITNESS_BUDGET && witnessed <= ranges * WITNESS, "witness bytes {witnessed} for {ranges} ranges");
}
