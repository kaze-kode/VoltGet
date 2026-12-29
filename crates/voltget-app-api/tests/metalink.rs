// SPDX-License-Identifier: AGPL-3.0-only
//! A Metalink address added as a download (MASTER PROMPT 2, C6): the
//! document's files become downloads with their mirrors and digests, a dead
//! address fails over to a listed mirror the digest vouches for, and a
//! mirror that serves other bytes never produces a finished file.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::Digest;
use voltget_app_api::{ChecksumAlgorithm, CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, ErrorCode, InterfaceSource, RetryTiming, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, Route, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(964),
        ipv6_if_index: 964,
        name: "Ethernet".into(),
        description: "synthetic loopback adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-metalink-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Dir(d)
}

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.retry_timing = RetryTiming { base: Duration::from_millis(100), cap: Duration::from_millis(300), tick: Duration::from_millis(50) };
    cfg.network_probe = Some(std::sync::Arc::new(|| true));
    VoltGetCore::start(cfg).await.unwrap()
}

async fn until(core: &VoltGetCore, id: DownloadId, want: impl Fn(DownloadState) -> bool) -> DownloadState {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = core.get_download(id).await.unwrap().summary.state;
        if want(s) {
            return s;
        }
        assert!(Instant::now() < deadline, "stuck in {s:?}: {:?}", core.get_download(id).await.unwrap().summary.error);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// A Metalink 4 document for one file at `urls` (best first).
fn document(name: &str, body: &[u8], urls: &[String]) -> String {
    let sha = hex::encode(sha2::Sha256::digest(body));
    let urls: String = urls.iter().enumerate().map(|(i, u)| format!("<url priority=\"{}\">{u}</url>", i + 1)).collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="{name}"><size>{}</size><hash type="sha-256">{sha}</hash>{urls}</file></metalink>"#,
        body.len()
    )
}

/// An origin that serves `meta` at `/tool.meta4`.
async fn publisher(meta: String) -> TestOrigin {
    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.routes.push(Route::new("/tool.meta4", "application/metalink4+xml", meta));
    TestOrigin::start(b).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metalink_becomes_its_file_named_and_checked_by_its_digest() {
    let dir = scratch("one");
    let body = Behaviour::pseudo_random(512 * 1024);
    let mirror = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let meta = document("tool-1.2.bin", &body, &[mirror.file_url()]);
    let publisher = publisher(meta).await;
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(publisher.url("/tool.meta4"), "")).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    assert!(d.summary.destination.ends_with("tool-1.2.bin"), "named by the document: {}", d.summary.destination);
    assert_eq!(std::fs::read(&d.summary.destination).unwrap(), body.as_ref());
    let deadline = Instant::now() + Duration::from_secs(10);
    while core.get_download(id).await.unwrap().checksum.unwrap().verified.is_none() {
        assert!(Instant::now() < deadline, "never checked");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let c = core.get_download(id).await.unwrap().checksum.unwrap();
    assert_eq!((c.spec.algorithm, c.verified), (ChecksumAlgorithm::Sha256, Some(true)));
    assert_eq!(core.snapshot().await.downloads.len(), 1, "the document itself is not a download");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dead_address_fails_over_to_a_mirror_the_digest_vouches_for() {
    let dir = scratch("failover");
    let body = Behaviour::pseudo_random(512 * 1024);
    let mut gone = Behaviour::serving(body.clone());
    gone.force_status = Some(404);
    let dead = TestOrigin::start(gone).await.unwrap();
    let mirror = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let publisher = publisher(document("tool.bin", &body, &[dead.file_url(), mirror.file_url()])).await;
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(publisher.url("/tool.meta4"), "")).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    assert_eq!(std::fs::read(&d.summary.destination).unwrap(), body.as_ref());
    assert_eq!(d.sources.unwrap().active, 1, "on the mirror");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_serving_other_bytes_never_becomes_the_file() {
    let dir = scratch("liar");
    let body = Behaviour::pseudo_random(512 * 1024);
    let mut other = body.to_vec();
    for b in other.iter_mut().step_by(997) {
        *b = b.wrapping_add(1);
    }
    let mut gone = Behaviour::serving(body.clone());
    gone.force_status = Some(404);
    let dead = TestOrigin::start(gone).await.unwrap();
    let liar = TestOrigin::start(Behaviour::serving(other)).await.unwrap();
    let publisher = publisher(document("tool.bin", &body, &[dead.file_url(), liar.file_url()])).await;
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(publisher.url("/tool.meta4"), "")).await.unwrap();
    // The dead address fails first; failover moves to the mirror, whose bytes
    // then fail the digest. Wait for that, the final answer: the download is
    // briefly Failed (the dead address's 404) with the mirror already chosen,
    // before failover starts it again, so the mirror's own failure is what is
    // waited for.
    let deadline = Instant::now() + Duration::from_secs(30);
    let d = loop {
        let d = core.get_download(id).await.unwrap();
        let on_mirror = d.sources.as_ref().is_some_and(|s| s.active == 1);
        let mirrors_answer = d.summary.error.as_ref().is_some_and(|e| e.code != ErrorCode::HttpNotFound);
        if d.summary.state == DownloadState::Failed && on_mirror && mirrors_answer {
            break d;
        }
        assert!(Instant::now() < deadline, "never failed on the mirror: {:?} {:?}", d.summary.state, d.summary.error);
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    assert_eq!(d.summary.error.as_ref().map(|e| e.code), Some(ErrorCode::IntegrityMismatch), "{:?}", d.summary.error);
    assert!(!Path::new(&d.summary.destination).exists(), "the wrong bytes never take the file's name");
    core.shutdown().await.unwrap();
}

// ── MP3 Phase F: a Metalink's mirrors feed the file at once ─────────────────

const BIG: usize = 16 * 1024 * 1024;

/// An origin serving `body` at `bps`, with its own ETag.
async fn mirror_at(body: bytes::Bytes, etag: &str, bps: u64) -> TestOrigin {
    let mut b = Behaviour::serving(body);
    b.etag = Some(format!("\"{etag}\""));
    b.origin_capacity_bps = Some(bps);
    TestOrigin::start(b).await.unwrap()
}

fn served(o: &TestOrigin) -> u64 {
    o.stats().bytes_served.load(std::sync::atomic::Ordering::Relaxed)
}

/// A Metalink 4 document with an MD5 only (the engine's own MD5, of `body`
/// written to a scratch file).
async fn md5_document(name: &str, body: &[u8], urls: &[String]) -> String {
    let tmp = std::env::temp_dir().join(format!("voltget-metalink-md5-fixture-{}.bin", std::process::id()));
    std::fs::write(&tmp, body).unwrap();
    let md5 = voltget_core::session::digest_file(&tmp, voltget_core::session::DigestAlgorithm::Md5).await.unwrap();
    let _ = std::fs::remove_file(&tmp);
    let urls: String = urls.iter().enumerate().map(|(i, u)| format!("<url priority=\"{}\">{u}</url>", i + 1)).collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="{name}"><size>{}</size><hash type="md5">{md5}</hash>{urls}</file></metalink>"#,
        body.len()
    )
}

/// The document's SHA-256 vouches for its mirrors: both feed the one file at
/// once, the file is exact, and each source is credited with what it wrote,
/// every byte once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metalinks_mirrors_feed_one_file_at_once() {
    let dir = scratch("together");
    let body = Behaviour::pseudo_random(BIG);
    let a = mirror_at(body.clone(), "a1", 4 * 1024 * 1024).await;
    let b = mirror_at(body.clone(), "b7", 4 * 1024 * 1024).await;
    let publisher = publisher(document("big.bin", &body, &[a.file_url(), b.file_url()])).await;
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(publisher.url("/tool.meta4"), "")).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    assert!(std::fs::read(&d.summary.destination).unwrap() == body.as_ref(), "the file is not byte-exact");
    let quarter = (BIG / 4) as u64;
    assert!(served(&a) > quarter && served(&b) > quarter, "both carried the file: {} and {}", served(&a), served(&b));
    let sources = d.sources.expect("its sources");
    let credited: u64 = sources.list.iter().map(|s| s.bytes_delivered).sum();
    assert_eq!(credited, BIG as u64, "each byte credited once: {:?}", sources.list.iter().map(|s| (s.id, s.bytes_delivered)).collect::<Vec<_>>());
    assert!(sources.list.iter().all(|s| s.bytes_delivered > 0), "both credited");
    core.shutdown().await.unwrap();
}

/// An MD5 proves nothing against a mirror that lies: the mirrors are for
/// failing over, one at a time, as before; the second is never asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_only_an_md5_the_mirrors_are_not_used_at_once() {
    let dir = scratch("md5");
    let body = Behaviour::pseudo_random(BIG);
    let a = mirror_at(body.clone(), "a1", 8 * 1024 * 1024).await;
    let b = mirror_at(body.clone(), "b7", 8 * 1024 * 1024).await;
    let publisher = publisher(md5_document("big.bin", &body, &[a.file_url(), b.file_url()]).await).await;
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(publisher.url("/tool.meta4"), "")).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    assert!(std::fs::read(&d.summary.destination).unwrap() == body.as_ref());
    assert_eq!(b.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0, "the second source was never asked");
    core.shutdown().await.unwrap();
}

/// A SHA-256 the file's own site published (`SameSource`) catches a damaged
/// transfer, not a lying mirror: it never vouches for mirrors to feed the
/// file at once. The engine would accept any SHA-2; this is the app's own
/// gate, on whose word the checksum stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checksum_from_the_files_own_site_never_vouches_for_mirrors() {
    let dir = scratch("samesource");
    let body = Behaviour::pseudo_random(BIG);
    let a = mirror_at(body.clone(), "a1", 8 * 1024 * 1024).await;
    let b = mirror_at(body.clone(), "b7", 8 * 1024 * 1024).await;
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(a.file_url(), "");
    req.mirrors = vec![b.file_url()];
    req.checksum = Some(voltget_app_api::ChecksumSpec {
        algorithm: ChecksumAlgorithm::Sha256,
        value: hex::encode(sha2::Sha256::digest(&body)),
        trust: voltget_app_api::ChecksumTrust::SameSource,
    });
    let id = core.create_download(req).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    assert!(std::fs::read(&d.summary.destination).unwrap() == body.as_ref());
    assert_eq!(b.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0, "the mirror was never asked");
    core.shutdown().await.unwrap();
}

/// A mirror that lies after it was proven (the same ETag, other bytes): the
/// SHA-256 catches it, the engine lets go of what the mirrors wrote, and the
/// next attempt (automatic) fetches only that from the first address, with
/// mirrors off. The download completes, exact, without the user.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_that_lies_after_it_was_proven_is_recovered_without_the_user() {
    let dir = scratch("turncoat");
    let body = Behaviour::pseudo_random(BIG);
    let a = mirror_at(body.clone(), "v1", 4 * 1024 * 1024).await;
    let b = mirror_at(body.clone(), "v1", 16 * 1024 * 1024).await;
    let mut bad = body.to_vec();
    for x in bad.iter_mut() {
        *x ^= 0x33;
    }
    let (stats, handle) = (b.shared_stats(), b.behaviour_handle());
    tokio::spawn(async move {
        while stats.bytes_served.load(std::sync::atomic::Ordering::Relaxed) < 512 * 1024 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        handle.lock().unwrap().body = bytes::Bytes::from(bad);
    });
    let publisher = publisher(document("big.bin", &body, &[a.file_url(), b.file_url()])).await;
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(publisher.url("/tool.meta4"), "")).await.unwrap();
    until(&core, id, |s| s == DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    assert!(std::fs::read(&d.summary.destination).unwrap() == body.as_ref(), "the file is not byte-exact");
    let c = d.checksum.expect("its checksum");
    assert_eq!(c.verified, Some(true));
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_that_is_not_a_metalink_is_refused_and_creates_nothing() {
    let dir = scratch("bad");
    let publisher = publisher("<html>not here</html>".into()).await;
    let core = start(&dir.0).await;
    assert!(core.create_download(CreateDownloadRequest::new(publisher.url("/tool.meta4"), "")).await.is_err());
    assert!(core.snapshot().await.downloads.is_empty());
    core.shutdown().await.unwrap();
}

// ── MP3 Phase M (M4): a Metalink document opened from this computer ─────────

/// What a download made from a document is: its address, name, sources and
/// checksum, as created (before any transfer has run).
async fn made(core: &VoltGetCore, id: DownloadId) -> (String, String, Vec<String>, Option<voltget_app_api::ChecksumSpec>) {
    let d = core.get_download(id).await.unwrap();
    let sources = d.sources.map(|s| s.list.into_iter().map(|s| s.url).collect()).unwrap_or_default();
    (d.summary.url, d.summary.file_name, sources, d.checksum.map(|c| c.spec))
}

fn requests(o: &TestOrigin) -> u64 {
    o.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed)
}

/// The same document, fetched from an address the user typed here and opened
/// from this computer, makes the same download: its address, name, mirrors
/// and SHA-256, which vouches for the mirrors either way (O3-10). Only where
/// its addresses may reach differs: typed here, the document is the user's
/// and its file completes from this computer; opened from disk, nothing says
/// where it came from, so its addresses (on loopback here) are refused and
/// never asked (O3-1).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_document_makes_the_fetched_ones_download_and_reaches_nothing_here() {
    let body = Behaviour::pseudo_random(512 * 1024);
    let a = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let b = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let meta = document("tool.bin", &body, &[a.file_url(), b.file_url()]);

    let fetched_dir = scratch("parity-fetched");
    let publisher = publisher(meta.clone()).await;
    let core = start(&fetched_dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(publisher.url("/tool.meta4"), "")).await.unwrap();
    let fetched = made(&core, id).await;
    until(&core, id, |s| s == DownloadState::Completed).await;
    let d = core.get_download(id).await.unwrap();
    assert_eq!(std::fs::read(&d.summary.destination).unwrap(), body.as_ref());
    core.shutdown().await.unwrap();
    let asked = (requests(&a), requests(&b));

    let local_dir = scratch("parity-local");
    let core = start(&local_dir.0).await;
    let ids = core.create_from_metalink_document(&meta, CreateDownloadRequest::new(String::new(), "")).await.unwrap();
    assert_eq!(ids.len(), 1, "one download per file the document names");
    let opened = made(&core, ids[0]).await;
    assert_eq!(opened, fetched, "the same download either way");
    assert_eq!(opened.2, [a.file_url(), b.file_url()], "its address, then its mirror");
    let spec = opened.3.expect("the document's digest");
    assert_eq!(
        (spec.algorithm, spec.trust, spec.value),
        (ChecksumAlgorithm::Sha256, voltget_app_api::ChecksumTrust::User, hex::encode(sha2::Sha256::digest(&body))),
        "a document opened here vouches for its mirrors with its SHA-2"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let d = loop {
        let d = core.get_download(ids[0]).await.unwrap();
        assert_ne!(d.summary.state, DownloadState::Completed, "a document's address reached this computer");
        if d.summary.state == DownloadState::Failed && d.summary.error.as_ref().is_some_and(|e| e.code == ErrorCode::BlockedDestination) {
            break d;
        }
        assert!(Instant::now() < deadline, "never refused: {:?} {:?}", d.summary.state, d.summary.error);
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    assert!(!Path::new(&d.summary.destination).exists(), "no file from an address here");
    // Failover to the mirror is refused the same way: neither was asked.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_ne!(core.get_download(ids[0]).await.unwrap().summary.state, DownloadState::Completed);
    assert_eq!((requests(&a), requests(&b)), asked, "an address in a local document was asked");
    core.shutdown().await.unwrap();
}

/// A local document larger than the bound a fetched one is read within is
/// refused whole: an error, and nothing created, though what it names is a
/// usable file. At the bound itself, the same document is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversize_local_document_is_refused_and_creates_nothing() {
    let dir = scratch("oversize");
    let core = start(&dir.0).await;
    let usable = document("tool.bin", b"sixteen bytes!!!", &["https://a.example/tool.bin".to_string()]);
    let padded = |n: usize| usable.replacen("</file>", &format!("</file>{}", " ".repeat(n)), 1);
    let max = voltget_media::metalink::MAX_DOCUMENT;
    let oversize = padded(max + 1 - usable.len());
    assert_eq!(oversize.len(), max + 1);
    let err = core.create_from_metalink_document(&oversize, CreateDownloadRequest::new(String::new(), "")).await.unwrap_err();
    assert!(matches!(&err, voltget_app_api::CoreApiError::InvalidRequest(m) if m.contains("too large")), "{err:?}");
    assert!(core.snapshot().await.downloads.is_empty(), "an oversize document created a download");
    let mut held = CreateDownloadRequest::new(String::new(), "");
    held.start_immediately = false;
    assert_eq!(core.create_from_metalink_document(&padded(max - usable.len()), held).await.unwrap().len(), 1, "at the bound it is read");
    core.shutdown().await.unwrap();
}

// Audit run 3 (lead voltget-browser-bridge/service.rs:handoff/metalink-document-expands-unconfirmed), the rest after 88384489. Written to fail there and pass once fixed.
/// A Metalink document from the browser may name at most 64 files: one
/// naming more is refused whole and creates nothing (the browser keeps its
/// download). A document the user opens here keeps the format's own bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_browser_document_naming_more_than_64_files_is_refused() {
    let dir = scratch("browser-cap");
    let core = start(&dir.0).await;
    let doc = |n: usize| {
        let files: String = (0..n).map(|i| format!(r#"<file name="f{i}.bin"><url>https://dl.invalid/f{i}.bin</url></file>"#)).collect();
        format!(r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink">{files}</metalink>"#)
    };
    let browser = || {
        let mut b = CreateDownloadRequest::new(String::new(), "");
        b.start_immediately = false;
        b.source = Some(voltget_app_api::DownloadSource { kind: voltget_app_api::DownloadSourceKind::BrowserHandoff, browser: None, private: false });
        b
    };
    let over = core.create_from_metalink_document(&doc(65), browser()).await;
    assert!(over.is_err(), "65 files from one browser download: {:?}", over.map(|v| v.len()));
    assert!(core.snapshot().await.downloads.is_empty(), "a refused document created a download");
    assert_eq!(core.create_from_metalink_document(&doc(64), browser()).await.unwrap().len(), 64, "at the bound it is read");
    // Control: the same 65 files, opened by the user, are read.
    let dir2 = scratch("browser-cap-user");
    let core2 = start(&dir2.0).await;
    let mut user = CreateDownloadRequest::new(String::new(), "");
    user.start_immediately = false;
    assert_eq!(core2.create_from_metalink_document(&doc(65), user).await.unwrap().len(), 65);
    core.shutdown().await.unwrap();
    core2.shutdown().await.unwrap();
}
