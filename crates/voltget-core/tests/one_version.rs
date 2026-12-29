// SPDX-License-Identifier: AGPL-3.0-only
//! One version of the file, never two under one identity (IDM-REA feature 1).
//!
//! An origin with nothing to tell one version of its file from another — no
//! ETag, no Last-Modified, no digest — replaced the file mid-download with
//! another of the same length. Every response was a valid 206 of the right
//! size, so the segmented download finished as a mix of both. Now, before
//! the file takes its name, such a download fetches a spread of windows
//! again (the start, which was fetched first, and each quarter) and compares
//! them with what it wrote; a difference lets every byte go, and a bounded
//! ladder decides the next attempt: segmented the first time, one stream the
//! second (one response being one version), and the third time it stops. A
//! detected mix is never published; what goes undetected is a sample's limit
//!.
//! A download with a strong validator (held to it on every response) or a
//! digest costs nothing more.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{ConnectionPermits, Consistency, DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::Error;
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const SIZE: u64 = 8 * MIB;

fn iface(if_index: u32) -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: "OneVersionEthernet".to_string(),
        description: "synthetic test adapter".to_string(),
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
        Self(std::env::temp_dir().join(format!("voltget-onever-{tag}-{}.bin", std::process::id())))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// An origin that names no validator at all, at 2 MiB/s a connection.
async fn validator_less(body: Bytes) -> Arc<TestOrigin> {
    let mut b = Behaviour::serving(body);
    b.etag = None;
    b.last_modified = None;
    b.throttle_bps = Some(2 * MIB);
    Arc::new(TestOrigin::start(b).await.unwrap())
}

/// The same length, every byte different.
fn another_version(body: &Bytes) -> Bytes {
    Bytes::from(body.iter().map(|b| b ^ 0x5A).collect::<Vec<u8>>())
}

fn partial_responses(o: &TestOrigin) -> usize {
    o.stats().requests().iter().filter(|r| r.status == 206).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_validator_less_file_replaced_mid_download_is_caught_and_fetched_again_whole() {
    let first = Behaviour::pseudo_random(SIZE as usize);
    let second = another_version(&first);
    let o = validator_less(first.clone()).await;
    let out = TempFile::new("replaced");

    let session = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), quick(), iface(5301)).await.unwrap();
    let replace = async {
        let t0 = Instant::now();
        while o.stats().body_bytes_sent.load(Ordering::Relaxed) < 3 * MIB {
            assert!(t0.elapsed() < Duration::from_secs(30), "the download never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Republished under the same (absent) validators and the same length.
        let second = second.clone();
        o.set(move |b| b.body = second);
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(120), async { tokio::join!(session.run(|_| {}), replace) })
        .await
        .expect("the first attempt ends");
    match result {
        Err(Error::InconsistentSource(why)) => eprintln!("first attempt: {why}"),
        Err(e) => panic!("the first attempt ended for another reason: {e}"),
        Ok(_) => {
            let got = std::fs::read(&out.0).unwrap();
            panic!(
                "a mix of two versions was published (first version: {}, second: {})",
                got == first.as_ref(),
                got == second.as_ref()
            );
        }
    }
    assert!(!out.0.exists(), "the file never took its name");

    // The next attempt: every byte was let go, and the first restart is
    // segmented as usual (the ladder: one stream only the second time) —
    // the version the origin serves now, whole.
    let before = partial_responses(&o);
    let again = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), quick(), iface(5301)).await.unwrap();
    assert_eq!(again.restored_bytes(), 0, "nothing of either version was kept");
    let summary = tokio::time::timeout(Duration::from_secs(120), again.run(|_| {}))
        .await
        .expect("the second attempt ends")
        .unwrap_or_else(|e| panic!("the second attempt completes: {e}"));
    assert_eq!(std::fs::read(&out.0).unwrap(), second.as_ref(), "the file is the version the origin serves now, whole");
    let ranged = partial_responses(&o) - before;
    eprintln!(
        "MEASURE replaced second_attempt_206s={ranged} spread_bytes={} seam_bytes={} witness_bytes={}",
        summary.integrity.spread_bytes, summary.integrity.seam_bytes, summary.integrity.witness_bytes
    );
    assert!(ranged > 2, "the first restart is segmented, Volt Boost intact: {ranged} ranged responses");
    assert_eq!(summary.integrity.consistency, Consistency::Sampled);
    assert_eq!(summary.per_interface_bytes.values().sum::<u64>(), SIZE, "every byte credited once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unchanged_validator_less_file_costs_four_windows_and_publishes() {
    let body = Behaviour::pseudo_random(SIZE as usize);
    let o = validator_less(body.clone()).await;
    let out = TempFile::new("unchanged");
    let session = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), quick(), iface(5302)).await.unwrap();
    let summary = tokio::time::timeout(Duration::from_secs(120), session.run(|_| {}))
        .await
        .expect("the download ends")
        .unwrap_or_else(|e| panic!("the download completes: {e}"));
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    eprintln!(
        "MEASURE unchanged spread_bytes={} seam_bytes={} body_bytes_sent={sent} size={SIZE}",
        summary.integrity.spread_bytes, summary.integrity.seam_bytes
    );
    assert_eq!(summary.integrity.spread_bytes, 4 * 64 * KIB, "the four spread windows, compared");
    assert_eq!(summary.integrity.consistency, Consistency::Sampled, "a sample, not a proof");
    let w = summary.integrity.witness_bytes;
    assert!(w <= 512 * KIB && w % (16 * KIB) == 0, "boundary witnesses within their budget: {w}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_with_a_strong_validator_is_not_fetched_again() {
    let body = Behaviour::pseudo_random(SIZE as usize);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(2 * MIB);
    let o = Arc::new(TestOrigin::start(b).await.unwrap());
    let out = TempFile::new("strong");
    let session = DownloadSession::prepare(DownloadRequest::new(o.file_url(), &out.0).unwrap(), quick(), iface(5303)).await.unwrap();
    let summary = tokio::time::timeout(Duration::from_secs(120), session.run(|_| {}))
        .await
        .expect("the download ends")
        .unwrap_or_else(|e| panic!("the download completes: {e}"));
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    eprintln!("MEASURE strong spread_bytes={} seam_bytes={}", summary.integrity.spread_bytes, summary.integrity.seam_bytes);
    assert_eq!(summary.integrity.spread_bytes, 0, "held to its ETag on every response: nothing fetched again");
    // Only the 16 KiB at most each range past the file's start is compared on (B-42),
    // in its own request; nothing asked for before publishing.
    let ranges = o.stats().spans().iter().filter(|s| s.start > 0).count() as u64;
    let w = summary.integrity.witness_bytes;
    assert!(w <= ranges * 16 * KIB, "{w} bytes compared at {ranges} range starts");
    assert_eq!(summary.integrity.seam_check_bytes, 0, "no window of its own");
    assert_eq!(summary.integrity.consistency, Consistency::ValidatorHeld);
}
