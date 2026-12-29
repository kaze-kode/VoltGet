// SPDX-License-Identifier: AGPL-3.0-only
//! A range served from the wrong offset (BACKLOG B-42).
//!
//! A 206 can name exactly the range asked, under the download's strong ETag, with the right length, and carry the
//! bytes of another offset of the same version: a cache or proxy that mixes up its slices. Every header is right, so
//! nothing the response says shows it, and the block checks compare the disk only with what was written. Each range
//! past the file's start is asked from up to 16 KiB early, and those bytes are compared with what the range before it wrote,
//! at once or as soon as that is there (B-42); a difference that is not a one-byte shift stops the download as two
//! versions of the file (`InconsistentSource`), and nothing is published.
//!
//! What the check costs is printed by `a_normal_ranged_download_is_exact_and_asks_for_no_request_more`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{opening_bytes, DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const LEN: usize = 24 * 1024 * 1024;

fn iface() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(983),
        ipv6_if_index: 983,
        name: "MisplacedRangeLink".into(),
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
        Self(std::env::temp_dir().join(format!("voltget-mr-{tag}-{}-{n}.bin", std::process::id())))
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
    b.throttle_bps = Some(8_000_000);
    assert!(b.etag.as_deref().is_some_and(|e| e.starts_with('"')), "a strong validator: the case B-42 is about");
    (b, body)
}

async fn download(tag: &str, b: Behaviour, connections: usize) -> (TestOrigin, TempFile, voltget_core::Result<voltget_core::session::DownloadSummary>) {
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new(tag);
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg(connections), iface()).await.unwrap();
    let ran = tokio::time::timeout(Duration::from_secs(120), session.run(|_| {})).await.expect("ended in time");
    (origin, out, ran)
}

/// A stop as two versions of the file, and no file at the name: never a finished file that is not the origin's.
fn assert_stopped_unpublished(tag: &str, out: &TempFile, ran: &voltget_core::Result<voltget_core::session::DownloadSummary>) {
    assert!(matches!(ran, Err(voltget_core::Error::InconsistentSource(_))), "{tag}: a visible stop, not a finished download: {ran:?}");
    assert!(!out.0.exists(), "{tag}: nothing published");
}

/// A range in the middle of the file, its bytes from 4103 places further on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_middle_range_from_another_offset_is_never_published() {
    let (mut b, _) = origin_behaviour();
    b.misplace_nth = Some((2, 4_103));
    let (origin, out, ran) = download("middle", b, 4).await;
    assert!(origin.behaviour_snapshot().misplace_nth.is_none(), "the origin never misplaced a range: the test shows nothing");
    assert_stopped_unpublished("middle", &out, &ran);
}

/// The range that ends the file, its bytes from 64 KiB and 3 places earlier: no request goes on from its end, so
/// only its own start can show it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_last_range_from_another_offset_is_caught_before_publishing() {
    let (mut b, _) = origin_behaviour();
    b.misplace_last = Some(-(64 * 1024 + 3));
    let (origin, out, ran) = download("last", b, 4).await;
    assert!(origin.behaviour_snapshot().misplace_last.is_none(), "the origin never misplaced the last range: the test shows nothing");
    assert_stopped_unpublished("last", &out, &ran);
}

/// Nothing misplaced: the file is the origin's, every request was a worker's, and each range past the start asked for
/// `opening_bytes` before it and no more (printed: the check's cost).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_normal_ranged_download_is_exact_and_asks_for_no_request_more() {
    let (b, body) = origin_behaviour();
    let (origin, out, ran) = download("normal", b, 4).await;
    let summary = ran.unwrap_or_else(|e| panic!("normal: the download stopped: {e}"));
    assert!(std::fs::read(&out.0).unwrap() == body[..], "normal: the file is the origin's");
    let spans = origin.stats().spans();
    let i = &summary.integrity;
    assert_eq!(spans.len() as u64, summary.boost.transfer.range_requests, "normal: no request but the workers'");
    assert_eq!(i.seam_checks, 0, "normal: nothing asked for before publishing: {i:?}");
    let past_the_start = spans.iter().filter(|s| s.start > 0).count() as u64;
    assert!(past_the_start >= 3, "normal: four connections took a range each");
    assert_eq!(i.witness_bytes, past_the_start * opening_bytes(LEN as u64), "normal: the bytes before each range, once: {i:?}");
    println!("cost: {} requests, {} bytes compared at {past_the_start} range starts, for {LEN}", spans.len(), i.witness_bytes);
}
