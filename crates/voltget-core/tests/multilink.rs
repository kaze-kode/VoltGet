// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end tests for segmented multi-link downloading.
//!
//! # How multiple "interfaces" are simulated
//!
//! Most of these tests bind each client to a different loopback alias
//! (127.0.0.1, 127.0.0.2, ...). Those are real, distinct source addresses and
//! real, separately-bound sockets, and the test origin records the source
//! address of every connection — so the evidence that N adapters were used
//! comes from the *server*, not from a counter the client kept about itself.
//!
//! What this does **not** prove is that two physically distinct NICs aggregate
//! bandwidth; every loopback alias rides the same virtual adapter. That claim
//! needs two real links and is covered by the `real_nic` test below, which is
//! ignored by default because it depends on the machine's network state.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::RequestContext;
use voltget_core::probe::RangeSupport;
use voltget_core::resume::ResumeStore;
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::Error;
use voltget_testserver::{Behaviour, TestOrigin};

/// Build a synthetic adapter that sources from `ip`.
///
/// `if_index` is only an identity for the scheduler here; the binding that
/// matters is the source address, which is applied for real.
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

/// Whether this host lets us bind the loopback aliases the multi-adapter tests
/// rely on.
///
/// Windows and most Linux hosts hand out all of 127.0.0.0/8, but some container
/// and CI images only configure 127.0.0.1. Without this check those
/// environments would fail deep inside a connect timeout with no hint as to
/// why, so it is worth answering the question up front.
fn alias_bindable(ip: &str) -> bool {
    use std::net::{SocketAddr, TcpListener};
    let addr: SocketAddr = format!("{ip}:0").parse().expect("valid test address");
    TcpListener::bind(addr).is_ok()
}

fn loopback_aliases_available() -> bool {
    alias_bindable("127.0.0.2") && alias_bindable("127.0.0.3")
}

/// Two adapters, degrading to a single source address where aliases are not
/// available.
///
/// Tests that merely want two workers still run on such a host; the ones that
/// *assert* multi-adapter behaviour gate on [`loopback_aliases_available`]
/// instead, so a missing alias shows up as a clear skip rather than a confusing
/// assertion failure.
fn two_ifaces() -> Vec<Arc<NetInterface>> {
    let second = if alias_bindable("127.0.0.2") {
        "127.0.0.2"
    } else {
        "127.0.0.1"
    };
    vec![
        loopback_iface(901, "TestLinkA", "127.0.0.1"),
        loopback_iface(902, "TestLinkB", second),
    ]
}

fn three_ifaces() -> Vec<Arc<NetInterface>> {
    let mut v = two_ifaces();
    let third = if alias_bindable("127.0.0.3") {
        "127.0.0.3"
    } else {
        "127.0.0.1"
    };
    v.push(loopback_iface(903, "TestLinkC", third));
    v
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "voltget-it-{}-{}-{}.bin",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        Self(p)
    }
    fn path(&self) -> &PathBuf {
        &self.0
    }
    /// Where an unfinished download is written.
    fn part(&self) -> PathBuf {
        voltget_core::partial::part_path(&self.0)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.part());
        // The manifest, its backup and the temporary copy a save goes
        // through: the backup outlived the test until this took it too.
        let store = ResumeStore::for_destination(&self.0);
        for p in store.written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Small config so tests exercise many chunks quickly.
fn fast_config() -> SessionConfig {
    let mut cfg = SessionConfig::default();
    cfg.chunk_policy.min_chunk = 8 * 1024;
    cfg.chunk_policy.max_chunk = 64 * 1024;
    cfg.chunk_policy.tail_threshold = 64 * 1024;
    cfg.chunk_policy.target_chunk_duration = Duration::from_millis(200);
    cfg.min_steal_bytes = 4 * 1024;
    cfg.telemetry_interval = Duration::from_millis(50);
    cfg.checkpoint_interval = Duration::from_millis(100);
    cfg
}

// ── 1. A well-behaved ranged origin ────────────────────────────────────────

#[tokio::test]
async fn ranged_download_produces_a_byte_exact_file() {
    let body = Behaviour::pseudo_random(512 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let out = TempFile::new("exact");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    assert_eq!(session.range_support(), RangeSupport::Supported);

    let summary = session.run(|_| {}).await.unwrap();

    assert_eq!(summary.total_bytes, body.len() as u64);
    let got = std::fs::read(out.path()).unwrap();
    assert_eq!(got.len(), body.len());
    assert_eq!(got, body.as_ref(), "downloaded bytes differ from the origin's");
}

#[tokio::test]
async fn multiple_source_addresses_really_reach_the_origin() {
    if !loopback_aliases_available() {
        eprintln!("skipping: this host does not provide loopback aliases (127.0.0.2/3)");
        return;
    }
    // Server-side evidence: the origin counts distinct client source addresses.
    // Above `SMALL_FILE_BYTES`: a smaller file is deliberately fetched on one
    // adapter, see `a_small_file_uses_one_adapter`.
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let out = TempFile::new("sources");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), three_ifaces())
        .await
        .unwrap();
    let summary = session.run(|_| {}).await.unwrap();

    let sources = origin.stats().sources();
    assert!(
        sources.len() >= 2,
        "expected several client source addresses at the origin, saw {sources:?}"
    );
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());

    // And the client's own accounting must agree that more than one link worked.
    assert!(
        summary.contributing_interfaces() >= 2,
        "per-interface bytes: {:?}",
        summary.per_interface_bytes
    );
}

/// Below `SMALL_FILE_BYTES` the other adapters would spend longer on their
/// handshakes than the file takes, so one adapter fetches it — the one that
/// answered the probe — and the result says why.
#[tokio::test]
async fn a_small_file_uses_one_adapter() {
    if !loopback_aliases_available() {
        eprintln!("skipping: this host does not provide loopback aliases (127.0.0.2/3)");
        return;
    }
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let out = TempFile::new("small-one-adapter");
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), three_ifaces()).await.unwrap();
    let summary = session.run(|_| {}).await.unwrap();

    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    assert_eq!(summary.contributing_interfaces(), 1, "{:?}", summary.per_interface_bytes);
    assert_eq!(origin.stats().peak_concurrency(), 1);
    assert_eq!(
        summary.single_link_reason.as_deref(),
        Some("Small enough that one connection is fastest")
    );
}

#[tokio::test]
async fn sha256_is_verified_when_supplied() {
    use sha2::{Digest, Sha256};
    let body = Behaviour::pseudo_random(256 * 1024);
    let expected = hex::encode(Sha256::digest(&body));
    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let out = TempFile::new("sha");

    let mut req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    req.expected_sha256 = Some(expected.clone());
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(summary.sha256.as_deref(), Some(expected.as_str()));
}

#[tokio::test]
async fn a_wrong_expected_hash_fails_the_download() {
    let body = Behaviour::pseudo_random(64 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body)).await.unwrap();
    let out = TempFile::new("badsha");

    let mut req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    req.expected_sha256 = Some("00".repeat(32));
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    let err = session.run(|_| {}).await.unwrap_err();
    assert!(matches!(err, Error::Integrity(_)), "got {err:?}");
}

// ── 2. Origin ignores Range ────────────────────────────────────────────────

#[tokio::test]
async fn origin_ignoring_range_falls_back_to_a_single_stream() {
    let body = Behaviour::pseudo_random(300 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.support_ranges = false;
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("norange");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();

    // The engine must notice, not pretend.
    assert_eq!(session.range_support(), RangeSupport::IgnoresRange);
    let summary = session.run(|_| {}).await.unwrap();

    // The file is still correct — we just did not aggregate.
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    // And the reason is stated, not hidden.
    let reason = summary
        .single_link_reason
        .clone()
        .expect("a reason must be reported");
    assert!(
        reason.contains("does not support resumable byte-range"),
        "unhelpful reason: {reason}"
    );
    assert_eq!(summary.contributing_interfaces(), 1);
}

#[tokio::test]
async fn ranges_are_used_even_when_accept_ranges_is_not_advertised() {
    // Origins that support ranges without the header are common; trusting the
    // header alone would needlessly drop to one link.
    let body = Behaviour::pseudo_random(256 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.advertise_accept_ranges = false;
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("noadvert");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    assert_eq!(session.range_support(), RangeSupport::Supported);
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

// ── 3. Misbehaving Content-Range ───────────────────────────────────────────

#[tokio::test]
async fn a_wrong_content_range_is_refused_rather_than_written() {
    let body = Behaviour::pseudo_random(256 * 1024);
    let mut b = Behaviour::serving(body);
    // Every ranged response claims to be the first 1024 bytes, whatever was
    // asked for. Writing these at the requested offset would corrupt the file.
    b.content_range_override = Some("bytes 0-1023/262144".to_string());
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("badcr");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let cfg = fast_config();
    let session = DownloadSession::prepare(req, cfg, two_ifaces()).await;

    // Either the probe rejects it, or the download fails — never silent success.
    match session {
        Err(e) => assert!(
            matches!(e, Error::ContentRangeMismatch { .. }),
            "unexpected probe error {e:?}"
        ),
        Ok(s) => {
            let err = s.run(|_| {}).await.unwrap_err();
            assert!(
                matches!(err, Error::ContentRangeMismatch { .. } | Error::Integrity(_)),
                "a bogus Content-Range must not produce a completed file, got {err:?}"
            );
        }
    }
}

// ── 4. The resource changes mid-download ───────────────────────────────────

#[tokio::test]
async fn resume_refuses_a_changed_etag() {
    let body = Behaviour::pseudo_random(400 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let out = TempFile::new("etag");

    // Leave a manifest behind from a partial first attempt.
    {
        let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
        let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
            .await
            .unwrap();
        // Cancel almost immediately by running with a tiny budget.
        let handle = tokio::spawn(async move { session.run(|_| {}).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = handle.await;
    }

    // The origin republishes a different file of the same length.
    origin.set(|b| {
        b.body = Behaviour::pseudo_random(400 * 1024);
        b.etag = Some("\"v2\"".to_string());
    });

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    // Restarting from zero is the correct response; reusing the old ranges
    // would splice two different files together.
    assert_eq!(
        session.restored_bytes(),
        0,
        "must not reuse ranges from a different version of the file"
    );
}

#[tokio::test]
async fn resume_reuses_progress_when_the_etag_is_unchanged() {
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(400_000); // slow enough to interrupt mid-flight
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("resume");

    {
        let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
        let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
            .await
            .unwrap();
        let handle = tokio::spawn(async move { session.run(|_| {}).await });
        tokio::time::sleep(Duration::from_millis(600)).await;
        handle.abort();
        let _ = handle.await;
    }

    // Second attempt sees the manifest and continues.
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    let restored = session.restored_bytes();
    assert!(restored > 0, "nothing was recovered from the first attempt");
    assert!(restored < body.len() as u64, "the first attempt should not have finished");

    origin.set(|b| b.throttle_bps = None);
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(summary.total_bytes, body.len() as u64);
    assert_eq!(
        std::fs::read(out.path()).unwrap(),
        body.as_ref(),
        "resumed file must be byte-identical"
    );
}

/// A debrid provider signs a fresh link for the same file every time it is
/// asked. Keyed on a resume key rather than the link, the next attempt
/// resumes, and the resume file never records the signed link.
#[tokio::test]
async fn a_resume_key_resumes_across_a_changed_link_and_never_records_the_link() {
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(400_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("resumekey");
    let signed = |n: u32| format!("{}?sig=SECRET{n}", origin.file_url());
    let key = "debrid:https://hoster.example/f/abc".to_string();

    {
        let mut req = DownloadRequest::new(signed(1), out.path()).unwrap();
        req.resume_key = Some(key.clone());
        let session = DownloadSession::prepare(req, fast_config(), two_ifaces()).await.unwrap();
        // Interrupted at a point in the transfer, not a point in time: a fixed
        // 600 ms could pass before the first checkpoint on a loaded machine.
        let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let seen = committed.clone();
        let handle = tokio::spawn(async move {
            session
                .run(move |s| seen.store(s.committed_bytes, std::sync::atomic::Ordering::Relaxed))
                .await
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while committed.load(std::sync::atomic::Ordering::Relaxed) < 256 * 1024 {
            assert!(std::time::Instant::now() < deadline, "the first run never committed 256 KiB");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Let one more checkpoint land, then stop as a crash would.
        tokio::time::sleep(Duration::from_millis(150)).await;
        handle.abort();
        let _ = handle.await;
    }

    // What is on disk names the key, never the link. The aborted run's last
    // save may still be moving its temporary copy into place: it runs on a
    // blocking thread, which aborting the run does not stop. A file listed
    // can then be gone when it is read (once in a loaded run: NotFound), and
    // what it held is under its final name: listed again, it is read there.
    let dir = out.path().parent().unwrap().to_path_buf();
    let name = out.path().file_name().unwrap().to_string_lossy().to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let manifests: Vec<(std::path::PathBuf, String)> = loop {
        let listed = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.starts_with(&name) && n.contains(".voltget-resume")
            })
            .map(|e| e.path());
        match listed.map(|p| std::fs::read_to_string(&p).map(|t| (p, t))).collect::<std::io::Result<Vec<_>>>() {
            Ok(read) => break read,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && std::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => panic!("the resume files could not be read: {e}"),
        }
    };
    assert!(!manifests.is_empty(), "no resume file was written");
    for (m, text) in &manifests {
        assert!(!text.contains("SECRET"), "a signed link was written to {m:?}");
        assert!(text.contains(&key), "the key is what identifies it: {m:?}");
    }

    // A new link for the same file: it carries on.
    let mut req = DownloadRequest::new(signed(2), out.path()).unwrap();
    req.resume_key = Some(key.clone());
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces()).await.unwrap();
    let restored = session.restored_bytes();
    assert!(restored > 0, "a fresh link started the file over");
    assert!(restored < body.len() as u64);
    origin.set(|b| b.throttle_bps = None);
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(summary.total_bytes, body.len() as u64);
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref(), "resumed file must be byte-identical");
}

// ── 5 & 6. Unequal link speeds and work stealing ───────────────────────────

#[tokio::test]
async fn a_faster_link_carries_more_of_the_file() {
    if !loopback_aliases_available() {
        eprintln!("skipping: per-source throttling needs distinct loopback aliases");
        return;
    }
    let body = Behaviour::pseudo_random(3 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    // Link A is roughly 8x link B.
    b.throttle_by_source = vec![
        ("127.0.0.1".parse().unwrap(), 8_000_000),
        ("127.0.0.2".parse().unwrap(), 1_000_000),
    ];
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("speeds");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    let summary = session.run(|_| {}).await.unwrap();

    let fast = summary
        .per_interface_bytes
        .get(&InterfaceId::new(901))
        .copied()
        .unwrap_or(0);
    let slow = summary
        .per_interface_bytes
        .get(&InterfaceId::new(902))
        .copied()
        .unwrap_or(0);

    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    assert!(
        fast > slow,
        "the faster link should carry more: fast={fast} slow={slow}"
    );
    // Pull-based scheduling should give the fast link a clear majority.
    assert!(
        fast as f64 / (fast + slow).max(1) as f64 > 0.6,
        "fast link only carried {:.0}% of the file",
        100.0 * fast as f64 / (fast + slow).max(1) as f64
    );
}

#[tokio::test]
async fn a_very_slow_link_does_not_stall_completion() {
    if !loopback_aliases_available() {
        eprintln!("skipping: per-source throttling needs distinct loopback aliases");
        return;
    }
    // The straggler scenario. Without work stealing and time-based chunk
    // sizing, the slow link's block would dominate total time.
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_by_source = vec![
        ("127.0.0.1".parse().unwrap(), 20_000_000),
        ("127.0.0.2".parse().unwrap(), 150_000), // ~1.2 Mbps
    ];
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("straggler");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let summary = session.run(|_| {}).await.unwrap();
    let elapsed = started.elapsed();

    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    // 2 MiB entirely over the slow link would take ~14 s. The fast link plus
    // stealing must do far better than that.
    assert!(
        elapsed < Duration::from_secs(10),
        "slow link stalled the download: {elapsed:?}, per-link {:?}",
        summary.per_interface_bytes
    );
}

// ── 7 & 8. Link failure and reassignment ───────────────────────────────────

#[tokio::test]
async fn a_link_that_dies_does_not_fail_the_download() {
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let out = TempFile::new("linkdeath");

    // One healthy adapter plus one pointed at an address that cannot connect.
    // Its ranges must be recycled onto the healthy link.
    let ifaces = vec![
        loopback_iface(901, "Healthy", "127.0.0.1"),
        loopback_iface(902, "Broken", "127.0.0.9"),
    ];

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), ifaces)
        .await
        .unwrap();
    let summary = session.run(|_| {}).await.unwrap();

    assert_eq!(
        std::fs::read(out.path()).unwrap(),
        body.as_ref(),
        "a dead adapter must not corrupt or truncate the result"
    );
    assert_eq!(summary.total_bytes, body.len() as u64);
}

#[tokio::test]
async fn a_dropped_connection_is_retried_and_the_file_still_completes() {
    let body = Behaviour::pseudo_random(512 * 1024);
    let mut b = Behaviour::serving(body.clone());
    // Every response is cut off partway, forcing repeated partial progress.
    b.fail_after_bytes = Some(16 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("drops");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let mut cfg = fast_config();
    cfg.chunk_policy.min_chunk = 8 * 1024;
    let session = DownloadSession::prepare(req, cfg, two_ifaces()).await.unwrap();

    // Every response brings some bytes, so it must finish, and correctly.
    let result = tokio::time::timeout(Duration::from_secs(30), session.run(|_| {})).await;
    assert!(matches!(result, Ok(Ok(_))), "a download whose every response makes progress must finish: {result:?}");
    assert_eq!(
        std::fs::read(out.path()).unwrap(),
        body.as_ref(),
        "bytes written across many truncated responses must still be correct"
    );
}

#[tokio::test]
async fn an_origin_that_cuts_every_response_after_a_useful_amount_is_not_slowed_by_backoff() {
    let body = Behaviour::pseudo_random(3 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.fail_after_bytes = Some(200 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("cuts");
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), vec![loopback_iface(904, "Cut", "127.0.0.1")]).await.unwrap();
    let started = std::time::Instant::now();
    // At the error backoff (0.5 s after each of ~15 cuts) this took 7 s, and
    // before the link stopped being benched while it delivered, over a minute.
    let result = tokio::time::timeout(Duration::from_secs(5), session.run(|_| {})).await;
    assert!(matches!(result, Ok(Ok(_))), "{result:?} after {:?}", started.elapsed());
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

// ── 13. 416 ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn range_not_satisfiable_is_fatal_not_retried_forever() {
    let body = Behaviour::pseudo_random(64 * 1024);
    let mut b = Behaviour::serving(body);
    b.force_status = Some(416);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("416");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let err = match DownloadSession::prepare(req, fast_config(), two_ifaces()).await {
        Ok(_) => panic!("a 416 origin must not produce a usable session"),
        Err(e) => e,
    };
    assert!(matches!(err, Error::RangeNotSatisfiable), "got {err:?}");
    assert!(err.is_fatal(), "416 must not be retried indefinitely");
}

// ── 14. Redirects ──────────────────────────────────────────────────────────

#[tokio::test]
async fn redirects_are_followed_to_the_real_resource() {
    let body = Behaviour::pseudo_random(128 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let out = TempFile::new("redir");

    let req = DownloadRequest::new(origin.url("/redirect/3"), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    // Workers must request the post-redirect URL, not the original.
    assert!(session.identity().final_url.ends_with("/file"));
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

// ── 15. Authenticated / cookie-gated downloads ─────────────────────────────

#[tokio::test]
async fn every_ranged_request_carries_the_session_cookie() {
    // Without this, ranged requests fetch a login page and write HTML into the
    // middle of the user's file.
    let body = Behaviour::pseudo_random(512 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.require_cookie = Some("session=abc123".to_string());
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("cookie");

    let mut req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    req.context = RequestContext::for_url(&origin.file_url())
        .unwrap()
        .with_cookie("session=abc123");

    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

#[tokio::test]
async fn a_missing_cookie_fails_loudly_instead_of_downloading_a_login_page() {
    let body = Behaviour::pseudo_random(64 * 1024);
    let mut b = Behaviour::serving(body);
    b.require_cookie = Some("session=abc123".to_string());
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("nocookie");

    // No cookie supplied.
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let err = match DownloadSession::prepare(req, fast_config(), two_ifaces()).await {
        Ok(_) => panic!("a cookie-gated origin must not probe successfully without the cookie"),
        Err(e) => e,
    };
    match err {
        Error::Status { status, .. } => assert_eq!(status, 403),
        other => panic!("expected a 403, got {other:?}"),
    }
}

#[tokio::test]
async fn authorization_reaches_the_origin_on_every_range() {
    let body = Behaviour::pseudo_random(256 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.require_auth = Some("Bearer tok-xyz".to_string());
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("auth");

    let mut req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    req.context = RequestContext::for_url(&origin.file_url())
        .unwrap()
        .with_authorization("Bearer tok-xyz");

    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

// ── Origins that cap range length ──────────────────────────────────────────

#[tokio::test]
async fn an_origin_capping_range_length_still_completes() {
    // Many CDNs serve less than the requested range. The engine must treat a
    // short-but-correctly-placed response as partial progress, not an error.
    let body = Behaviour::pseudo_random(512 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.max_range_len = Some(11_000); // deliberately not a round number
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("capped");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

// ── Telemetry honesty ──────────────────────────────────────────────────────

#[tokio::test]
async fn telemetry_never_claims_multi_link_with_one_contributing_adapter() {
    let body = Behaviour::pseudo_random(300 * 1024);
    let mut b = Behaviour::serving(body);
    b.support_ranges = false; // forces single-stream
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("honest");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(
        summary.contributing_interfaces(),
        1,
        "only one adapter can contribute without range support"
    );
    assert!(summary.single_link_reason.is_some());
}

// ── Real hardware ──────────────────────────────────────────────────────────

/// Aggregation across two physically distinct adapters.
///
/// Ignored by default: it needs two usable adapters **and an origin both of
/// them can actually route to**. A test origin bound locally does not qualify —
/// it lives on one adapter's subnet, and the other adapter has no route to it,
/// so such a run would silently measure one link while appearing to use two.
///
/// Supply a reachable URL:
///   set VOLTGET_REAL_URL=https://host/large-file
///   cargo test --test multilink -- --ignored --nocapture real_nic
#[tokio::test]
#[ignore = "requires two usable physical adapters and a dual-reachable origin"]
async fn real_nic_aggregation() {
    let Ok(url) = std::env::var("VOLTGET_REAL_URL") else {
        eprintln!("skipping: set VOLTGET_REAL_URL to an origin both adapters can reach");
        return;
    };

    let usable: Vec<Arc<NetInterface>> = voltget_core::interfaces::enumerate()
        .unwrap()
        .into_iter()
        .filter(|i| i.eligible_by_default())
        .map(Arc::new)
        .collect();

    if usable.len() < 2 {
        eprintln!("skipping: need 2 usable adapters, found {}", usable.len());
        return;
    }
    for i in &usable {
        eprintln!("adapter {} ({:?}) src={:?}", i.name, i.kind, i.primary_ipv4());
    }

    let out = TempFile::new("realnic");
    let req = DownloadRequest::new(url, out.path()).unwrap();
    let session = DownloadSession::prepare(req, SessionConfig::default(), usable.clone())
        .await
        .unwrap();
    let summary = session.run(|_| {}).await.unwrap();

    eprintln!("per-interface bytes: {:?}", summary.per_interface_bytes);
    eprintln!(
        "contributing adapters: {} of {}",
        summary.contributing_interfaces(),
        usable.len()
    );
    eprintln!("average: {:.2} MB/s", summary.average_bps() / 1e6);

    // The claim under test: more than one physical adapter carried real bytes.
    assert!(
        summary.contributing_interfaces() >= 2,
        "only {} adapter(s) carried bytes: {:?}",
        summary.contributing_interfaces(),
        summary.per_interface_bytes
    );
}

/// Per-NIC source binding on real hardware, without downloading anything.
///
/// For each physical adapter, open a socket bound to that adapter (source
/// address plus `IP_UNICAST_IF`) and complete a TCP handshake with **that
/// adapter's own default gateway** — a device on its local segment only. No
/// payload is sent. The kernel's reported local address on the connected
/// socket is then checked against the adapter's address.
///
/// What this proves: the operating system honoured the binding on each
/// physical adapter, and a SYN from each reached a device only that adapter's
/// segment has. What it does **not** prove: that bytes from one download were
/// aggregated across two independent uplinks. That needs `real_nic_aggregation`
/// and external evidence.
///
/// Supply gateways as `name=ip` pairs, e.g.
///   set VOLTGET_GATEWAYS=Ethernet=192.168.0.1;Wi-Fi=192.168.8.1
///   cargo test --test multilink -- --ignored --nocapture real_nic_source_binding
#[tokio::test]
#[ignore = "requires physical adapters and their gateway addresses"]
async fn real_nic_source_binding() {
    use voltget_core::net::bind::{bound_socket, verify_binding};

    let Ok(spec) = std::env::var("VOLTGET_GATEWAYS") else {
        eprintln!("skipping: set VOLTGET_GATEWAYS=Name=gateway;Name=gateway");
        return;
    };
    let adapters = voltget_core::interfaces::enumerate().unwrap();
    let mut proven = 0usize;
    for pair in spec.split(';').filter(|p| !p.trim().is_empty()) {
        let (name, gw) = pair.split_once('=').expect("Name=gateway");
        let iface = adapters
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(name.trim()))
            .unwrap_or_else(|| panic!("no adapter named {name}"));
        let gw: std::net::IpAddr = gw.trim().parse().expect("gateway ip");

        let mut result = None;
        for port in [53u16, 80, 443] {
            let dest = std::net::SocketAddr::new(gw, port);
            let (socket, source, unicast) = bound_socket(iface, &dest).expect("bind");
            match tokio::time::timeout(Duration::from_secs(3), socket.connect(dest)).await {
                Ok(Ok(stream)) => {
                    let local = stream.local_addr().unwrap();
                    result = Some(verify_binding(0, iface, source, unicast, local, dest));
                    break;
                }
                Ok(Err(e)) => eprintln!("  {name} -> {dest}: {e}"),
                Err(_) => eprintln!("  {name} -> {dest}: timed out"),
            }
        }
        match result {
            Some(Ok(proof)) => {
                eprintln!(
                    "PROOF {}: requested {} got {} -> {} (IP_UNICAST_IF index {}, applied {})",
                    proof.interface_name,
                    proof.requested_source,
                    proof.actual_local,
                    proof.dest,
                    proof.unicast_if_index,
                    proof.unicast_if_applied
                );
                assert!(proof.is_honoured());
                proven += 1;
            }
            Some(Err(e)) => panic!("{name}: binding NOT honoured: {e}"),
            None => eprintln!("UNPROVEN {name}: gateway accepted no TCP handshake on 53/80/443"),
        }
    }
    eprintln!("adapters with a kernel-confirmed binding: {proven}");
    assert!(proven >= 1, "no adapter could be proven");
}

// ── 14b. Redirect completion ───────────────────────────────────────────────
//
// `resolve_redirect` has unit tests for how a `Location` is joined to a base.
// These cover what those cannot: that a redirected download runs to completion
// through the real GET path, that the hop budget actually bounds a loop, and
// that credentials and schemes are still policed after a redirect has moved
// the request somewhere the user never named.

#[tokio::test]
async fn every_redirect_status_is_followed_to_the_real_resource() {
    // 301/302/303 and 307/308 differ in method semantics, and libraries
    // routinely get 303 and 307 wrong in opposite directions. All five have to
    // land on the same bytes for a GET.
    for code in [301u16, 302, 303, 307, 308] {
        let body = Behaviour::pseudo_random(64 * 1024);
        let origin = TestOrigin::start(Behaviour::serving(body.clone()))
            .await
            .unwrap();
        let out = TempFile::new(&format!("redir-{code}"));

        let req =
            DownloadRequest::new(origin.url(&format!("/redirect-status/{code}")), out.path())
                .unwrap();
        let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
            .await
            .unwrap_or_else(|e| panic!("{code} should be followed, got {e:?}"));
        assert!(
            session.identity().final_url.ends_with("/file"),
            "{code}: workers must target the post-redirect URL"
        );
        session.run(|_| {}).await.unwrap();
        assert_eq!(
            std::fs::read(out.path()).unwrap(),
            body.as_ref(),
            "{code}: wrong bytes"
        );
    }
}

#[tokio::test]
async fn a_redirect_loop_stops_at_the_hop_budget() {
    // A `Location` pointing at itself. Without a budget this is an infinite
    // request loop against someone else's server.
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1024)))
        .await
        .unwrap();
    let out = TempFile::new("redir-loop");

    let req = DownloadRequest::new(origin.url("/redirect-loop"), out.path()).unwrap();
    let err = match DownloadSession::prepare(req, fast_config(), two_ifaces()).await {
        Ok(_) => panic!("an endless redirect must not produce a usable session"),
        Err(e) => e,
    };
    assert!(
        matches!(err, Error::TooManyRedirects(n) if n == voltget_core::probe::MAX_REDIRECTS),
        "got {err:?}"
    );
    assert!(err.is_fatal(), "a redirect loop will not fix itself");
}

#[tokio::test]
async fn the_hop_budget_is_exactly_max_redirects() {
    // An off-by-one here is the difference between rejecting URLs that work in
    // every browser and following one hop more than we claim to.
    let max = voltget_core::probe::MAX_REDIRECTS;
    let body = Behaviour::pseudo_random(16 * 1024);

    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let out = TempFile::new("redir-max");
    let req = DownloadRequest::new(origin.url(&format!("/redirect/{max}")), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap_or_else(|e| panic!("{max} hops is within budget, got {e:?}"));
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());

    let out = TempFile::new("redir-over");
    let req =
        DownloadRequest::new(origin.url(&format!("/redirect/{}", max + 1)), out.path()).unwrap();
    let err = match DownloadSession::prepare(req, fast_config(), two_ifaces()).await {
        Ok(_) => panic!("{} hops is over budget and must be refused", max + 1),
        Err(e) => e,
    };
    assert!(matches!(err, Error::TooManyRedirects(_)), "got {err:?}");
}

#[tokio::test]
async fn a_redirect_to_another_origin_does_not_carry_the_credentials() {
    // The scenario that makes this security-relevant: a download from a site
    // the user is logged into is redirected to a CDN — or to an attacker. The
    // session cookie must not go with it. The evidence is the second origin's
    // own view of what arrived, not anything the client asserts.
    let body = Behaviour::pseudo_random(32 * 1024);

    // The destination refuses anything that arrives *with* a cookie, so a leak
    // is a hard failure rather than something a test has to go looking for.
    let mut elsewhere = Behaviour::serving(body.clone());
    elsewhere.require_cookie = Some(String::new());
    let elsewhere = TestOrigin::start(elsewhere).await.unwrap();

    let mut first = Behaviour::serving(body.clone());
    first.redirect_to = Some((302, elsewhere.url("/file")));
    let first = TestOrigin::start(first).await.unwrap();

    let mut req = DownloadRequest::new(first.url("/redirect-to"), TempFile::new("x").path())
        .unwrap();
    let out = TempFile::new("redir-cross");
    let mut ctx = RequestContext::for_url(&first.url("/redirect-to")).unwrap();
    ctx.cookie = Some("session=secret".to_string());
    req.context = ctx;
    req.destination = out.path().to_path_buf();

    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .expect("the cross-origin hop should succeed *without* the cookie");
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

#[tokio::test]
async fn a_redirect_to_a_non_http_scheme_is_refused() {
    // `Location` is attacker-controlled. Following it to `file://` would turn
    // a download into a local file read, and `ftp://`/`data:` are no better.
    // The scheme check lives in `Origin::from_uri`, which every hop passes
    // through while its headers are built — this keeps that wiring honest.
    for location in [
        "file:///C:/Windows/System32/drivers/etc/hosts",
        "ftp://example.invalid/secret",
        "gopher://example.invalid/1",
    ] {
        let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
        b.redirect_to = Some((302, location.to_string()));
        let origin = TestOrigin::start(b).await.unwrap();
        let out = TempFile::new("redir-scheme");

        let req = DownloadRequest::new(origin.url("/redirect-to"), out.path()).unwrap();
        let err = match DownloadSession::prepare(req, fast_config(), two_ifaces()).await {
            Ok(_) => panic!("{location} must not be followed"),
            Err(e) => e,
        };
        assert!(
            matches!(err, Error::UnsupportedScheme(_) | Error::InvalidUrl(_)),
            "{location}: expected a scheme refusal, got {err:?}"
        );
        assert!(!out.path().exists(), "{location}: nothing should be written");
    }
}

// ── 14c. Mid-download resource mutation ────────────────────────────────────
//
// Resume already refuses to reuse a manifest when the resource has changed.
// These cover the harder case: the resource changing *while* the download is
// running, when ranges from two different versions would otherwise be written
// into one file and the hash would be of something that never existed.

/// A body of the given size whose every byte encodes `version`.
///
/// Two versions of the same length, so nothing about the size gives the change
/// away — only the validators do. That is the case where a size check alone is
/// not enough.
fn versioned_body(len: usize, version: u8) -> bytes::Bytes {
    bytes::Bytes::from(vec![version; len])
}

#[tokio::test]
async fn a_resource_that_changes_mid_download_fails_rather_than_mixing_versions() {
    // Same length, different content, different strong ETag: exactly what a
    // republish of an equally-sized artefact looks like.
    const LEN: usize = 4 * 1024 * 1024;
    let v1 = versioned_body(LEN, 0xA1);
    let v2 = versioned_body(LEN, 0xB2);

    let mut b = Behaviour::serving(v1.clone());
    b.etag = Some("\"v1\"".to_string());
    // Small ranges so there are many requests, and a throttle so the swap
    // lands in the middle rather than racing the whole download.
    b.max_range_len = Some(64 * 1024);
    b.throttle_bps = Some(4 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("mutate");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();

    let swap = {
        let origin_ref = &origin;
        async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            origin_ref.set(|b| {
                b.body = v2.clone();
                b.etag = Some("\"v2\"".to_string());
            });
        }
    };

    let (result, ()) = tokio::join!(session.run(|_| {}), swap);

    let err = match result {
        Ok(_) => panic!(
            "the download reported success after the resource changed underneath it; \
             the file on disk would be a mixture of two versions"
        ),
        Err(e) => e,
    };
    assert!(
        matches!(err, Error::ResourceChanged(_) | Error::RangeIgnored),
        "expected the change to be detected, got {err:?}"
    );
    assert!(err.is_fatal(), "retrying cannot un-change the resource");
}

#[tokio::test]
async fn a_change_is_caught_even_without_a_strong_validator() {
    // With a strong ETag, `If-Range` makes the *origin* refuse the stale range
    // and the engine sees a 200. A weak ETag must never be used for `If-Range`
    // (RFC 9110), so that protection is gone and the origin will happily serve
    // the new version's bytes as a 206 for the old version's offsets. Detection
    // has to come from our side comparing what came back.
    const LEN: usize = 4 * 1024 * 1024;
    let v1 = versioned_body(LEN, 0xC3);
    let v2 = versioned_body(LEN, 0xD4);

    let mut b = Behaviour::serving(v1.clone());
    b.etag = Some("W/\"v1\"".to_string());
    b.max_range_len = Some(64 * 1024);
    b.throttle_bps = Some(4 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("mutate-weak");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    assert!(
        !session.identity().validator.is_strong(),
        "this test is only meaningful without a strong validator"
    );

    let swap = {
        let origin_ref = &origin;
        async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            origin_ref.set(|b| {
                b.body = v2.clone();
                b.etag = Some("W/\"v2\"".to_string());
            });
        }
    };

    let (result, ()) = tokio::join!(session.run(|_| {}), swap);

    let err = match result {
        Ok(_) => panic!("a weak-validator change was silently accepted"),
        Err(e) => e,
    };
    assert!(
        matches!(err, Error::ResourceChanged(_) | Error::RangeIgnored),
        "got {err:?}"
    );
}

#[tokio::test]
async fn a_last_modified_change_mid_download_is_caught() {
    // Some origins send no ETag at all. `Last-Modified` is second-granularity
    // and weaker, but a republish almost always moves it, and it is the only
    // evidence available.
    const LEN: usize = 4 * 1024 * 1024;
    let v1 = versioned_body(LEN, 0xE5);
    let v2 = versioned_body(LEN, 0xF6);

    let mut b = Behaviour::serving(v1.clone());
    b.etag = None;
    b.last_modified = Some("Wed, 21 Oct 2026 07:28:00 GMT".to_string());
    b.max_range_len = Some(64 * 1024);
    b.throttle_bps = Some(4 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("mutate-lm");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();

    let swap = {
        let origin_ref = &origin;
        async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            origin_ref.set(|b| {
                b.body = v2.clone();
                b.last_modified = Some("Thu, 22 Oct 2026 09:00:00 GMT".to_string());
            });
        }
    };

    let (result, ()) = tokio::join!(session.run(|_| {}), swap);
    assert!(
        matches!(
            result,
            Err(Error::ResourceChanged(_)) | Err(Error::RangeIgnored)
        ),
        "a Last-Modified change must not be ignored, got {result:?}"
    );
}

#[tokio::test]
async fn an_unchanged_resource_is_not_mistaken_for_a_changed_one() {
    // The counterpart that keeps the check honest. Plenty of origins omit
    // `ETag` on a 206 even though they sent one for the probe, and treating a
    // *missing* validator as a mismatch would fail downloads that are fine.
    const LEN: usize = 2 * 1024 * 1024;
    let body = Behaviour::pseudo_random(LEN);

    let mut b = Behaviour::serving(body.clone());
    b.etag = Some("\"stable\"".to_string());
    b.max_range_len = Some(64 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("unchanged");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();

    // Drop the ETag from responses without touching the body: same resource,
    // less evidence.
    origin.set(|b| b.etag = None);

    session
        .run(|_| {})
        .await
        .expect("an unchanged resource must still download");
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

// ── 14d. Disk and filesystem failures ──────────────────────────────────────
//
// The rule these enforce: a filesystem failure is reported as a filesystem
// failure, immediately, and is never retried as if it were the network.
// Retrying a read-only destination costs the user bandwidth and buries the one
// message that would tell them what to fix. And completion is only ever
// claimed after the bytes are actually down — a download that could not
// finalise is not a download that succeeded.

/// Assert an error is about storage rather than the network, and is final.
fn assert_storage_failure(err: &Error, what: &str) {
    assert!(
        matches!(
            err,
            Error::DiskWrite { .. } | Error::Io(_) | Error::Integrity(_)
        ),
        "{what}: expected a storage error, got {err:?}"
    );
    assert!(
        err.is_fatal(),
        "{what}: a filesystem failure must not be retried as a network error ({err:?})"
    );
}

#[tokio::test]
async fn a_destination_that_is_a_directory_fails_as_storage_not_network() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024)))
        .await
        .unwrap();

    // A path that already names a directory cannot be opened for writing.
    // Stand-in for every "the file being written is not a writable file"
    // condition. What is written is the part file, so that is the directory.
    let dest = std::env::temp_dir().join(format!("voltget-dest-dir-{}.bin", std::process::id()));
    let dir = voltget_core::partial::part_path(&dest);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let req = DownloadRequest::new(origin.file_url(), &dest).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    let err = session
        .run(|_| {})
        .await
        .expect_err("writing over a directory must fail");
    assert_storage_failure(&err, "destination is a directory");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_read_only_destination_fails_as_storage_not_network() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024)))
        .await
        .unwrap();

    // The part file is what is written, so that is what is read-only.
    let out = TempFile::new("readonly");
    std::fs::write(out.part(), b"existing").unwrap();
    let mut perms = std::fs::metadata(out.part()).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(out.part(), perms).unwrap();

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let result = async {
        let session = DownloadSession::prepare(req, fast_config(), two_ifaces()).await?;
        session.run(|_| {}).await
    }
    .await;

    let err = result.expect_err("a read-only destination must fail");
    assert_storage_failure(&err, "read-only destination");

    // Let the temp file clean itself up.
    let mut perms = std::fs::metadata(out.part()).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    let _ = std::fs::set_permissions(out.part(), perms);
}

#[tokio::test]
async fn a_destination_under_a_file_fails_as_storage_not_network() {
    // The parent "directory" is really a file, so it cannot be created. This is
    // what a stale saved path looks like after the user reorganised their disk.
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(16 * 1024)))
        .await
        .unwrap();

    let blocker = TempFile::new("not-a-dir");
    std::fs::write(blocker.path(), b"i am a file").unwrap();
    let dest = blocker.path().join("sub").join("out.bin");

    let req = DownloadRequest::new(origin.file_url(), &dest).unwrap();
    let result = async {
        let session = DownloadSession::prepare(req, fast_config(), two_ifaces()).await?;
        session.run(|_| {}).await
    }
    .await;

    let err = result.expect_err("a destination under a file must fail");
    assert_storage_failure(&err, "parent is a file");
}

#[tokio::test]
async fn a_failed_download_does_not_destroy_correct_bytes_already_written() {
    // The counterpart to failing loudly: failing must not also be destructive.
    // Bytes already committed stay committed and the preallocation stays
    // intact, so a later resume has something to resume from rather than
    // starting over.
    use voltget_core::disk::DiskWriter;

    let out = TempFile::new("partial-survives");
    let w = DiskWriter::create(out.path(), 1024, 4).await.unwrap();
    w.write_at(0, bytes::Bytes::from_static(b"good")).await.unwrap();
    assert!(w.failure().await.is_none(), "a good write must not poison");
    w.sync().await.unwrap();
    drop(w);

    let got = std::fs::read(out.path()).unwrap();
    assert_eq!(&got[..4], b"good", "committed bytes must survive");
    assert_eq!(got.len(), 1024, "preallocation must be preserved");
}

#[tokio::test]
async fn an_unwritable_state_directory_does_not_become_a_network_retry() {
    // Checkpoint writes go to the resume store, not to the output file. A
    // failure there is still storage, and must not be laundered into a retry
    // against the origin.
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024)))
        .await
        .unwrap();

    // The resume store lives beside the destination, so a destination whose
    // directory cannot be written to fails both.
    let blocker = TempFile::new("state-blocked");
    std::fs::write(blocker.path(), b"file where a directory should be").unwrap();
    let dest = blocker.path().join("out.bin");

    let req = DownloadRequest::new(origin.file_url(), &dest).unwrap();
    let result = async {
        let session = DownloadSession::prepare(req, fast_config(), two_ifaces()).await?;
        session.run(|_| {}).await
    }
    .await;

    let err = result.expect_err("an unwritable state directory must fail");
    assert_storage_failure(&err, "unwritable state directory");
}

// ── 14e. Crash boundaries and damaged state ────────────────────────────────
//
// One rule decides all of these: **only durable bytes are authoritative
// progress**. A manifest is a claim about the data file, and a claim that the
// data file cannot support must never be believed — believing it means those
// bytes are never refetched and the hole is filled with whatever happened to
// be on disk, silently.

/// Run a download and stop it partway, leaving a real checkpoint behind.
async fn download_partially(origin: &TestOrigin, dest: &Path, stop_after: Duration) {
    let req = DownloadRequest::new(origin.file_url(), dest).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    stop_partway(session, stop_after).await;
}

/// Run `session` for `stop_after`, and on until it has bytes on disk: a busy
/// machine may have none by a fixed time (2 of one full suite run, 104).
async fn stop_partway(session: DownloadSession, stop_after: Duration) {
    let handle = session.handle();
    let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = committed.clone();
    let stopper = async move {
        tokio::time::sleep(stop_after).await;
        let give_up = std::time::Instant::now() + Duration::from_secs(20);
        while committed.load(Ordering::Relaxed) == 0 && std::time::Instant::now() < give_up {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        handle.cancel();
    };
    let (_, ()) = tokio::join!(session.run(move |p| seen.store(p.committed_bytes, Ordering::Relaxed)), stopper);
}

#[tokio::test]
async fn a_manifest_claiming_bytes_the_file_cannot_hold_is_refused() {
    // The crash boundary that matters most: the manifest reached the disk and
    // the data file did not — or was truncated afterwards by a failing volume,
    // a sync tool, or the user. `set_len` will happily grow the file back to
    // full size with zeros, so without a check the manifest's ranges point at
    // zero-filled holes that are never refetched and never detected.
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.max_range_len = Some(64 * 1024);
    b.throttle_bps = Some(2 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();

    let out = TempFile::new("truncated-data");
    download_partially(&origin, out.path(), Duration::from_millis(300)).await;

    let store = ResumeStore::for_destination(out.path());
    let manifest = store
        .load()
        .await
        .expect("checkpoint should load")
        .expect("a checkpoint should exist");
    assert!(
        manifest.bytes_committed > 0,
        "the setup needs a real checkpoint to be meaningful"
    );

    // Truncate the data file to nothing while leaving the manifest intact.
    std::fs::File::options()
        .write(true)
        .open(out.part())
        .unwrap()
        .set_len(0)
        .unwrap();

    // Resuming must not trust the manifest. Starting over is correct and safe;
    // carrying on from a byte count the file cannot support is not.
    origin.set(|b| b.throttle_bps = None);
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .expect("a damaged data file should restart, not fail");
    assert_eq!(
        session.restored_bytes(),
        0,
        "progress was restored from a manifest the data file cannot support"
    );

    session.run(|_| {}).await.unwrap();
    assert_eq!(
        std::fs::read(out.path()).unwrap(),
        body.as_ref(),
        "the finished file must match the origin exactly"
    );
}

#[tokio::test]
async fn bytes_received_but_not_checkpointed_are_refetched_not_assumed() {
    // Received is not written, written is not durable, and durable is not
    // checkpointed. Only the last of those is progress: whatever a crash
    // interrupted between the three must come down again, and the finished
    // file must still be byte-exact.
    let body = Behaviour::pseudo_random(3 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.max_range_len = Some(64 * 1024);
    b.throttle_bps = Some(3 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();

    let out = TempFile::new("uncheckpointed");
    // A long checkpoint interval guarantees bytes are in flight and on disk
    // that no manifest has recorded yet when the session stops.
    let mut cfg = fast_config();
    cfg.checkpoint_interval = Duration::from_secs(3600);
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, two_ifaces()).await.unwrap();
    let handle = session.handle();
    // Stopped at a point in the transfer, not a point in time: at Advanced
    // E's start the throttle is per response, and a fixed 300 ms sometimes
    // outlasted the whole file. The resume then went to a new name and
    // tested nothing.
    let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = committed.clone();
    let stopper = async move {
        while committed.load(Ordering::Relaxed) < 1024 * 1024 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle.cancel();
    };
    let (first, ()) = tokio::join!(session.run(move |p| seen.store(p.committed_bytes, Ordering::Relaxed)), stopper);
    assert!(matches!(first, Err(Error::Cancelled)), "the first run was not interrupted: {first:?}");

    let restored = ResumeStore::for_destination(out.path())
        .load()
        .await
        .unwrap()
        .map(|m| m.bytes_committed)
        .unwrap_or(0);

    origin.set(|b| b.throttle_bps = None);
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    assert_eq!(
        session.restored_bytes(),
        restored,
        "resume must start from the checkpoint, not from whatever reached the disk"
    );
    session.run(|_| {}).await.unwrap();

    // The real assertion: no hole, no duplicated range, no byte from the wrong
    // offset. A hash over the whole file is the only check that catches all
    // three at once.
    assert_eq!(
        std::fs::read(out.path()).unwrap(),
        body.as_ref(),
        "resumed file does not match the origin"
    );
}

#[tokio::test]
async fn a_truncated_state_file_falls_back_to_the_backup() {
    // Truncation is the characteristic power-loss artefact: a file that exists,
    // is the right name, and stops mid-record. It must be treated as damaged,
    // not parsed as far as it goes.
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.max_range_len = Some(64 * 1024);
    b.throttle_bps = Some(2 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();

    let out = TempFile::new("truncated-state");
    // Two checkpoints, so a backup exists to fall back to.
    download_partially(&origin, out.path(), Duration::from_millis(400)).await;

    let base = out.path().to_string_lossy().into_owned();
    let main = PathBuf::from(format!("{base}{}", voltget_core::resume::MANIFEST_SUFFIX));
    let backup = PathBuf::from(format!("{base}.voltget-resume.bak"));
    if !backup.exists() {
        // Only one checkpoint was written; the fallback path is covered by the
        // unit tests in `resume`, so there is nothing to assert here.
        return;
    }

    let full = std::fs::read(&main).unwrap();
    std::fs::write(&main, &full[..full.len() / 2]).unwrap();

    let store = ResumeStore::for_destination(out.path());
    let recovered = store
        .load()
        .await
        .expect("a truncated main with a good backup must recover")
        .expect("the backup should supply a manifest");
    assert!(
        recovered.bytes_committed > 0,
        "the recovered manifest should carry real progress"
    );
}

#[tokio::test]
async fn a_leftover_temp_file_is_never_mistaken_for_state() {
    // A crash during a checkpoint leaves a half-written temp file. It is not
    // the state file and must not be read as one — the rename is what publishes
    // a manifest, and anything that never got renamed never happened.
    let body = Behaviour::pseudo_random(1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.max_range_len = Some(64 * 1024);
    b.throttle_bps = Some(1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();

    let out = TempFile::new("stale-temp");
    download_partially(&origin, out.path(), Duration::from_millis(250)).await;

    let base = out.path().to_string_lossy().into_owned();
    let temp = PathBuf::from(format!("{base}.voltget-resume.tmp"));
    // Garbage that would fail to parse if anything ever read it.
    std::fs::write(&temp, b"{\"bytes_committed\": 99999999").unwrap();

    let store = ResumeStore::for_destination(out.path());
    let loaded = store
        .load()
        .await
        .expect("a stale temp file must not make the state unreadable");
    assert!(
        loaded.is_some(),
        "the real manifest should still load past a leftover temp file"
    );

    origin.set(|b| b.throttle_bps = None);
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}


// ── 14f. NIC loss and rejoin ───────────────────────────────────────────────
//
// The rule: a socket intended for an adapter that is not there must fail,
// loudly, on that adapter. It must never quietly go out of whatever route
// Windows would have picked instead — that would make "download over the VPN"
// or "download over the metered link only" a lie the user cannot see.
//
// What is testable here is the binding contract and the recovery that follows
// from it. Physically removing and re-adding an adapter mid-download needs two
// real NICs and administrator rights; see the note on `real_nic_aggregation`.

/// An adapter claiming a source address that exists on no local interface.
///
/// 192.0.2.0/24 is TEST-NET-1 (RFC 5737): reserved for documentation and never
/// assigned, so binding to it fails on every host. That is exactly what a NIC
/// that has gone away looks like to `bind`.
fn vanished_iface(if_index: u32) -> Arc<NetInterface> {
    loopback_iface(if_index, "Vanished", "192.0.2.1")
}

#[tokio::test]
async fn a_socket_for_a_missing_nic_refuses_to_bind() {
    use voltget_core::net::bind::bound_socket;

    let iface = vanished_iface(950);
    let dest: std::net::SocketAddr = "93.184.216.34:443".parse().unwrap();

    let err = bound_socket(&iface, &dest)
        .expect_err("binding to an address this host does not have must fail");

    // The adapter has to be named: "connection failed" sends the user looking
    // at the origin when the problem is their own interface.
    assert!(
        err.to_string().contains("Vanished"),
        "the error should name the adapter, got: {err}"
    );
    // And it must move the work rather than fail the download outright.
    assert_eq!(err.retryability(), voltget_core::Retryability::SwitchInterface);
}

#[tokio::test]
async fn an_adapter_with_no_address_for_the_family_is_refused_not_guessed() {
    use voltget_core::net::bind::bound_socket;

    // An adapter that is up but has no IPv4 address cannot carry an IPv4
    // connection. There is no correct guess to make here, so the only safe
    // answer is to refuse — picking "some other source" is how traffic leaves
    // by an interface the user did not choose.
    let mut iface = (*loopback_iface(951, "V6Only", "127.0.0.1")).clone();
    iface.ipv4.clear();
    let iface = Arc::new(iface);

    let dest: std::net::SocketAddr = "127.0.0.1:80".parse().unwrap();
    let err = bound_socket(&iface, &dest)
        .expect_err("an adapter with no IPv4 source must not carry an IPv4 connection");
    assert!(
        err.to_string().contains("V6Only") && err.to_string().contains("IPv4"),
        "the error should say which adapter lacks which family, got: {err}"
    );
}

#[tokio::test]
async fn a_missing_nic_never_leaks_the_download_out_of_another_route() {
    // The strong version of the claim, taken from the *origin's* view rather
    // than from anything the client says about itself: every connection that
    // arrives must come from the healthy adapter's source address. If the
    // vanished adapter had silently fallen back to the host's default route,
    // a second source address would show up here.
    let body = Behaviour::pseudo_random(512 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.max_range_len = Some(32 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("nic-no-leak");

    let ifaces = vec![
        loopback_iface(952, "Healthy", "127.0.0.1"),
        vanished_iface(953),
    ];

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), ifaces)
        .await
        .expect("one healthy adapter is enough to start");
    session
        .run(|_| {})
        .await
        .expect("the healthy adapter must carry the whole download");

    assert_eq!(
        std::fs::read(out.path()).unwrap(),
        body.as_ref(),
        "a vanished adapter must not corrupt or truncate the result"
    );

    let sources = origin.stats().sources();
    assert_eq!(
        sources.len(),
        1,
        "every connection must have come from the healthy adapter; saw {sources:?}"
    );
    assert!(
        sources.contains_key(&"127.0.0.1".parse::<std::net::IpAddr>().unwrap()),
        "the one source should be the healthy adapter's, saw {sources:?}"
    );
}

#[tokio::test]
async fn work_held_by_a_lost_link_is_reclaimed_by_the_survivor() {
    // A download configured across two links where one cannot bind at all.
    // Everything must end up on the survivor — not partly, all of it — and the
    // ledger has to say so, because "the file is correct" alone would also be
    // true if the engine had quietly downloaded it twice.
    //
    // Bytes from a response that was cut off are refetched rather than
    // committed: received is not durable, and the engine commits only what it
    // wrote and had acknowledged. That is what makes reclaim safe rather than a
    // source of duplicated ranges.
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    // Many small ranges, so the dead link is asked for work repeatedly rather
    // than failing once at the start and being forgotten.
    b.max_range_len = Some(32 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("nic-reclaim");

    let healthy = loopback_iface(954, "Survivor", "127.0.0.1");
    let ifaces = vec![healthy.clone(), vanished_iface(955)];

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let mut cfg = fast_config();
    cfg.chunk_policy.min_chunk = 8 * 1024;
    let session = DownloadSession::prepare(req, cfg, ifaces).await.unwrap();
    let summary = session
        .run(|_| {})
        .await
        .expect("the surviving link must carry the whole download");

    assert_eq!(
        std::fs::read(out.path()).unwrap(),
        body.as_ref(),
        "reclaimed work produced a file that differs from the origin"
    );

    let credited = summary
        .per_interface_bytes
        .get(&healthy.id)
        .copied()
        .unwrap_or(0);
    assert_eq!(
        credited,
        body.len() as u64,
        "every byte should be credited to the surviving link"
    );
    assert_eq!(
        summary.contributing_interfaces(),
        1,
        "a link that cannot bind must not be credited with bytes it never moved"
    );
}

// NOTE — physically removing and re-adding a network adapter while a download
// is running is BLOCKED BY ENVIRONMENT. It needs two real NICs and the rights
// to disable one, neither of which this test host has. What is covered above is
// the contract that makes such a loss safe: a socket for an absent adapter
// fails to bind, the failure names the adapter and moves the work, nothing
// leaks out of another route, and the bytes the lost link was holding are
// refetched correctly. The remaining uncovered step is the OS-level event
// itself, not the engine's response to it.

// ── Silent stalls ──────────────────────────────────────────────────────────
//
// Found by the real two-link validation: the last ~200 KB of a 756 MiB ISO
// sat for 15 s behind connections that had stopped delivering without
// closing. A connection that goes quiet mid-body gets no error, no EOF and no
// timeout, so the engine has to notice for itself — without mistaking a slow
// or briefly paused origin for a dead one.

/// Timeouts short enough to keep these tests quick, with the same ordering as
/// the defaults: takeover well before a connection is given up.
fn stall_config() -> SessionConfig {
    let mut cfg = fast_config();
    cfg.lease_idle_timeout = Duration::from_millis(500);
    cfg.body_idle_timeout = Duration::from_millis(1500);
    cfg
}

fn one_iface() -> Vec<Arc<NetInterface>> {
    vec![loopback_iface(961, "OnlyLink", "127.0.0.1")]
}

/// Connections close asynchronously after their owner drops them; give the
/// driver tasks a moment, and report what is still open.
async fn open_connections_after_settling(handle: &voltget_core::session::SessionHandle) -> u64 {
    let until = std::time::Instant::now() + Duration::from_secs(3);
    while handle.open_connections() > 0 && std::time::Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    handle.open_connections()
}

#[tokio::test]
async fn a_link_that_goes_silent_mid_body_does_not_hang_the_download() {
    if !loopback_aliases_available() {
        eprintln!("skipping: per-source stalls need distinct loopback aliases");
        return;
    }
    // The reproduction of the real-run defect, under the *default* policy.
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    // Every response to link B sends 32 KiB and then holds the socket open.
    b.stall_sources = vec![("127.0.0.2".parse().unwrap(), 32 * 1024)];
    b.throttle_by_source = vec![("127.0.0.1".parse().unwrap(), 2_000_000)];
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("silent-stall");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces())
        .await
        .unwrap();
    let handle = session.handle();

    let started = std::time::Instant::now();
    let summary = tokio::time::timeout(Duration::from_secs(90), session.run(|_| {}))
        .await
        .expect("the download hung behind a silent connection")
        .expect("the download failed");
    let elapsed = started.elapsed();

    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    // Link A alone needs ~2 s for 4 MiB. A silent link may cost one takeover
    // window, not the old 30 s lease timeout or the 60 s request timeout.
    assert!(
        elapsed < Duration::from_secs(15),
        "a silent link held the download for {elapsed:?}, per-link {:?}",
        summary.per_interface_bytes
    );
    assert!(origin.stats().stalled_responses.load(Ordering::Relaxed) > 0, "the fault never fired");
    assert_eq!(handle.live_workers(), 0, "a worker outlived the download");
    assert_eq!(open_connections_after_settling(&handle).await, 0, "a connection was left open");
}

#[tokio::test]
async fn a_connection_that_goes_silent_and_never_closes_is_abandoned_after_the_idle_timeout() {
    // One link, one connection, nobody to take the range over: only the body
    // inactivity timeout can rescue this download.
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let out = TempFile::new("silent-single");

    let mut cfg = stall_config();
    cfg.boost = BoostMode::SingleConnection;
    cfg.lease_idle_timeout = Duration::from_secs(60);
    // Armed before the preparation: since c12 its probe's request is the
    // download's first (from byte 0, its body the file's), so the one stall
    // lands on the download itself.
    origin.set(|b| {
        b.stall_sources = vec![("127.0.0.1".parse().unwrap(), 256 * 1024)];
        b.stall_limit = Some(1);
    });
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, one_iface()).await.unwrap();
    let handle = session.handle();

    let started = std::time::Instant::now();
    let summary = tokio::time::timeout(Duration::from_secs(30), session.run(|_| {}))
        .await
        .expect("a silent connection hung a single-link download")
        .expect("the download failed");
    let elapsed = started.elapsed();

    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    assert_eq!(origin.stats().stalled_responses.load(Ordering::Relaxed), 1);
    assert!(summary.boost.errors >= 1, "the stall was never reported as a failed attempt");
    assert!(
        elapsed >= Duration::from_millis(1500),
        "finished in {elapsed:?}, before the idle timeout could have fired"
    );
    assert!(elapsed < Duration::from_secs(10), "recovery took {elapsed:?}");
    assert_eq!(handle.live_workers(), 0);
    assert_eq!(open_connections_after_settling(&handle).await, 0);
}

#[tokio::test]
async fn a_pause_shorter_than_the_idle_timeout_is_not_treated_as_a_stall() {
    let body = Behaviour::pseudo_random(1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    // 800 ms of silence mid-body, under a 1.5 s inactivity limit.
    b.pause_sources = vec![(
        "127.0.0.1".parse().unwrap(),
        256 * 1024,
        Duration::from_millis(800),
    )];
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("brief-pause");

    let mut cfg = stall_config();
    cfg.boost = BoostMode::SingleConnection;
    cfg.lease_idle_timeout = Duration::from_secs(60);
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, one_iface()).await.unwrap();

    let started = std::time::Instant::now();
    let summary = session.run(|_| {}).await.unwrap();
    let elapsed = started.elapsed();

    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    assert!(elapsed >= Duration::from_millis(800), "the pause never happened: {elapsed:?}");
    assert_eq!(summary.boost.errors, 0, "a brief pause was treated as a failure");
    assert_eq!(summary.boost.redundant_bytes, 0, "a brief pause caused a refetch");
}

#[tokio::test]
async fn a_very_slow_but_steady_body_is_never_timed_out() {
    // ~4 s of transfer under a 1 s inactivity limit. A limit on total response
    // time would kill this; an inactivity limit must not.
    let body = Behaviour::pseudo_random(192 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(48_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("slow-steady");

    let mut cfg = stall_config();
    cfg.boost = BoostMode::SingleConnection;
    cfg.body_idle_timeout = Duration::from_secs(1);
    cfg.lease_idle_timeout = Duration::from_secs(60);
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, one_iface()).await.unwrap();

    let started = std::time::Instant::now();
    let summary = session.run(|_| {}).await.unwrap();
    let elapsed = started.elapsed();

    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    assert!(
        elapsed >= Duration::from_secs(3),
        "the body was not slow enough to prove anything: {elapsed:?}"
    );
    assert_eq!(summary.boost.errors, 0, "a slow, moving body was timed out");
    assert_eq!(summary.boost.redundant_bytes, 0);
}

#[tokio::test]
async fn a_stalled_range_is_taken_over_by_a_healthy_worker_without_duplicate_bytes() {
    if !loopback_aliases_available() {
        eprintln!("skipping: per-source stalls need distinct loopback aliases");
        return;
    }
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.stall_sources = vec![("127.0.0.2".parse().unwrap(), 32 * 1024)];
    b.throttle_by_source = vec![("127.0.0.1".parse().unwrap(), 2_000_000)];
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("takeover");

    // A long body timeout, so only a takeover can finish the stalled ranges.
    let mut cfg = stall_config();
    cfg.body_idle_timeout = Duration::from_secs(60);
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, two_ifaces()).await.unwrap();

    let started = std::time::Instant::now();
    let summary = tokio::time::timeout(Duration::from_secs(30), session.run(|_| {}))
        .await
        .expect("a stalled range was never taken over")
        .expect("the download failed");
    let elapsed = started.elapsed();

    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    assert!(elapsed < Duration::from_secs(8), "takeover took {elapsed:?}");

    let credited: u64 = summary.per_interface_bytes.values().sum();
    assert_eq!(
        credited,
        body.len() as u64,
        "useful bytes were double-counted or lost: {:?}",
        summary.per_interface_bytes
    );
    let a = summary.per_interface_bytes[&InterfaceId::new(901)];
    let b = summary.per_interface_bytes[&InterfaceId::new(902)];
    assert!(a > b, "the healthy link did not carry the stalled work: A {a}, B {b}");
}

#[tokio::test]
async fn shutdown_leaves_no_worker_or_connection_behind_an_obsolete_stall() {
    if !loopback_aliases_available() {
        eprintln!("skipping: per-source stalls need distinct loopback aliases");
        return;
    }
    // Every byte gets written by link A while link B's workers sit on silent
    // sockets they will never hear from again. Completion must not wait for
    // them, and must not leave them running.
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.stall_sources = vec![("127.0.0.2".parse().unwrap(), 16 * 1024)];
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("obsolete");

    let mut cfg = stall_config();
    cfg.body_idle_timeout = Duration::from_secs(600);
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, two_ifaces()).await.unwrap();
    let handle = session.handle();

    let bytes_done_at = Arc::new(std::sync::Mutex::new(None::<std::time::Instant>));
    let done = bytes_done_at.clone();
    let started = std::time::Instant::now();
    tokio::time::timeout(
        Duration::from_secs(30),
        session.run(move |p| {
            if p.total_bytes > 0 && p.committed_bytes == p.total_bytes {
                done.lock().unwrap().get_or_insert_with(std::time::Instant::now);
            }
        }),
    )
    .await
    .expect("completion waited on an obsolete worker")
    .expect("the download failed");
    let returned = std::time::Instant::now();

    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    assert!(origin.stats().stalled_responses.load(Ordering::Relaxed) > 0, "the fault never fired");
    if let Some(at) = *bytes_done_at.lock().unwrap() {
        // Workers leave within a wait tick; nothing should need the abort
        // backstop's two-second grace.
        assert!(
            returned.duration_since(at) < Duration::from_millis(1500),
            "run returned {:?} after the last byte",
            returned.duration_since(at)
        );
    }
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(handle.live_workers(), 0, "a worker task outlived run()");
    assert_eq!(
        open_connections_after_settling(&handle).await,
        0,
        "an obsolete connection was never closed"
    );
}

#[tokio::test]
async fn cancelling_while_a_worker_is_stalled_returns_promptly_and_resumes_cleanly() {
    // Pause in the app is a cancel that keeps progress. A stalled worker must
    // neither delay it nor lose what was already durable.
    let body = Behaviour::pseudo_random(1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.stall_sources = vec![("127.0.0.1".parse().unwrap(), 128 * 1024)];
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("cancel-stalled");

    let mut cfg = stall_config();
    cfg.boost = BoostMode::SingleConnection;
    cfg.body_idle_timeout = Duration::from_secs(600);
    cfg.lease_idle_timeout = Duration::from_secs(600);
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg.clone(), one_iface()).await.unwrap();
    let handle = session.handle();
    let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |p| seen.store(p.committed_bytes, Ordering::Relaxed)));

    // Wait until the worker is genuinely stuck on the silent socket with the
    // prefix before the stall written. The origin counts a stalled response
    // when it starts it, before a byte is sent, so that count alone said
    // nothing about the prefix: a fixed wait after it was usually enough,
    // and under load once was not (0 bytes restored). Written is enough:
    // the cancel's own checkpoint makes it durable.
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while origin.stats().stalled_responses.load(Ordering::Relaxed) == 0 || committed.load(Ordering::Relaxed) < 128 * 1024 {
        assert!(std::time::Instant::now() < until, "the stall never started after the prefix");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let cancelled_at = std::time::Instant::now();
    handle.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .expect("cancel waited on a stalled worker")
        .unwrap();
    let took = cancelled_at.elapsed();
    assert!(matches!(result, Err(Error::Cancelled)), "got {result:?}");
    assert!(took < Duration::from_secs(1), "cancel took {took:?}");
    assert_eq!(handle.live_workers(), 0);
    assert_eq!(open_connections_after_settling(&handle).await, 0);

    // Resume with the fault gone: the stalled prefix must be kept, and the
    // result byte-exact.
    origin.set(|b| b.stall_sources.clear());
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let resumed = DownloadSession::prepare(req, cfg, one_iface()).await.unwrap();
    assert!(
        resumed.restored_bytes() >= 128 * 1024,
        "progress before the stall was lost: {} bytes restored",
        resumed.restored_bytes()
    );
    resumed.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

#[tokio::test]
async fn a_request_is_not_queued_behind_a_pooled_connection_still_streaming_a_body() {
    // The second cause found in the real run: an HTTP/1 connection went back
    // to the idle pool as soon as its response head arrived, so the next
    // request picked it up and waited in `ready()` for the first body to end —
    // for the full request timeout when that body had stalled.
    let body = Behaviour::pseudo_random(256 * 1024);
    let mut b = Behaviour::serving(body);
    b.stall_sources = vec![("127.0.0.1".parse().unwrap(), 1024)];
    b.stall_limit = Some(1);
    let origin = TestOrigin::start(b).await.unwrap();

    let opts = voltget_core::net::ClientConfigOpts {
        request_timeout: Duration::from_secs(3),
        ..Default::default()
    };
    let client = voltget_core::net::InterfaceClient::new(
        loopback_iface(962, "Pooled", "127.0.0.1"),
        voltget_core::net::tls::client_config().unwrap(),
        opts,
        Arc::new(std::sync::atomic::AtomicU64::new(1)),
    );
    let request = || {
        http::Request::get(origin.file_url())
            .header(http::header::RANGE, "bytes=0-65535")
            .body(http_body_util::Full::<bytes::Bytes>::default())
            .unwrap()
    };

    // Its body stalls after 1 KiB and is deliberately left unread.
    let first = client.send(request()).await.unwrap();
    let started = std::time::Instant::now();
    let second = tokio::time::timeout(Duration::from_secs(10), client.send(request()))
        .await
        .expect("second request hung")
        .expect("second request failed");
    assert_eq!(second.response.status(), 206);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the second request waited {:?} behind the first one's body",
        started.elapsed()
    );
    drop(first);
}

/// A connection that keeps completing responses is reused; the age limit is
/// a backstop, and a connection it retires is counted as aged, not idle.
#[tokio::test]
async fn a_productive_connection_is_reused_and_one_retired_for_age_is_counted_as_such() {
    use http_body_util::BodyExt;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    let request = || {
        http::Request::get(origin.file_url())
            .header(http::header::RANGE, "bytes=0-65535")
            .body(http_body_util::Full::<bytes::Bytes>::default())
            .unwrap()
    };
    let client_with = |opts: voltget_core::net::ClientConfigOpts| {
        voltget_core::net::InterfaceClient::new(
            loopback_iface(963, "Aged", "127.0.0.1"),
            voltget_core::net::tls::client_config().unwrap(),
            opts,
            Arc::new(std::sync::atomic::AtomicU64::new(1)),
        )
    };
    let two_requests = |client: voltget_core::net::InterfaceClient| async move {
        for _ in 0..2 {
            let r = client.send(request()).await.unwrap();
            let body = r.response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.len(), 65536);
        }
        client
    };

    // The default: a backstop far beyond one request, so a connection that
    // just completed a response goes straight on to the next one.
    let defaults = voltget_core::net::ClientConfigOpts::default();
    assert!(defaults.max_connection_age >= Duration::from_secs(30 * 60), "{:?}", defaults.max_connection_age);
    let warm = two_requests(client_with(defaults)).await;
    assert_eq!((warm.connections_opened(), warm.retired_aged()), (1, 0));

    // Every connection already too old: the next request needs a new one,
    // and the one let go is counted for its age.
    let opts = voltget_core::net::ClientConfigOpts { max_connection_age: Duration::ZERO, ..Default::default() };
    let aged = two_requests(client_with(opts)).await;
    assert_eq!(aged.connections_opened(), 2);
    assert!(aged.retired_aged() >= 1, "retired for age: {}", aged.retired_aged());
    assert_eq!(aged.retired_idle(), 0, "not counted as idle");
}

/// Probes the origin was asked: the first byte alone (`bytes=0-0`, the Add
/// dialog's and a preparation over its connection), or since c12 the file
/// from its first byte (`bytes=0-`, a preparation's, whose answer is the
/// download's first request).
fn probes(origin: &TestOrigin) -> usize {
    origin.stats().requests().iter().filter(|r| matches!(r.range.as_deref(), Some("bytes=0-0" | "bytes=0-"))).count()
}

/// Preflight, reuse only: a download prepared again onto another destination
/// (renamed onto a free path, or moved to another category's folder) keeps
/// what its first preparation found out about the source, instead of probing
/// it again, and writes only where it ends up.
#[tokio::test]
async fn a_download_prepared_again_elsewhere_does_not_probe_its_source_again() {
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let (first, moved) = (TempFile::new("probed-first"), TempFile::new("probed-moved"));

    let session = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), first.path()).unwrap(), fast_config(), one_iface())
        .await
        .unwrap();
    assert_eq!(probes(&origin), 1);
    let requests = origin.stats().total_requests.load(Ordering::Relaxed);

    let mut again = DownloadRequest::new(origin.file_url(), moved.path()).unwrap();
    again.allow_origin_file_name = false;
    let session = DownloadSession::prepare_probed(again, fast_config(), session.into_probed()).await.unwrap();
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), requests, "nothing asked of the origin again");
    assert_eq!(session.identity().size, body.len() as u64, "the probe's answer is kept");

    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(moved.path()).unwrap(), body.as_ref());
    assert!(!first.path().exists() && !first.part().exists(), "nothing written where it was first prepared");
    assert_eq!(probes(&origin), 1, "one probe for the whole download");
}

/// A partial file at the new destination could have changed how the source
/// was resolved, so the earlier answer is not trusted there: the source is
/// probed again, over the clients the first preparation opened.
#[tokio::test]
async fn bytes_already_at_the_new_destination_have_the_source_probed_again() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    let (first, moved) = (TempFile::new("probed-again-first"), TempFile::new("probed-again-moved"));
    let session = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), first.path()).unwrap(), fast_config(), one_iface())
        .await
        .unwrap();
    assert_eq!(probes(&origin), 1);

    std::fs::write(moved.part(), vec![7u8; 4096]).unwrap();
    let mut again = DownloadRequest::new(origin.file_url(), moved.path()).unwrap();
    again.allow_origin_file_name = false;
    let reprobed = DownloadSession::prepare_probed(again, fast_config(), session.into_probed()).await.unwrap();
    assert_eq!(probes(&origin), 2, "probed again for a destination with bytes on it");
    drop(reprobed);
    let _ = std::fs::remove_file(moved.part());
}

/// Preflight, reuse only: the Add dialog's probe leaves its connection open,
/// and the download it confirms is prepared over it. The source is asked
/// again (revalidated), but without a new connection: no DNS, TCP or TLS.
#[tokio::test]
async fn a_download_prepared_over_its_dialogs_probe_reuses_the_connection() {
    let body = Behaviour::pseudo_random(512 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let out = TempFile::new("prepared-over");
    let cfg = fast_config();

    let transport = voltget_core::session::Transport::new(&one_iface(), &cfg.client).unwrap();
    voltget_core::session::probe_http_at_once(transport.clients(), &origin.file_url(), &RequestContext::default()).await.unwrap();
    assert_eq!((probes(&origin), origin.stats().connections_total()), (1, 1), "the dialog's probe");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare_over(req, cfg, one_iface(), transport).await.unwrap();
    assert_eq!(probes(&origin), 2, "revalidated when the download was confirmed");
    assert_eq!(origin.stats().connections_total(), 1, "over the probe's connection");

    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

/// Clients made with other options (another proxy, other timeouts) would
/// carry the download differently: none of them is used.
#[tokio::test]
async fn clients_made_with_other_options_do_not_carry_the_download() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let out = TempFile::new("prepared-over-other");
    let cfg = fast_config();
    let mut other = cfg.client.clone();
    other.request_timeout += Duration::from_secs(1);
    let transport = voltget_core::session::Transport::new(&one_iface(), &other).unwrap();
    voltget_core::session::probe_http_at_once(transport.clients(), &origin.file_url(), &RequestContext::default()).await.unwrap();

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare_over(req, cfg, one_iface(), transport).await.unwrap();
    assert_eq!(origin.stats().connections_total(), 2, "a connection of the download's own");
    drop(session);
}

/// Dropping `run` stops the download: its workers are tasks of their own and
/// used to outlive it, fetching the rest of the file at full speed and keeping
/// the part file open. The Core drops a session's future when it aborts a
/// download that did not stop in time (removal, shutdown).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_a_running_download_stops_its_workers() {
    let body = Behaviour::pseudo_random(16 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(1_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("dropped-run");

    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, SessionConfig::default(), one_iface()).await.unwrap();
    let handle = session.handle();
    let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = std::time::Instant::now() + Duration::from_secs(20);
    while committed.load(Ordering::Relaxed) < 512 * 1024 {
        assert!(std::time::Instant::now() < until, "the download never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    running.abort();
    let _ = running.await;

    let until = std::time::Instant::now() + Duration::from_secs(5);
    while handle.live_workers() > 0 {
        assert!(std::time::Instant::now() < until, "{} workers outlived their session", handle.live_workers());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(open_connections_after_settling(&handle).await, 0, "a connection outlived its session");
    // Every response ends (the origin notices the closed sockets at its next
    // paced write) and no new one is asked for.
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while origin.stats().active_responses.load(Ordering::Relaxed) > 0 {
        assert!(std::time::Instant::now() < until, "the origin was still sending after the session was dropped");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let requests: u64 = origin.stats().sources().values().sum();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(origin.stats().sources().values().sum::<u64>(), requests, "a dropped session sent another request");
    // The part file is let go: it can be deleted, as a removal does.
    let part = voltget_core::partial::part_path(out.path());
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while part.exists() && std::fs::remove_file(&part).is_err() {
        assert!(std::time::Instant::now() < until, "the part file is still held open");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A two-link download that is killed part way resumes on both links and
/// fetches only what it did not already have durably — measured at the
/// origin, not taken from the engine's own restored-bytes figure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_two_link_download_resumes_without_refetching_what_it_already_has() {
    if !loopback_aliases_available() {
        eprintln!("skipping: needs distinct loopback aliases");
        return;
    }
    // Production chunk sizing: the leases, steals and split points are the
    // ones a real download uses, so the overlap measured here is real waste.
    // Both runs start at two a link, the level the bound below was set at.
    // At the size-based start (eight, four a link) more leases are split,
    // and each split seam re-sends what was in flight: 2.0–4.1 % over the
    // missing bytes alone and past 5 % in a loaded test binary, against
    // 0.9–1.8 % at two (Advanced E). That cost belongs to the start rule and
    // is recorded with it; this test keeps guarding the splitting rule.
    let hints: std::collections::BTreeMap<_, _> = two_ifaces().iter().map(|i| (i.id, 2)).collect();
    let cfg = || SessionConfig {
        telemetry_interval: Duration::from_millis(50),
        checkpoint_interval: Duration::from_millis(100),
        start_hints: hints.clone(),
        ..SessionConfig::default()
    };
    let body = Behaviour::pseudo_random(32 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(2_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("resume-2link");

    {
        let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
        let session = DownloadSession::prepare(req, cfg(), two_ifaces()).await.unwrap();
        // Interrupted at a point in the transfer, not a point in time: a
        // faster engine finished nearly everything in a fixed 3 s, leaving a
        // remainder small enough for one adapter.
        let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let seen = committed.clone();
        let handle = tokio::spawn(async move {
            session
                .run(move |s| seen.store(s.committed_bytes, std::sync::atomic::Ordering::Relaxed))
                .await
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while committed.load(std::sync::atomic::Ordering::Relaxed) < body.len() as u64 / 4 {
            assert!(std::time::Instant::now() < deadline, "the first run never reached a quarter");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Let one more checkpoint land, then stop as a crash would.
        tokio::time::sleep(Duration::from_millis(150)).await;
        handle.abort();
        let _ = handle.await;
    }

    // From before the resume's preparation: its probe's request is its first
    // worker's (c12), from the first byte it is missing.
    let resumed_at = std::time::Instant::now();
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg(), two_ifaces()).await.unwrap();
    let restored = session.restored_bytes();
    let kept = session.restored_ranges();
    assert!(restored > 0 && restored < body.len() as u64, "restored {restored}");

    origin.set(|b| b.throttle_bps = Some(8_000_000));
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref(), "resumed file must be exact");

    let after: Vec<_> = origin
        .stats()
        .spans()
        .into_iter()
        .filter(|s| s.first_byte.is_some_and(|t| t >= resumed_at))
        .collect();
    let sent: u64 = after.iter().map(|s| s.end - s.start).sum();
    let missing = body.len() as u64 - restored;
    let sources: std::collections::BTreeSet<_> = after.iter().map(|s| s.source).collect();
    println!(
        "restored {restored}, missing {missing}, origin sent {sent} after resuming, from {sources:?}; per adapter {:?};          received but not committed {}",
        summary.per_interface_bytes,
        summary.boost.redundant_bytes
    );
    {
        // The 16 KiB before each boundary the resume went on from, each once
        // (B-28's witness of the bytes kept there), are taken out first.
        let v: Vec<(u64, u64)> = after.iter().map(|s| (s.start, s.end)).filter(|r| r.1 > r.0).collect();
        let (mut v, witnessed) = voltget_testserver::without_resume_witnesses(&v, &kept, body.len() as u64).unwrap_or_else(|e| panic!("{e}"));
        println!("resume: {witnessed} boundaries witnessed");
        v.sort();
        let mut union = 0u64;
        let mut cur: Option<(u64, u64)> = None;
        for (a, b) in &v {
            match cur {
                Some((cs, ce)) if *a <= ce => cur = Some((cs, ce.max(*b))),
                Some((cs, ce)) => { union += ce - cs; cur = Some((*a, *b)); }
                None => cur = Some((*a, *b)),
            }
        }
        if let Some((cs, ce)) = cur { union += ce - cs; }
        println!("resume: union of ranges sent {union}, total sent {sent}, missing {missing}");
        // Every byte sent after resuming lies in the missing set. If a span
        // touched a restored range, the union would have to exceed `missing`
        // for the file to still be exact.
        assert_eq!(
            union, missing,
            "the resumed download must fetch exactly the missing ranges, and no restored ones"
        );
    }
    // Some bytes are sent twice when a live lease is split: whatever was
    // already in flight past the split point reaches both workers. That is
    // waste, not a correctness problem. It used to be measured here as 1.75x
    // the missing bytes and bounded at 2x; nearly all of that was the first
    // run's workers, still downloading after it was aborted. With them
    // stopped, and a split required to take at least twice what is in flight
    // to its victim, what is left is a sliver.
    println!("wire: {:?}", summary.boost.wire);
    assert!(
        sent <= missing + missing / 20,
        "sent {sent} bytes for {missing} missing: splitting is re-sending too much"
    );
    assert_eq!(summary.boost.wire.useful_bytes, missing, "useful bytes are the missing ones");
    assert_eq!(sources.len(), 2, "the resumed download should use both adapters: {sources:?}");
    // Nothing restored may be credited as downloaded again.
    let credited: u64 = summary.per_interface_bytes.values().sum();
    assert!(credited <= missing, "credited {credited} bytes for {missing} missing");
}

/// Real multi-WAN benchmark: every physical adapter alone, then all together,
/// against the same Range-capable origin. Prints, per run, each adapter's
/// source address, bytes and average rate, and the aggregate; checks that every
/// run produced the same file, and that it matches `VOLTGET_REAL_SHA256` when
/// given.
///
/// Needs at least two usable physical adapters (Ethernet, Wi-Fi, a USB/5G
/// tether) that can each reach the origin independently, and a large file on
/// an origin that honours Range:
///
/// ```text
/// set VOLTGET_REAL_URL=https://host/large-file.iso
/// set VOLTGET_REAL_SHA256=<published checksum>      (optional)
/// cargo test --release -p voltget-core --test multilink real_multiwan_benchmark -- --ignored --nocapture
/// ```
///
/// A local test origin does not qualify: it sits on one adapter's subnet, so a
/// second adapter has no independent route to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "requires two or more physical adapters and a Range-capable origin all of them can reach"]
async fn real_multiwan_benchmark() {
    use sha2::{Digest, Sha256};

    let Ok(url) = std::env::var("VOLTGET_REAL_URL") else {
        eprintln!("NOT REAL-HARDWARE VERIFIED: set VOLTGET_REAL_URL (see the doc comment)");
        return;
    };
    let expected = std::env::var("VOLTGET_REAL_SHA256").ok().map(|s| s.to_ascii_lowercase());
    let adapters: Vec<Arc<NetInterface>> = voltget_core::interfaces::enumerate()
        .unwrap()
        .into_iter()
        .filter(|i| i.eligible_by_default())
        .map(Arc::new)
        .collect();
    for a in &adapters {
        println!("adapter {:<24} {:?} source {:?} metered {:?}", a.name, a.kind, a.primary_ipv4(), a.metered_hint);
    }
    if adapters.len() < 2 {
        println!("NOT REAL-HARDWARE VERIFIED: {} usable adapter(s); need 2 or more", adapters.len());
        return;
    }

    let mut runs: Vec<(String, Vec<Arc<NetInterface>>)> =
        adapters.iter().map(|a| (format!("{} alone", a.name), vec![a.clone()])).collect();
    runs.push(("all together".into(), adapters.clone()));

    let mut hashes = std::collections::BTreeSet::new();
    for (label, links) in runs {
        let out = TempFile::new("realwan");
        let req = DownloadRequest::new(url.clone(), out.path()).unwrap();
        let session = DownloadSession::prepare(req, SessionConfig::default(), links.clone()).await.unwrap();
        let started = std::time::Instant::now();
        let summary = session.run(|_| {}).await.unwrap();
        let secs = started.elapsed().as_secs_f64();
        let hash = hex::encode(Sha256::digest(std::fs::read(out.path()).unwrap()));
        println!("\n### {label}: {:.2} s, {:.1} Mbps aggregate, sha256 {hash}", secs, summary.total_bytes as f64 * 8.0 / secs / 1e6);
        println!("| Adapter | Source IP | Bytes | Avg Mbps |\n|---|---|---|---|");
        for l in &links {
            let b = summary.per_interface_bytes.get(&l.id).copied().unwrap_or(0);
            println!("| {} | {:?} | {b} | {:.1} |", l.name, l.primary_ipv4(), b as f64 * 8.0 / secs / 1e6);
        }
        println!("| **Aggregate** | | {} | {:.1} |", summary.total_bytes, summary.total_bytes as f64 * 8.0 / secs / 1e6);
        if let Some(e) = &expected {
            assert_eq!(&hash, e, "{label}: the file does not match the published checksum");
        }
        hashes.insert(hash);
    }
    assert_eq!(hashes.len(), 1, "runs produced different files: {hashes:?}");
}

// ── Phase 9: the adapter set of a running download ─────────────────────────
//
// `SessionHandle::set_interfaces` is how the Core tells a running download
// which adapters it may use now. Each test drives a real download through
// loopback aliases acting as adapters, changes the list mid-flight, and reads
// the origin's own per-source record of what it served, and when.

/// Run a download of `size` at `bps` per connection on `start`, calling
/// `change` once `at_fraction` of it is committed. Returns the summary (or
/// error), the moment of the change, and the origin.
async fn with_change(
    size: usize,
    bps: u64,
    start: Vec<Arc<NetInterface>>,
    at_fraction: f64,
    change: impl FnOnce(&voltget_core::session::SessionHandle) + Send + 'static,
) -> (voltget_core::Result<voltget_core::session::DownloadSummary>, std::time::Instant, TestOrigin, Vec<u8>) {
    let body = Behaviour::pseudo_random(size);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(bps);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("adapter-set");
    let cfg = SessionConfig { telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, start).await.unwrap();
    let handle = session.handle();
    let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = committed.clone();
    let run = tokio::spawn(async move { session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)).await });
    let threshold = (size as f64 * at_fraction) as u64;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while committed.load(Ordering::Relaxed) < threshold {
        assert!(std::time::Instant::now() < deadline, "never reached {at_fraction}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let changed_at = std::time::Instant::now();
    change(&handle);
    let result = run.await.unwrap();
    let got = std::fs::read(out.path()).unwrap_or_default();
    let exact = got == body.as_ref();
    (result, changed_at, origin, if exact { vec![1] } else { vec![] })
}

fn served_after(origin: &TestOrigin, source: &str, after: std::time::Instant) -> u64 {
    let ip: std::net::IpAddr = source.parse().unwrap();
    origin
        .stats()
        .spans()
        .iter()
        .filter(|s| s.source == ip && s.first_byte.is_some_and(|t| t >= after))
        .map(|s| s.end - s.start)
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_adapter_that_becomes_available_joins_a_running_download() {
    if !loopback_aliases_available() {
        eprintln!("skipping: needs distinct loopback aliases");
        return;
    }
    let a = loopback_iface(901, "TestLinkA", "127.0.0.1");
    let b = loopback_iface(902, "TestLinkB", "127.0.0.2");
    let both = vec![a.clone(), b];
    let (result, changed_at, origin, exact) =
        with_change(24 * 1024 * 1024, 2_000_000, vec![a], 0.15, move |h| h.set_interfaces(both)).await;
    let summary = result.expect("download completes");
    assert!(!exact.is_empty(), "file must be exact");
    let joined = served_after(&origin, "127.0.0.2", changed_at);
    assert!(joined > 1024 * 1024, "the new adapter carried only {joined} bytes");
    assert_eq!(summary.contributing_interfaces(), 2, "{:?}", summary.per_interface_bytes);
    let credited: u64 = summary.per_interface_bytes.values().sum();
    assert_eq!(credited, 24 * 1024 * 1024, "credit adds up to the file");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_excluded_adapter_carries_nothing_more_and_the_others_finish() {
    if !loopback_aliases_available() {
        eprintln!("skipping: needs distinct loopback aliases");
        return;
    }
    let a = loopback_iface(901, "TestLinkA", "127.0.0.1");
    let b = loopback_iface(902, "TestLinkB", "127.0.0.2");
    let only_a = vec![a.clone()];
    let (result, changed_at, origin, exact) =
        with_change(24 * 1024 * 1024, 2_000_000, vec![a, b], 0.2, move |h| h.set_interfaces(only_a)).await;
    result.expect("the remaining adapter finishes");
    assert!(!exact.is_empty(), "file must be exact");
    // Applied at the next supervisor tick (50 ms); an in-flight response
    // stands down at its next frame. No request is *started* on it after.
    let grace = changed_at + Duration::from_millis(300);
    let late = served_after(&origin, "127.0.0.2", grace);
    assert_eq!(late, 0, "the excluded adapter was served {late} bytes after it was excluded");
    let still_served: u64 = origin
        .stats()
        .spans()
        .iter()
        .filter(|s| s.source == "127.0.0.2".parse::<std::net::IpAddr>().unwrap())
        .filter(|s| s.last_byte.is_some_and(|t| t > grace))
        .map(|s| s.end - s.start)
        .sum();
    assert_eq!(still_served, 0, "a response on the excluded adapter kept flowing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_adapter_whose_address_changes_moves_to_the_new_address() {
    if !loopback_aliases_available() {
        eprintln!("skipping: needs distinct loopback aliases");
        return;
    }
    let a = loopback_iface(901, "TestLinkA", "127.0.0.1");
    let b_old = loopback_iface(902, "TestLinkB", "127.0.0.2");
    // Same adapter (same index), new DHCP lease.
    let b_new = loopback_iface(902, "TestLinkB", "127.0.0.3");
    let moved = vec![a.clone(), b_new];
    let (result, changed_at, origin, exact) =
        with_change(24 * 1024 * 1024, 2_000_000, vec![a, b_old], 0.2, move |h| h.set_interfaces(moved)).await;
    let summary = result.expect("download completes");
    assert!(!exact.is_empty(), "file must be exact");
    let grace = changed_at + Duration::from_millis(300);
    assert_eq!(served_after(&origin, "127.0.0.2", grace), 0, "the old address was still used");
    assert!(served_after(&origin, "127.0.0.3", changed_at) > 1024 * 1024, "the new address was not used");
    // One adapter, one credit: the new address continues the old one's.
    assert_eq!(summary.per_interface_bytes.len(), 2, "{:?}", summary.per_interface_bytes);
    let credited: u64 = summary.per_interface_bytes.values().sum();
    assert_eq!(credited, 24 * 1024 * 1024);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn excluding_every_adapter_stops_the_download_instead_of_using_one() {
    let a = loopback_iface(901, "TestLinkA", "127.0.0.1");
    let (result, changed_at, origin, _) =
        with_change(24 * 1024 * 1024, 2_000_000, vec![a], 0.2, move |h| h.set_interfaces(Vec::new())).await;
    let err = result.expect_err("nothing may carry the rest");
    assert!(err.to_string().contains("not allowed"), "{err}");
    let late = served_after(&origin, "127.0.0.1", changed_at + Duration::from_millis(300));
    assert_eq!(late, 0);
}

/// The origin's own answer on one adapter is the reason a probe failed, not
/// another adapter's failure to reach it at all. Otherwise a refused login
/// (401) on the adapter that works becomes "connection refused" from one that
/// cannot route there, and a download that can never succeed is retried as a
/// network fault. Found in desktop QA with Ethernet and Wi-Fi on different
/// networks.
#[tokio::test]
async fn the_origins_refusal_is_the_reason_even_when_another_adapter_cannot_reach_it() {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.require_login = Some(voltget_testserver::TestLogin::new("u", "p", voltget_testserver::LoginScheme::Basic));
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("refusal");
    // The first adapter reaches the origin; the second has an address this
    // machine does not own, so it cannot even connect.
    let ifaces = vec![loopback_iface(961, "Reaches", "127.0.0.1"), loopback_iface(962, "Elsewhere", "198.51.100.7")];
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let err = match DownloadSession::prepare(req, fast_config(), ifaces).await {
        Ok(_) => panic!("no login was given: the origin refuses"),
        Err(e) => e,
    };
    assert!(matches!(err, Error::Status { status: 401, .. }), "the origin said 401; got {err}");
}

// ── Probing adapters in a staggered race ───────────────────────────────────
//
// An adapter that cannot reach the origin used to hold the probe up for its
// whole connect (or request) timeout, because adapters were probed strictly
// one after another. Here the unreachable adapter's requests are accepted and
// never answered (`hold_sources`), so without the race each of these waits
// the full 60 s request timeout.

/// How long a probe may take when one adapter can answer: well under any
/// timeout, generous for a loaded CI machine.
const PROMPT: Duration = Duration::from_secs(4);

fn held_and_good() -> Vec<Arc<NetInterface>> {
    // The adapter that cannot reach the origin is first, as the old
    // one-after-another order would have tried it.
    vec![loopback_iface(971, "Nowhere", "127.0.0.2"), loopback_iface(972, "Reaches", "127.0.0.1")]
}

fn held(b: &mut Behaviour) {
    b.hold_sources = vec!["127.0.0.2".parse().unwrap()];
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_adapter_that_cannot_reach_the_origin_does_not_hold_up_one_that_can() {
    if !loopback_aliases_available() {
        eprintln!("skipping: needs distinct loopback aliases");
        return;
    }
    let body = Behaviour::pseudo_random(256 * 1024);
    let mut b = Behaviour::serving(body.clone());
    held(&mut b);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("probe-held");
    let started = std::time::Instant::now();
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), held_and_good()).await.unwrap();
    assert!(started.elapsed() < PROMPT, "the probe waited {:?} for an adapter that cannot reach the origin", started.elapsed());
    tokio::time::timeout(Duration::from_secs(30), session.run(|_| {})).await.expect("download hung").unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_login_is_the_answer_at_once_when_another_adapter_cannot_reach_the_origin() {
    if !loopback_aliases_available() {
        eprintln!("skipping: needs distinct loopback aliases");
        return;
    }
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.require_login = Some(voltget_testserver::TestLogin::new("u", "p", voltget_testserver::LoginScheme::Basic));
    held(&mut b);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("probe-401");
    let started = std::time::Instant::now();
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let err = match DownloadSession::prepare(req, fast_config(), held_and_good()).await {
        Ok(_) => panic!("no login was given: the origin refuses"),
        Err(e) => e,
    };
    assert!(matches!(err, Error::Status { status: 401, .. }), "the origin said 401; got {err}");
    assert!(started.elapsed() < PROMPT, "the refusal took {:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_404_is_the_answer_at_once_when_another_adapter_times_out() {
    if !loopback_aliases_available() {
        eprintln!("skipping: needs distinct loopback aliases");
        return;
    }
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.force_status = Some(404);
    held(&mut b);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("probe-404");
    let started = std::time::Instant::now();
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let err = match DownloadSession::prepare(req, fast_config(), held_and_good()).await {
        Ok(_) => panic!("the origin has no such file"),
        Err(e) => e,
    };
    assert!(matches!(err, Error::Status { status: 404, .. }), "the origin said 404; got {err}");
    assert!(started.elapsed() < PROMPT, "the 404 took {:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proxy_one_adapter_cannot_use_does_not_stop_the_other() {
    if !loopback_aliases_available() {
        eprintln!("skipping: needs distinct loopback aliases");
        return;
    }
    let body = Behaviour::pseudo_random(128 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let proxy = voltget_testserver::TestProxy::start(voltget_testserver::TestProxyKind::Http, None).await.unwrap();
    proxy.stats.refuse_clients.lock().unwrap().push("127.0.0.2".parse().unwrap());
    let mut cfg = fast_config();
    cfg.client.proxy = Some(Arc::new(voltget_core::net::proxy::Proxy::new(
        voltget_core::net::proxy::ProxyKind::Http,
        "127.0.0.1",
        proxy.port(),
    )));
    let out = TempFile::new("probe-proxy");
    let started = std::time::Instant::now();
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let session = DownloadSession::prepare(req, cfg, held_and_good()).await.unwrap();
    assert!(started.elapsed() < PROMPT, "the probe took {:?}", started.elapsed());
    tokio::time::timeout(Duration::from_secs(30), session.run(|_| {})).await.expect("download hung").unwrap();
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
    assert!(proxy.stats.tunnels.load(Ordering::Relaxed) > 0, "the download went through the proxy");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn when_no_adapter_can_reach_the_origin_the_failure_is_a_network_one() {
    if !loopback_aliases_available() {
        eprintln!("skipping: needs distinct loopback aliases");
        return;
    }
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.hold_sources = vec!["127.0.0.1".parse().unwrap(), "127.0.0.2".parse().unwrap()];
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("probe-none");
    let mut cfg = fast_config();
    cfg.client.request_timeout = Duration::from_secs(2);
    let started = std::time::Instant::now();
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    let err = match DownloadSession::prepare(req, cfg, held_and_good()).await {
        Ok(_) => panic!("nothing reaches the origin"),
        Err(e) => e,
    };
    assert!(!matches!(err, Error::Status { .. }), "no origin answered; got {err}");
    assert!(err.retryability() != voltget_core::Retryability::Fatal, "a network failure is retried: {err}");
    // Both timed out together, not one after the other.
    assert!(started.elapsed() < Duration::from_secs(4), "took {:?}", started.elapsed());
}

/// A site that asks for a login, downloaded over two adapters: the winning
/// probe's answer is what every range is answered with, on both adapters.
/// (Two probes challenged at the same moment, which the stagger makes rare,
/// each have login state of their own: `auth::tests::a_detached_state_...`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_login_is_answered_on_every_adapter_of_a_download() {
    if !loopback_aliases_available() {
        eprintln!("skipping: needs distinct loopback aliases");
        return;
    }
    for scheme in [voltget_testserver::LoginScheme::Basic, voltget_testserver::LoginScheme::DigestSha256] {
        let body = Behaviour::pseudo_random(2 * 1024 * 1024);
        let mut b = Behaviour::serving(body.clone());
        b.require_login = Some(voltget_testserver::TestLogin::new("u", "p", scheme));
        b.throttle_bps = Some(4_000_000);
        let origin = TestOrigin::start(b).await.unwrap();
        let out = TempFile::new("probe-login");
        let mut req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
        req.context.login = Some(voltget_core::net::auth::Login { username: "u".into(), password: "p".into() });
        let session = DownloadSession::prepare(req, fast_config(), two_ifaces()).await.unwrap();
        session.run(|_| {}).await.unwrap();
        assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref(), "{scheme:?}");
    }
}

#[tokio::test]
async fn a_download_that_finishes_between_ticks_is_not_held_for_the_next_one() {
    let body = Behaviour::pseudo_random(256 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let out = TempFile::new("between-ticks");
    let req = DownloadRequest::new(origin.file_url(), out.path()).unwrap();
    // A tick far longer than the transfer: finishing must not wait for it.
    let cfg = SessionConfig { telemetry_interval: Duration::from_secs(10), ..SessionConfig::default() };
    let session = DownloadSession::prepare(req, cfg, vec![loopback_iface(905, "Quick", "127.0.0.1")]).await.unwrap();
    let started = std::time::Instant::now();
    session.run(|_| {}).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "held for the tick: {:?}", started.elapsed());
    assert_eq!(std::fs::read(out.path()).unwrap(), body.as_ref());
}

/// O3-4: what the job record treats as temporary, the resume file does not
/// record either. A redirect to another host, to a path carrying a token
/// (no signature-like query to give it away), is not the download's address.
#[tokio::test]
async fn a_redirect_to_another_host_is_not_written_to_the_resume_file() {
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.max_range_len = Some(64 * 1024);
    b.throttle_bps = Some(2 * 1024 * 1024);
    let cdn = TestOrigin::start(b).await.unwrap();
    // `localhost` is another host than the first origin's `127.0.0.1`.
    let tokened = format!("http://localhost:{}/t/8f14e45fceea167a5a36dedd4bea2543/file", cdn.addr().port());
    let mut first = Behaviour::serving(body.clone());
    first.redirect_to = Some((302, tokened));
    let first = TestOrigin::start(first).await.unwrap();

    let out = TempFile::new("cross-host-manifest");
    let req = DownloadRequest::new(first.url("/redirect-to"), out.path()).unwrap();
    let session = DownloadSession::prepare(req, fast_config(), two_ifaces()).await.unwrap();
    assert!(session.source_profile().temporary, "the job record's view: a redirect to another host is temporary");
    stop_partway(session, Duration::from_millis(300)).await;

    let manifest = ResumeStore::for_destination(out.path()).load().await.unwrap().expect("a checkpoint");
    assert!(manifest.bytes_committed > 0, "the setup needs a real checkpoint");
    assert!(!manifest.identity.final_url.contains("8f14e45f"), "the token reached the resume file: {}", manifest.identity.final_url);
    assert_eq!(manifest.identity.final_url, "");
}
