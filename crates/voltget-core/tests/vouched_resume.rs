// SPDX-License-Identifier: AGPL-3.0-only
//! A source vouched for by the caller resumes only while it is still what it
//! was vouched for as (O-NET-D5).
//!
//! The App API vouches for a mirror on evidence the engine cannot see (a
//! content fingerprint, a size and date the user confirmed, a checksum) and
//! keeps that across restarts. A vouched resume accepts the same size under a
//! validator other than the first source's; it must not accept a validator
//! other than the one the mirror itself showed when it was vouched for: that
//! is a new version of the same size, and joining its bytes to the old ones
//! makes a file that is neither.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::probe::Validator;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
const SIZE: usize = 16 * MIB as usize;
const KEY: &str = "https://downloads.example/file.bin";

fn iface() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(983),
        ipv6_if_index: 983,
        name: "VouchLink".into(),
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
        Self(std::env::temp_dir().join(format!("voltget-vouched-{tag}-{}.bin", std::process::id())))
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

fn origin(body: bytes::Bytes, etag: &str) -> Behaviour {
    let mut b = Behaviour::serving(body);
    b.etag = Some(etag.into());
    b.last_modified = None;
    b.origin_capacity_bps = Some(4 * MIB);
    b
}

/// A third of the file from the first source, then the run is cut off.
async fn partial(first: &TestOrigin, out: &TempFile) {
    let mut req = DownloadRequest::new(first.file_url(), &out.0).unwrap();
    req.resume_key = Some(KEY.into());
    let session = DownloadSession::prepare(req, SessionConfig::default(), iface()).await.unwrap();
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let run = tokio::spawn(async move { session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)).await });
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while committed.load(Ordering::Relaxed) < 4 * MIB {
        assert!(std::time::Instant::now() < deadline, "the first run never got far");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    run.abort();
    let _ = run.await;
}

async fn from_mirror(mirror: &TestOrigin, out: &TempFile, vouched_validator: Option<Validator>) -> u64 {
    let mut req = DownloadRequest::new(mirror.file_url(), &out.0).unwrap();
    req.resume_key = Some(KEY.into());
    req.identity_vouched = true;
    req.vouched_validator = vouched_validator;
    let session = DownloadSession::prepare(req, SessionConfig::default(), iface()).await.unwrap();
    let restored = session.restored_bytes();
    session.run(|_| {}).await.expect("the download completes");
    restored
}

/// The mirror was vouched for while it showed `"m-1"`; it now serves another
/// file of the same size under `"m-2"`. The download starts over and is that
/// file, whole, not the first source's bytes with the new version's after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vouched_mirror_that_changed_since_is_not_resumed_from() {
    let body = Behaviour::pseudo_random(SIZE);
    let other: bytes::Bytes = body.iter().map(|b| b ^ 0x5a).collect::<Vec<u8>>().into();
    let first = TestOrigin::start(origin(body.clone(), "\"first\"")).await.unwrap();
    let out = TempFile::new("changed");
    partial(&first, &out).await;
    let mirror = TestOrigin::start(origin(other.clone(), "\"m-2\"")).await.unwrap();
    from_mirror(&mirror, &out, Some(Validator::Strong("\"m-1\"".into()))).await;
    let file = std::fs::read(&out.0).unwrap();
    assert_eq!(file.len(), SIZE);
    assert!(file == other.as_ref(), "a vouched mirror's new version was joined to the old bytes");
}

/// The same mirror, unchanged since it was vouched for (`"m-1"` then and
/// now): the bytes on disk are kept and the file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vouched_mirror_that_is_unchanged_is_resumed_from() {
    let body = Behaviour::pseudo_random(SIZE);
    let first = TestOrigin::start(origin(body.clone(), "\"first\"")).await.unwrap();
    let out = TempFile::new("same");
    partial(&first, &out).await;
    let mirror = TestOrigin::start(origin(body.clone(), "\"m-1\"")).await.unwrap();
    let restored = from_mirror(&mirror, &out, Some(Validator::Strong("\"m-1\"".into()))).await;
    assert!(restored >= 2 * MIB, "the bytes on disk were kept: {restored}");
    assert!(std::fs::read(&out.0).unwrap() == body.as_ref(), "the resumed file is exact");
}
