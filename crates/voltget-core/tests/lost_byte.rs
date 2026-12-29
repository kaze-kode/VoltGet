// SPDX-License-Identifier: AGPL-3.0-only
//! Damaged response bodies, then a cut (round 107, P0, BACKLOG B-28).
//!
//! On an Android emulator an abrupt restart left a finished file with three stretches of 56 to 115 KB, each holding
//! the right bytes one place early (file[p] == origin[p + 1]): what a response whose body lost one byte and was then
//! cut writes. Every 206 is checked to start where it was asked to, and every write lands at the offset its bytes
//! were counted to; but a strong validator names the origin's file, it does not vouch for the bytes that arrived, and
//! the block checks compare the disk only with what was written. Here the test origin loses (or repeats) exactly one
//! byte of one response, its Content-Length unchanged, and cuts that response a little later. The finished file must
//! be the origin's whatever happened in between: a cut, a crash, a resume.
//!
//! What the check costs is printed by `the_check_costs_a_witness_per_cut`: no request more while the download runs,
//! 16 KiB more per cut, and one small request before publishing per seam no request went on from.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const LEN: usize = 24 * 1024 * 1024;

fn iface() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(982),
        ipv6_if_index: 982,
        name: "LostByteLink".into(),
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
        Self(std::env::temp_dir().join(format!("voltget-lb-{tag}-{}-{n}.bin", std::process::id())))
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

fn cfg(connections: usize) -> SessionConfig {
    SessionConfig { telemetry_interval: Duration::from_millis(100), pin_connections: Some(connections), ..SessionConfig::default() }
}

fn origin_behaviour() -> (Behaviour, bytes::Bytes) {
    let body = Behaviour::pseudo_random(LEN);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(4_000_000);
    assert!(b.etag.as_deref().is_some_and(|e| e.starts_with('"')), "a strong validator, as on the emulator");
    (b, body)
}

/// The finished file against the origin's body: `None` when exact, else (first differing offset, differing bytes,
/// whether the stretch is the origin's one place early, one place late).
fn differs(file: &[u8], body: &[u8]) -> Option<(usize, usize, bool, bool)> {
    let first = file.iter().zip(body).position(|(a, b)| a != b)?;
    let n = file.iter().zip(body).filter(|(a, b)| a != b).count();
    let early = file.get(first..first + 64).zip(body.get(first + 1..first + 65)).is_some_and(|(a, b)| a == b);
    let late = first > 0 && file.get(first..first + 64).zip(body.get(first - 1..first + 63)).is_some_and(|(a, b)| a == b);
    Some((first, n, early, late))
}

fn assert_exact(tag: &str, out: &TempFile, body: &[u8]) {
    let file = std::fs::read(&out.0).unwrap();
    assert_eq!(file.len(), body.len(), "{tag}: length");
    if let Some((at, n, early, late)) = differs(&file, body) {
        panic!("{tag}: published a wrong file: {n} bytes differ from offset {at} (one place early: {early}, late: {late})");
    }
}

fn sent(origin: &TestOrigin) -> u64 {
    origin.stats().spans().iter().map(|s| s.end - s.start).sum()
}

async fn run(tag: &str, b: Behaviour, body: &[u8], connections: usize) -> TestOrigin {
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new(tag);
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg(connections), iface()).await.unwrap();
    let summary = tokio::time::timeout(Duration::from_secs(120), session.run(|_| {})).await.expect("finished in time");
    let snap = origin.behaviour_snapshot();
    assert!(snap.lose_byte_then_cut.is_none() && snap.repeat_byte_then_cut.is_none(), "{tag}: the origin never damaged its response: the test shows nothing");
    summary.unwrap_or_else(|e| panic!("{tag}: the download stopped: {e}"));
    assert_exact(tag, &out, body);
    origin
}

/// The lost byte far from the cut: most of the cut response after it is one place early.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_byte_lost_mid_response_never_makes_a_wrong_file() {
    let (mut b, body) = origin_behaviour();
    b.lose_byte_then_cut = Some((5 * 1024 * 1024 + 12_345, 96 * 1024));
    run("mid", b, &body, 2).await;
}

/// The lost byte in the last bytes before the cut, inside what a witness of the seam compares.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_byte_lost_just_before_the_cut_never_makes_a_wrong_file() {
    let (mut b, body) = origin_behaviour();
    b.lose_byte_then_cut = Some((13 * 1024 * 1024 + 777, 4 * 1024));
    run("late", b, &body, 4).await;
}

/// A byte sent twice: the rest of the cut response one place late.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_byte_repeated_mid_response_never_makes_a_wrong_file() {
    let (mut b, body) = origin_behaviour();
    b.repeat_byte_then_cut = Some((7 * 1024 * 1024 + 4_321, 300 * 1024));
    run("repeat", b, &body, 2).await;
}

/// The byte lost, the process gone before the response ends (as at the emulator's reboot), and a new run resumes
/// from what was on record: the damaged bytes are restored as written, and only the seam they end at can show it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_byte_lost_before_a_crash_never_makes_a_wrong_file() {
    let (mut b, body) = origin_behaviour();
    let lose_at = 3 * 1024 * 1024 + 99;
    // Not cut by the origin: the response goes on one place early until the crash.
    b.lose_byte_then_cut = Some((lose_at, 64 * 1024 * 1024));
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("crash");
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg(2), iface()).await.unwrap();
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = Instant::now() + Duration::from_secs(60);
    while origin.behaviour_snapshot().lose_byte_then_cut.is_some() || committed.load(Ordering::Relaxed) < 12 * 1024 * 1024 {
        assert!(Instant::now() < until, "the damaged response never got under way");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    running.abort();
    let _ = running.await;
    let until = Instant::now() + Duration::from_secs(10);
    while origin.stats().active_responses.load(Ordering::Relaxed) > 0 {
        assert!(Instant::now() < until, "the origin kept sending");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let again = DownloadSession::prepare(req, cfg(2), iface()).await.unwrap();
    println!("crash: restored {} bytes", again.restored_bytes());
    tokio::time::timeout(Duration::from_secs(120), again.run(|_| {})).await.expect("finished in time").expect("finished");
    assert_exact("crash", &out, &body);
}

/// Two bytes lost under the same strong ETag: no one-byte shift explains the difference at the seam, so it is not
/// patched as damage on the way. The download stops, visibly, as for two versions of the file: nothing published,
/// nothing that looks finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_bytes_lost_stop_the_download_and_publish_nothing() {
    let (mut b, _body) = origin_behaviour();
    b.lose_byte_then_cut = Some((9 * 1024 * 1024 + 4_444, 96 * 1024));
    b.lose_count = 2;
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("two");
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg(2), iface()).await.unwrap();
    let ran = tokio::time::timeout(Duration::from_secs(120), session.run(|_| {})).await.expect("ended in time");
    assert!(origin.behaviour_snapshot().lose_byte_then_cut.is_none(), "the origin never damaged its response: the test shows nothing");
    assert!(matches!(ran, Err(voltget_core::Error::InconsistentSource(_))), "a visible stop, not a finished download: {ran:?}");
    assert!(!out.0.exists(), "nothing published");
}

/// What the check costs (printed for the round's report): a clean download against one whose every response is cut
/// 2 MiB in with nothing lost (a flaky link). Both files exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_check_costs_a_witness_per_cut() {
    let (b, body) = origin_behaviour();
    let clean = run("clean", b, &body, 2).await;
    let (clean_requests, clean_sent) = (clean.stats().total_requests.load(Ordering::Relaxed), sent(&clean));

    let (mut b, body) = origin_behaviour();
    b.reset_every = Some((1, 2 * 1024 * 1024));
    let cut = run("cut", b, &body, 2).await;
    let (cut_requests, cut_sent) = (cut.stats().total_requests.load(Ordering::Relaxed), sent(&cut));
    println!(
        "cost: clean {clean_requests} requests, {clean_sent} bytes sent for {LEN}; every response cut 2 MiB in: {cut_requests} requests, {cut_sent} bytes sent ({} over the file)",
        cut_sent.saturating_sub(LEN as u64)
    );
}
