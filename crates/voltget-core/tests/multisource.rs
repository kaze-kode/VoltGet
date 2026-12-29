// SPDX-License-Identifier: AGPL-3.0-only
//! Verified simultaneous multi-source: one file, fed at once by the
//! download's own address and its mirrors, as links of the one engine.
//!
//! Two identities are kept apart here, and every test is about one of them:
//!
//! * **the file's**: the SHA-2 digest the finished file is checked against,
//!   and before anything from a mirror is written, byte windows of what is
//!   on disk compared with the same ranges from the mirror. It decides
//!   whether a source may contribute at all;
//! * **each source's HTTP identity**: its `ETag` and `Last-Modified`, the
//!   `If-Range` it is sent, and whether its responses still describe what it
//!   was proven to serve. Mirror A's validator is never held against
//!   mirror B, nor the download's against either.
//!
//! Every origin here is its own server on loopback, paced to a known
//! capacity, so a mirror adds real bandwidth. Its own test binary: the log is
//! captured process-wide and checked for addresses.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use sha2::{Digest, Sha256};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::LocalDestinations;
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, DownloadSummary, Mirror, SessionConfig};
use voltget_core::Error;
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
/// Each origin's capacity: two together finish in about half the time.
const CAPACITY: u64 = 6 * MIB;
const SIZE: usize = 16 * MIB as usize;

// ── the log, captured ──────────────────────────────────────────────────────

fn log_buffer() -> &'static Arc<Mutex<Vec<u8>>> {
    static BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(if std::env::var("VG_DIAG").is_ok() { tracing::Level::DEBUG } else { tracing::Level::INFO })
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

fn log_text() -> String {
    String::from_utf8_lossy(&log_buffer().lock().unwrap()).into_owned()
}

/// No address, port or validator of any origin anywhere in the log.
fn assert_log_is_clean(origins: &[&TestOrigin]) {
    let log = log_text();
    assert!(!log.contains("http://"), "the log contains an address:\n{log}");
    for o in origins {
        let port = format!(":{}", o.addr().port());
        assert!(!log.contains(&port), "the log contains an origin's port {port}:\n{log}");
    }
}

// ── fixtures ───────────────────────────────────────────────────────────────

fn iface(if_index: u32, name: &str, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: name.to_string(),
        description: "synthetic test adapter".to_string(),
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

/// This machine's LAN adapter for `ip`, with its real interface indexes:
/// Windows pins a connection only to an adapter it has, and one it will not
/// pin is not made (NET-D3b).
fn lan_iface(name: &str, ip: std::net::IpAddr) -> Arc<NetInterface> {
    let real = voltget_core::interfaces::enumerate()
        .ok()
        .and_then(|all| all.into_iter().find(|i| i.ipv4.iter().any(|a| std::net::IpAddr::V4(*a) == ip)))
        .expect("the adapter this machine's LAN address belongs to");
    let mut i = (*iface(real.id.if_index, name, &ip.to_string())).clone();
    i.ipv6_if_index = real.ipv6_if_index;
    Arc::new(i)
}

fn body() -> bytes::Bytes {
    Behaviour::pseudo_random(SIZE)
}

/// Another file of the same length: what a wrong mirror serves.
fn other_body() -> bytes::Bytes {
    let mut v = body().to_vec();
    for b in v.iter_mut() {
        *b ^= 0x5a;
    }
    bytes::Bytes::from(v)
}

/// An origin serving `body` at [`CAPACITY`], with these validators.
async fn origin(body: bytes::Bytes, etag: Option<&str>, last_modified: Option<&str>) -> TestOrigin {
    let mut b = Behaviour::serving(body);
    b.etag = etag.map(str::to_string);
    b.last_modified = last_modified.map(str::to_string);
    b.origin_capacity_bps = Some(CAPACITY);
    TestOrigin::start(b).await.unwrap()
}

fn mirror(o: &TestOrigin) -> Mirror {
    // Loopback is where these test origins are; a document's mirrors would
    // be `Mirror::from_document`.
    Mirror::new(o.file_url(), LocalDestinations::Allow)
}

struct Out(PathBuf);

impl Out {
    fn new(tag: &str) -> Self {
        let mut p = std::env::temp_dir();
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        p.push(format!("voltget-ms-{tag}-{}-{nanos}.bin", std::process::id()));
        Self(p)
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        ResumeStore::for_destination(&self.0).written_paths().iter().for_each(|p| {
            let _ = std::fs::remove_file(p);
        });
    }
}

fn sha256_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn request(primary: &TestOrigin, mirrors: Vec<Mirror>, out: &Out) -> DownloadRequest {
    let mut req = DownloadRequest::new(primary.file_url(), &out.0).unwrap();
    req.expected_sha256 = Some(sha256_hex(&body()));
    req.mirrors = mirrors;
    req
}

async fn download(req: DownloadRequest) -> voltget_core::Result<DownloadSummary> {
    download_on(41, req).await
}

/// Over an adapter of its own, so the log lines about it are this test's.
async fn download_on(if_index: u32, req: DownloadRequest) -> voltget_core::Result<DownloadSummary> {
    let _ = log_buffer();
    let session = DownloadSession::prepare(req, SessionConfig::default(), vec![iface(if_index, "TestLinkA", "127.0.0.1")]).await?;
    session.run(|_| {}).await
}

/// The log's lines about mirror lane 1 of adapter `if_index`.
fn about_mirror(if_index: u32) -> Vec<String> {
    about(&format!("if#{if_index}/m1"))
}

/// The log's lines about the link named `iface`.
fn about(iface: &str) -> Vec<String> {
    let tag = format!("iface={iface}");
    log_text()
        .lines()
        .filter(|l| l.split_whitespace().any(|w| w == tag))
        .map(str::to_string)
        .collect()
}

fn logged(lines: &[String], what: &str) -> bool {
    lines.iter().any(|l| l.contains(what))
}

/// The file is the file, and every byte of it was committed once.
fn assert_exact(s: &DownloadSummary, out: &Out) {
    let got = std::fs::read(&out.0).expect("the finished file");
    assert!(got == body().as_ref(), "the file is not byte-exact");
    assert_eq!(s.total_bytes, SIZE as u64);
    let per_source: u64 = s.per_source_bytes.values().sum();
    assert_eq!(per_source, SIZE as u64, "useful bytes by source: {:?}", s.per_source_bytes);
    let per_adapter: u64 = s.per_interface_bytes.values().sum();
    assert_eq!(per_adapter, SIZE as u64, "useful bytes by adapter: {:?}", s.per_interface_bytes);
    assert_eq!(s.boost.wire.useful_bytes, SIZE as u64);
}

fn share(s: &DownloadSummary, lane: u16) -> f64 {
    s.per_source_bytes.get(&lane).copied().unwrap_or(0) as f64 / s.total_bytes as f64
}

/// Waits until `o` has served `bytes`, then runs `f` on it.
fn after_served(o: &TestOrigin, bytes: u64, f: impl FnOnce(&mut Behaviour) + Send + 'static) {
    let stats = o.shared_stats();
    let handle = o.behaviour_handle();
    tokio::spawn(async move {
        while stats.bytes_served.load(std::sync::atomic::Ordering::Relaxed) < bytes {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        f(&mut handle.lock().unwrap());
    });
}

// ── the file's identity: who may contribute ───────────────────────────────

/// 1. Two servers, the same bytes, different strong ETags: both feed the
/// file at once, the file is exact, and every byte counts once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_mirrors_with_their_own_strong_etags_feed_one_file_at_once() {
    let p = origin(body(), Some("\"primary-v1\""), None).await;
    let m = origin(body(), Some("\"mirror-7Q\""), None).await;
    let out = Out::new("etag");
    let s = download(request(&p, vec![mirror(&m)], &out)).await.expect("the download");
    assert_exact(&s, &out);
    assert!(share(&s, 0) > 0.2 && share(&s, 1) > 0.2, "both sources carry the file: {:?}", s.per_source_bytes);
    assert_log_is_clean(&[&p, &m]);
}

/// 2. The same with only `Last-Modified`, different on each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_mirrors_with_their_own_dates_feed_one_file_at_once() {
    let p = origin(body(), None, Some("Wed, 21 Oct 2026 07:28:00 GMT")).await;
    let m = origin(body(), None, Some("Thu, 01 Jan 2026 00:00:00 GMT")).await;
    let out = Out::new("date");
    let s = download(request(&p, vec![mirror(&m)], &out)).await.expect("the download");
    assert_exact(&s, &out);
    assert!(share(&s, 0) > 0.2 && share(&s, 1) > 0.2, "both sources carry the file: {:?}", s.per_source_bytes);
}

/// 3. Each server is sent its own `If-Range`, and honours it: a validator of
/// another server's would get the whole file back (`200`), not the range.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_mirror_is_sent_its_own_if_range() {
    let p = origin(body(), Some("\"primary-v1\""), None).await;
    let m = origin(body(), Some("\"mirror-7Q\""), None).await;
    p.set(|b| b.honour_if_range = true);
    m.set(|b| b.honour_if_range = true);
    let out = Out::new("ifrange");
    let s = download(request(&p, vec![mirror(&m)], &out)).await.expect("the download");
    assert_exact(&s, &out);
    assert_eq!(p.stats().header_seen("if-range").as_deref(), Some("\"primary-v1\""));
    assert_eq!(m.stats().header_seen("if-range").as_deref(), Some("\"mirror-7Q\""));
    assert!(share(&s, 1) > 0.2, "the mirror carries the file: {:?}", s.per_source_bytes);
}

/// 5. A mirror whose metadata is the download's own (the same ETag, the
/// same date, the same length, ranges served) but whose bytes are not: it
/// never writes a byte, and the download finishes from its own address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_that_looks_right_but_serves_other_bytes_is_refused() {
    let p = origin(body(), Some("\"v1\""), Some("Wed, 21 Oct 2026 07:28:00 GMT")).await;
    let m = origin(other_body(), Some("\"v1\""), Some("Wed, 21 Oct 2026 07:28:00 GMT")).await;
    let out = Out::new("wrong");
    let s = download_on(45, request(&p, vec![mirror(&m)], &out)).await.expect("the download");
    assert_exact(&s, &out);
    assert_eq!(s.per_source_bytes.get(&1).copied().unwrap_or(0), 0, "the wrong mirror wrote nothing");
    let lines = about_mirror(45);
    assert!(logged(&lines, "this mirror serves another file") && logged(&lines, "reason=\"bytes\""), "{lines:?}");
    assert!(!logged(&lines, "mirror verified"), "{lines:?}");
    assert_log_is_clean(&[&p, &m]);
}

/// A mirror a document named may never reach this computer (O3-1), even
/// when the download's own address may: it is never contacted, and the file
/// comes whole from the download's own address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_documents_mirror_on_this_computer_is_never_contacted() {
    let p = origin(body(), Some("\"primary-v1\""), None).await;
    let m = origin(body(), Some("\"mirror-7Q\""), None).await;
    let out = Out::new("deny");
    let s = download_on(48, request(&p, vec![Mirror::from_document(m.file_url())], &out)).await.expect("from its own address");
    assert_exact(&s, &out);
    assert_eq!(m.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0, "the mirror was never contacted");
    assert_eq!(s.per_source_bytes.get(&1).copied().unwrap_or(0), 0);
}

/// Without a SHA-2 digest to prove the file by, mirrors are not used at once:
/// they are the caller's to fail over to, one at a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_sha2_digest_mirrors_are_not_fed_from_at_once() {
    let p = origin(body(), Some("\"primary-v1\""), None).await;
    let m = origin(body(), Some("\"mirror-7Q\""), None).await;
    for digest in [None, Some(voltget_core::session::DigestAlgorithm::Md5)] {
        let out = Out::new("nodigest");
        let mut req = request(&p, vec![mirror(&m)], &out);
        req.expected_sha256 = None;
        req.expected_digest = digest.map(|algorithm| voltget_core::session::ExpectedDigest {
            algorithm,
            hex: hex::encode(md5_of(&body())),
        });
        let s = download(req).await.expect("the download");
        assert!(std::fs::read(&out.0).unwrap() == body().as_ref());
        assert_eq!(s.per_source_bytes.keys().copied().collect::<Vec<_>>(), vec![0]);
    }
    assert_eq!(m.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0, "the mirror was never asked");
}

fn md5_of(b: &[u8]) -> Vec<u8> {
    use md5::Digest as _;
    md5::Md5::digest(b).to_vec()
}

// ── each source's HTTP identity: who stays ────────────────────────────────

/// 4. A mirror that republishes mid-download — a new ETag, other bytes — is
/// caught by its own validator on its next response and is out; nothing of
/// the new version is written, and the file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_that_changes_mid_transfer_is_removed_safely() {
    let p = origin(body(), Some("\"primary-v1\""), None).await;
    let m = origin(body(), Some("\"mirror-7Q\""), None).await;
    after_served(&m, 3 * MIB, |b| {
        b.etag = Some("\"mirror-8R\"".to_string());
        b.body = other_body();
    });
    let out = Out::new("mchange");
    let s = download_on(44, request(&p, vec![mirror(&m)], &out)).await.expect("the download");
    assert_exact(&s, &out);
    assert!(share(&s, 1) > 0.0, "the mirror carried part of the file before it changed");
    let lines = about_mirror(44);
    assert!(logged(&lines, "mirror verified"), "{lines:?}");
    assert!(logged(&lines, "reason=\"changed\""), "the change was seen: {lines:?}");
}

/// 6. The download's own address republishing (its validator only) once a
/// mirror is proven on its own evidence does not take the mirror with it:
/// the mirror finishes the file, and the digest proves it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_primary_changing_does_not_invalidate_a_proven_mirror() {
    let p = origin(body(), Some("\"primary-v1\""), None).await;
    let m = origin(body(), Some("\"mirror-7Q\""), None).await;
    let mstats = m.shared_stats();
    let phandle = p.behaviour_handle();
    tokio::spawn(async move {
        // Once the mirror has delivered, it was proven.
        while mstats.bytes_served.load(std::sync::atomic::Ordering::Relaxed) < 2 * MIB {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        phandle.lock().unwrap().etag = Some("\"primary-v2\"".to_string());
    });
    let out = Out::new("pchange");
    let s = download_on(46, request(&p, vec![mirror(&m)], &out)).await.expect("the download carries on from the mirror");
    assert_exact(&s, &out);
    assert!(share(&s, 1) > 0.3, "the mirror finished the file: {:?}", s.per_source_bytes);
    assert!(logged(&about("if#46"), "its proven mirrors carry on"), "{:?}", about("if#46"));
    assert!(!logged(&about_mirror(46), "serves another file"), "the mirror kept its standing");
}

/// Without a proven mirror, the download's own address changing ends the
/// download as it always has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_primary_changing_with_no_mirror_still_ends_the_download() {
    let p = origin(body(), Some("\"primary-v1\""), None).await;
    after_served(&p, 2 * MIB, |b| b.etag = Some("\"primary-v2\"".to_string()));
    let out = Out::new("pchange-alone");
    let e = download(request(&p, vec![], &out)).await.expect_err("the file changed");
    assert!(matches!(e, Error::ResourceChanged(_)), "{e:?}");
}

/// 7. A paused download keeps nothing of a mirror: not its address, not its
/// validator. The mirror republishing under a new ETag (the same bytes)
/// between the attempts changes nothing; it is proven again, by its bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_keeps_no_mirror_validator_and_proves_the_mirror_again() {
    let p = origin(body(), Some("\"primary-v1\""), None).await;
    let m = origin(body(), Some("\"mirror-7Q\""), None).await;
    let out = Out::new("resume");
    let session = DownloadSession::prepare(request(&p, vec![mirror(&m)], &out), SessionConfig::default(), vec![iface(41, "TestLinkA", "127.0.0.1")])
        .await
        .unwrap();
    let handle = session.handle();
    let pause = handle.clone();
    let e = session
        .run(move |snap| {
            if snap.committed_bytes >= 6 * MIB {
                pause.cancel();
            }
        })
        .await
        .expect_err("paused");
    assert!(matches!(e, Error::Cancelled), "{e:?}");
    let store = ResumeStore::for_destination(&out.0);
    let mut kept = String::new();
    for path in store.written_paths() {
        if let Ok(b) = std::fs::read(path) {
            kept.push_str(&String::from_utf8_lossy(&b));
        }
    }
    assert!(kept.contains("primary-v1"), "the download's own identity is kept");
    assert!(!kept.contains("mirror-7Q"), "a mirror's validator is never kept");
    assert!(!kept.contains(&format!(":{}", m.addr().port())), "a mirror's address is never kept");

    m.set(|b| b.etag = Some("\"mirror-8R\"".to_string()));
    let served_before = m.stats().bytes_served.load(std::sync::atomic::Ordering::Relaxed);
    let s = download(request(&p, vec![mirror(&m)], &out)).await.expect("the resumed download");
    let got = std::fs::read(&out.0).unwrap();
    assert!(got == body().as_ref(), "the file is not byte-exact");
    assert!(s.per_source_bytes.get(&1).copied().unwrap_or(0) > 0, "the mirror carried part of the rest: {:?}", s.per_source_bytes);
    assert!(m.stats().bytes_served.load(std::sync::atomic::Ordering::Relaxed) > served_before);
}

// ── F2: how sources behave, together ───────────────────────────────────────

/// An origin serving `body` at `bps`, strong ETag `etag`.
async fn origin_at(body: bytes::Bytes, etag: &str, bps: u64) -> TestOrigin {
    let mut b = Behaviour::serving(body);
    b.etag = Some(format!("\"{etag}\""));
    b.last_modified = None;
    b.origin_capacity_bps = Some(bps);
    TestOrigin::start(b).await.unwrap()
}

fn served(o: &TestOrigin) -> u64 {
    o.stats().bytes_served.load(std::sync::atomic::Ordering::Relaxed)
}

/// What a run saw: its result, how long it took, and when the start a
/// preview asked for was on disk.
struct Ran {
    result: voltget_core::Result<DownloadSummary>,
    elapsed: Duration,
    prefix_at: Option<Duration>,
}

/// A download over `links`, with `cfg`; `preview` asks for that much of the
/// start before the run begins.
async fn run_with(links: Vec<Arc<NetInterface>>, req: DownloadRequest, cfg: SessionConfig, preview: Option<u64>) -> Ran {
    let _ = log_buffer();
    let began = std::time::Instant::now();
    let session = match DownloadSession::prepare(req, cfg, links).await {
        Ok(s) => s,
        Err(e) => return Ran { result: Err(e), elapsed: began.elapsed(), prefix_at: None },
    };
    let handle = session.handle();
    if let Some(p) = preview {
        handle.want_prefix(p);
    }
    let prefix_at = Arc::new(Mutex::new(None));
    let seen = prefix_at.clone();
    let watch = {
        let handle = handle.clone();
        tokio::spawn(async move {
            let Some(p) = preview else { return };
            while handle.written_prefix() < p {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            *seen.lock().unwrap() = Some(began.elapsed());
        })
    };
    let result = session.run(|_| {}).await;
    let elapsed = began.elapsed();
    let _ = tokio::time::timeout(Duration::from_secs(1), watch).await;
    let prefix_at = *prefix_at.lock().unwrap();
    Ran { result, elapsed, prefix_at }
}

fn one_link(if_index: u32) -> Vec<Arc<NetInterface>> {
    vec![iface(if_index, "TestLinkA", "127.0.0.1")]
}

/// A short rejoin wait, so a mirror that comes back is seen within a test.
fn quick_rejoin() -> SessionConfig {
    SessionConfig { link_rejoin_after: Duration::from_millis(300), ..SessionConfig::default() }
}

/// Waits until `o` has served `bytes`, then runs `f` on `target`.
fn when_served(o: &TestOrigin, bytes: u64, target: &TestOrigin, f: impl FnOnce(&mut Behaviour) + Send + 'static) {
    let stats = o.shared_stats();
    let handle = target.behaviour_handle();
    tokio::spawn(async move {
        while stats.bytes_served.load(std::sync::atomic::Ordering::Relaxed) < bytes {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        f(&mut handle.lock().unwrap());
    });
}

/// Asymmetric mirrors: each carries about its share of the capacity, and
/// little is fetched twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn asymmetric_mirrors_each_carry_their_share() {
    let p = origin_at(body(), "p", 6 * MIB).await;
    let m = origin_at(body(), "m", 2 * MIB).await;
    let out = Out::new("asym");
    let ran = run_with(one_link(51), request(&p, vec![mirror(&m)], &out), SessionConfig::default(), None).await;
    let s = ran.result.expect("the download");
    assert_exact(&s, &out);
    assert!(share(&s, 1) > 0.08 && share(&s, 1) < 0.45, "the slower mirror carried about its share: {:?}", s.per_source_bytes);
    assert!(share(&s, 0) > share(&s, 1));
    // Redundant transfer: received and not kept (tails cut off).
    assert!(s.boost.wire.redundant_bytes < SIZE as u64 / 10, "redundant bytes: {}", s.boost.wire.redundant_bytes);
}

// ── F2: slow sources, measured against the download's own address alone ───
//
// Each test runs the same schedule twice in one process, alone and with the
// mirror, and compares. "Neutral" means within NOISE of alone: a mirror may
// help, and must never make the download materially slower because it holds
// work a faster source would finish sooner.

/// Timed comparisons run one at a time in this binary, whatever else runs
/// beside them: two at once would measure each other.
async fn timed() -> tokio::sync::MutexGuard<'static, ()> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    ONE.lock().await
}

/// What timing noise a test tolerates: 10 % and a quarter second.
fn within_noise(with: Duration, alone: Duration) -> bool {
    with <= alone.mul_f64(1.10) + Duration::from_millis(250)
}

/// An origin whose capacity toward this computer can be changed while
/// responses are in flight (`schedule`: after `ms`, `bps`).
async fn origin_live(body: bytes::Bytes, etag: &str, bps: u64, schedule: Vec<(u64, u64)>) -> TestOrigin {
    let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    let mut b = Behaviour::serving(body);
    b.etag = Some(format!("\"{etag}\""));
    b.last_modified = None;
    b.link_capacity_by_source = vec![(ip, bps)];
    b.live_link_capacity = true;
    let o = TestOrigin::start(b).await.unwrap();
    let h = o.behaviour_handle();
    if !schedule.is_empty() {
        tokio::spawn(async move {
            let began = std::time::Instant::now();
            for (ms, bps) in schedule {
                let at = Duration::from_millis(ms);
                if let Some(wait) = at.checked_sub(began.elapsed()) {
                    tokio::time::sleep(wait).await;
                }
                h.lock().unwrap().link_capacity_by_source = vec![(ip, bps)];
            }
        });
    }
    o
}

/// The primary alone, then with `mirror_bps`, both on the same `schedule`
/// for the primary: (alone, with, summary with).
async fn pair(if_index: u32, primary_bps: u64, schedule: Vec<(u64, u64)>, mirror_bps: u64, cfg: SessionConfig) -> (Duration, Duration, DownloadSummary, TestOrigin) {
    let _one_at_a_time = timed().await;
    let p = origin_live(body(), "p", primary_bps, schedule.clone()).await;
    let alone = Out::new("pair-alone");
    let base = run_with(one_link(if_index), request(&p, vec![], &alone), cfg.clone(), None).await;
    assert_exact(&base.result.expect("alone"), &alone);
    let p = origin_live(body(), "p", primary_bps, schedule).await;
    let m = origin_at(body(), "m", mirror_bps).await;
    let out = Out::new("pair-with");
    let ran = run_with(one_link(if_index), request(&p, vec![mirror(&m)], &out), cfg, None).await;
    let s = ran.result.expect("with the mirror");
    // 7, 8: every byte exact; whatever was released, re-leased or fetched
    // twice, the useful bytes are the file once.
    assert_exact(&s, &out);
    assert!(s.boost.wire.received_bytes >= s.boost.wire.useful_bytes);
    (base.elapsed, ran.elapsed, s, m)
}

/// 1, 2. A moderately slower mirror (a third of the primary): it may carry
/// part, and the download is no slower than alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_moderately_slower_mirror_is_neutral_or_better() {
    let (alone, with, s, _) = pair(64, 6 * MIB, vec![], 2 * MIB, SessionConfig::default()).await;
    assert!(within_noise(with, alone), "with {with:?}, alone {alone:?}: {:?}", s.per_source_bytes);
}

/// 1, 3. A very slow verified mirror (128 KiB/s beside 6 MiB/s): it may
/// carry something, and never the download's tail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_very_slow_mirror_does_not_hold_the_download_back() {
    let (alone, with, s, _) = pair(52, 6 * MIB, vec![], 128 * 1024, SessionConfig::default()).await;
    assert!(within_noise(with, alone), "with {with:?}, alone {alone:?}: {:?}", s.per_source_bytes);
}

/// 4. The primary is slow at first and fast later; the mirror, faster than
/// the primary at first, starts once it is proven (it cannot before: its
/// bytes are compared with the primary's) and carries while that pays.
/// Once the primary is fast, the mirror holds nothing back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_primary_fast_only_later_still_finishes_no_slower() {
    let (alone, with, s, _) = pair(65, 512 * 1024, vec![(1500, 6 * MIB)], MIB, SessionConfig::default()).await;
    assert!(within_noise(with, alone), "with {with:?}, alone {alone:?}: {:?}", s.per_source_bytes);
    assert!(share(&s, 1) > 0.0, "the mirror carried part while it paid: {:?}", s.per_source_bytes);
}

/// 5. The primary fast, then slow: the mirror is useful again, and the
/// download is faster than the primary alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_primary_slowing_makes_the_mirror_useful_again() {
    let (alone, with, s, _) = pair(66, 6 * MIB, vec![(1500, MIB)], 3 * MIB, SessionConfig::default()).await;
    assert!(share(&s, 1) > 0.3, "the mirror carried the rest: {:?}", s.per_source_bytes);
    assert!(with < alone.mul_f64(0.8), "with {with:?}, alone {alone:?}");
}

/// 6, 7. A slow mirror that vanishes while it holds ranges: what it held
/// goes to the primary, exact, and the download is no slower than alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_mirror_vanishing_while_it_holds_ranges() {
    let _one_at_a_time = timed().await;
    let p = origin_live(body(), "p", 3 * MIB, vec![]).await;
    let alone = Out::new("vanish-alone");
    let base = run_with(one_link(67), request(&p, vec![], &alone), SessionConfig::default(), None).await;
    assert_exact(&base.result.expect("alone"), &alone);
    let p = origin_live(body(), "p", 3 * MIB, vec![]).await;
    let m = origin_at(body(), "m", 768 * 1024).await;
    // Once it has carried some of the file, every response it sends is cut.
    after_served(&m, 768 * 1024, |b| b.fail_sources = vec!["127.0.0.1".parse().unwrap()]);
    let out = Out::new("vanish");
    let ran = run_with(one_link(67), request(&p, vec![mirror(&m)], &out), SessionConfig::default(), None).await;
    let s = ran.result.expect("the download");
    assert_exact(&s, &out);
    assert!(within_noise(ran.elapsed, base.elapsed), "with {:?}, alone {:?}", ran.elapsed, base.elapsed);
}

/// N-SRC-01: a mirror ten times slower than the download's own address
/// neither stalls the download nor holds its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_ten_times_slower_does_not_hold_the_download_back() {
    let (alone, with, s, _) = pair(68, 6 * MIB, vec![], 6 * MIB / 10, SessionConfig::default()).await;
    assert!(within_noise(with, alone), "with {with:?}, alone {alone:?}: {:?}", s.per_source_bytes);
}

/// This machine's private LAN address, if it has one (no packet is sent).
fn lan_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) if v4.is_private() => Some(v4.into()),
        _ => None,
    }
}

/// N-SRC-01: a document's mirror elsewhere that redirects into this computer
/// is stopped at the redirect: the local service is never reached, the
/// mirror writes nothing, and the file comes from its own address.
/// "Elsewhere" is this machine's LAN address, reached through an HTTP proxy
/// there (as in `voltget-app-api/tests/local_confinement.rs`), so a refusal
/// is the policy's and not the route's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_documents_mirror_redirecting_into_this_computer_is_refused() {
    use voltget_core::net::proxy::{Proxy, ProxyKind};
    use voltget_testserver::{Route, TestProxy, TestProxyKind};
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: no private LAN address on this machine");
        return;
    };
    let local = origin(body(), Some("\"local\""), None).await;
    let mut b = Behaviour::serving(body());
    b.etag = Some("\"primary-v1\"".into());
    b.origin_capacity_bps = Some(CAPACITY);
    let p = TestOrigin::start_on(std::net::SocketAddr::new(ip, 0), b).await.unwrap();
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
    b.routes.push(Route::redirect("/mirror.bin", local.file_url()));
    let m = TestOrigin::start_on(std::net::SocketAddr::new(ip, 0), b).await.unwrap();
    let proxy = TestProxy::start_on(ip, TestProxyKind::Http, None).await.unwrap();
    let out = Out::new("redirect-local");
    let req = request(&p, vec![Mirror::from_document(m.url("/mirror.bin"))], &out);
    let mut cfg = SessionConfig::default();
    cfg.client.proxy = Some(Arc::new(Proxy::new(ProxyKind::Http, ip.to_string(), proxy.port())));
    let ran = run_with(vec![lan_iface("TestLinkA", ip)], req, cfg.clone(), None).await;
    let s = ran.result.expect("from its own address");
    assert_exact(&s, &out);
    assert_eq!(s.per_source_bytes.get(&1).copied().unwrap_or(0), 0, "the mirror wrote nothing");
    assert!(m.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed) > 0, "the mirror itself was asked");
    assert_eq!(local.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0, "the local service was reached");

    // Control: a mirror allowed this computer is followed there, so the
    // refusal above is the policy's.
    let out = Out::new("redirect-local-allowed");
    let req = request(&p, vec![Mirror::new(m.url("/mirror.bin"), LocalDestinations::Allow)], &out);
    let s = run_with(vec![lan_iface("TestLinkA", ip)], req, cfg, None).await.result.expect("the download");
    assert_exact(&s, &out);
    assert!(local.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed) > 0, "control: the redirect was followed");
}

/// Diagnostic, not a gate (`VG_DIAG=1 cargo test ... -- --ignored diag_slow_mirror --nocapture`):
/// the primary alone, then with a 128 KiB/s mirror, in rotated pairs. For
/// each run: a 50 ms timeline of each source's leased (assigned),
/// committed, rate and connections; when each source went idle; who held
/// the last outstanding bytes; whether the primary had room (fewer
/// connections than its level) while the mirror held work; straggler
/// releases; redundant and useful bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "diagnostic"]
async fn diag_slow_mirror() {
    let pairs: usize = std::env::var("VG_DIAG_PAIRS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    for pair in 0..pairs {
        let arms: [bool; 2] = if pair % 2 == 0 { [false, true] } else { [true, false] };
        for with_mirror in arms {
            let p = origin_at(body(), "p", 6 * MIB).await;
            let m = origin_at(body(), "m", 128 * 1024).await;
            let out = Out::new("diag");
            let mirrors = if with_mirror { vec![mirror(&m)] } else { vec![] };
            let if_index = 80 + (pair * 2) as u32 + with_mirror as u32;
            let cfg = SessionConfig::default();
            let session = DownloadSession::prepare(request(&p, mirrors, &out), cfg, one_link(if_index)).await.unwrap();
            let began = std::time::Instant::now();
            let timeline: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let idle: Arc<Mutex<std::collections::BTreeMap<u16, (Duration, bool)>>> = Arc::default();
            let room: Arc<Mutex<Duration>> = Arc::default();
            let last_holder: Arc<Mutex<Option<(Duration, String)>>> = Arc::default();
            let (tl, id2, rm, lh) = (timeline.clone(), idle.clone(), room.clone(), last_holder.clone());
            let mut prev = std::time::Instant::now();
            let s = session
                .run(move |snap| {
                    let t = began.elapsed();
                    let dt = prev.elapsed();
                    prev = std::time::Instant::now();
                    let link = &snap.links[0];
                    let mut rows: Vec<(u16, u64, u64, u64, usize)> = snap
                        .sources
                        .iter()
                        .map(|r| (r.source, r.assigned_bytes, r.committed_bytes, r.smoothed_bps, r.active_connections))
                        .collect();
                    if rows.is_empty() {
                        rows.push((0, link.assigned_bytes, link.bytes_committed, link.smoothed_bps, link.active_connections));
                    }
                    let held: Vec<String> = rows.iter().filter(|r| r.1 > 0).map(|r| format!("s{}={}K", r.0, r.1 / 1024)).collect();
                    if !held.is_empty() {
                        *lh.lock().unwrap() = Some((t, held.join(",")));
                    }
                    for r in &rows {
                        let mut i = id2.lock().unwrap();
                        let e = i.entry(r.0).or_insert((Duration::ZERO, false));
                        let busy = r.1 > 0 || r.4 > 0;
                        if busy {
                            e.1 = true;
                        } else if e.1 {
                            e.0 = t;
                            e.1 = false;
                        }
                    }
                    let mirror_holds = rows.iter().any(|r| r.0 > 0 && r.1 > 0);
                    let primary = rows.iter().find(|r| r.0 == 0).copied().unwrap_or_default();
                    if mirror_holds && primary.4 < link.target_connections.saturating_sub(rows.iter().filter(|r| r.0 > 0).map(|r| r.4).sum()) {
                        *rm.lock().unwrap() += dt;
                    }
                    tl.lock().unwrap().push(format!(
                        "{:>6}ms {:>5.1}% {}",
                        t.as_millis(),
                        snap.committed_bytes as f64 * 100.0 / snap.total_bytes.max(1) as f64,
                        rows.iter()
                            .map(|r| format!("[s{} lease {:>5}K done {:>6}K {:>5}KB/s c{}]", r.0, r.1 / 1024, r.2 / 1024, r.3 / 1024, r.4))
                            .collect::<Vec<_>>()
                            .join(" ")
                    ));
                })
                .await
                .expect("the download");
            let elapsed = began.elapsed();
            let pl = &s.boost.transfer.placements;
            eprintln!(
                "\n=== pair {pair} {}: {:?} tail(after 90%) {:?} per_source {:?} useful {} redundant {} | released {}x {}K (untouched {}) took_over {}x {}K reclaimed {}x {}K | mirror served {}K",
                if with_mirror { "PRIMARY+SLOW MIRROR" } else { "PRIMARY ALONE" },
                elapsed, s.boost.tail, s.per_source_bytes, s.boost.wire.useful_bytes, s.boost.wire.redundant_bytes,
                pl.released, pl.released_bytes / 1024, pl.released_untouched, pl.took_over, pl.took_over_bytes / 1024, pl.reclaimed, pl.reclaimed_bytes / 1024,
                served(&m) / 1024
            );
            eprintln!("    idle since (source: last went idle at): {:?}", idle.lock().unwrap().iter().map(|(k, v)| (*k, v.0)).collect::<Vec<_>>());
            eprintln!("    last outstanding holder: {:?}", last_holder.lock().unwrap());
            eprintln!("    primary had room while a mirror held work for: {:?}", room.lock().unwrap());
            let sizes: Vec<String> = s.boost.transfer.sizing.iter().filter(|z| z.iface.is_mirror()).map(|z| format!("{:?}@{}ms", z, z.at.as_millis())).take(6).collect();
            if !sizes.is_empty() {
                eprintln!("    mirror request sizing (first 6): {sizes:?}");
            }
            let tl = timeline.lock().unwrap();
            let n = tl.len();
            for (i, line) in tl.iter().enumerate() {
                if i % 5 == 0 || i + 30 >= n {
                    eprintln!("    {line}");
                }
            }
            for l in log_text().lines().filter(|l| l.contains(&format!("iface=if#{if_index}")) && (l.contains("straggler") || l.contains("never delivered") || l.contains("mirror"))) {
                eprintln!("    LOG {}", &l[l.find("Z ").map_or(0, |i| i + 2)..]);
            }
        }
    }
}

/// A flaky mirror (every response cut after 256 KiB) contributes what it
/// delivers, and the file is exact with every byte counted once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flaky_mirror_contributes_without_corrupting_or_double_counting() {
    let p = origin_at(body(), "p", 4 * MIB).await;
    let m = origin_at(body(), "m", 4 * MIB).await;
    m.set(|b| b.fail_after_bytes = Some(256 * 1024));
    let out = Out::new("flaky");
    let ran = run_with(one_link(53), request(&p, vec![mirror(&m)], &out), SessionConfig::default(), None).await;
    let s = ran.result.expect("the download");
    assert_exact(&s, &out);
    assert!(share(&s, 1) > 0.0, "the flaky mirror delivered something: {:?}", s.per_source_bytes);
}

/// A mirror that goes away mid-download and comes back: the download goes
/// on without it, and it carries again once it is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_that_disappears_and_returns_carries_again() {
    let p = origin_at(body(), "p", 2 * MIB).await;
    let m = origin_at(body(), "m", 4 * MIB).await;
    let mstats = m.shared_stats();
    let mh = m.behaviour_handle();
    let back_at = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
    let mark = back_at.clone();
    tokio::spawn(async move {
        let at = |s: &voltget_testserver::Stats| s.bytes_served.load(std::sync::atomic::Ordering::Relaxed);
        while at(&mstats) < 2 * MIB {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        mh.lock().unwrap().fail_sources = vec!["127.0.0.1".parse().unwrap()];
        tokio::time::sleep(Duration::from_millis(1200)).await;
        mh.lock().unwrap().fail_sources.clear();
        mark.store(at(&mstats), std::sync::atomic::Ordering::Relaxed);
    });
    let out = Out::new("return");
    let ran = run_with(one_link(54), request(&p, vec![mirror(&m)], &out), quick_rejoin(), None).await;
    let s = ran.result.expect("the download");
    assert_exact(&s, &out);
    let back = back_at.load(std::sync::atomic::Ordering::Relaxed);
    assert!(back != u64::MAX, "the mirror came back before the end");
    let after = served(&m);
    assert!(after > back + 256 * 1024, "the mirror carried again after it returned: {back} then {after}");
}

/// A mirror gone for good ("not found"): the download finishes from its
/// own address, and only that mirror is out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mirror_gone_for_good_leaves_the_download_to_the_others() {
    let p = origin_at(body(), "p", 4 * MIB).await;
    let m = origin_at(body(), "m", 4 * MIB).await;
    after_served(&m, 2 * MIB, |b| b.force_status = Some(404));
    let out = Out::new("gone");
    let ran = run_with(one_link(55), request(&p, vec![mirror(&m)], &out), SessionConfig::default(), None).await;
    let s = ran.result.expect("the download");
    assert_exact(&s, &out);
    assert!(logged(&about_mirror(55), "a mirror stopped serving the file"), "{:?}", about_mirror(55));
}

/// The download's own address gone (every response reset) once a mirror is
/// proven: the mirror carries the file to the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_primary_gone_leaves_the_file_to_a_proven_mirror() {
    let p = origin_at(body(), "p", 4 * MIB).await;
    let m = origin_at(body(), "m", 4 * MIB).await;
    when_served(&m, 2 * MIB, &p, |b| b.fail_sources = vec!["127.0.0.1".parse().unwrap()]);
    let out = Out::new("pgone");
    let ran = run_with(one_link(56), request(&p, vec![mirror(&m)], &out), SessionConfig::default(), None).await;
    let s = ran.result.expect("the mirror finishes the file");
    assert_exact(&s, &out);
    assert!(share(&s, 1) > 0.4, "{:?}", s.per_source_bytes);
}

/// Several sources over several networks: two adapters, the download's own
/// address and two mirrors. Every source and every adapter carries part,
/// and every byte is counted once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn several_sources_over_several_networks() {
    if std::net::TcpListener::bind("127.0.0.2:0").is_err() {
        eprintln!("skipped: 127.0.0.2 is not bindable here");
        return;
    }
    let p = origin_at(body(), "p", 4 * MIB).await;
    let m1 = origin_at(body(), "m1", 4 * MIB).await;
    let m2 = origin_at(body(), "m2", 4 * MIB).await;
    let links = vec![iface(57, "TestLinkA", "127.0.0.1"), iface(58, "TestLinkB", "127.0.0.2")];
    let out = Out::new("matrix");
    let ran = run_with(links, request(&p, vec![mirror(&m1), mirror(&m2)], &out), SessionConfig::default(), None).await;
    let s = ran.result.expect("the download");
    assert_exact(&s, &out);
    for lane in 0..=2 {
        assert!(share(&s, lane) > 0.1, "source {lane}: {:?}", s.per_source_bytes);
    }
    for (id, bytes) in &s.per_interface_bytes {
        assert!(!id.is_mirror(), "per-adapter totals name adapters only");
        assert!(*bytes > 0, "adapter {id} carried part: {:?}", s.per_interface_bytes);
    }
    for o in [&p, &m1, &m2] {
        let by = o.stats().bytes_by_source();
        assert_eq!(by.len(), 2, "each source was reached over both networks: {by:?}");
    }
}

/// Preview first with mirrors: the start a preview waits for comes first,
/// whichever source writes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_preview_gets_the_start_first_with_mirrors() {
    let p = origin_at(body(), "p", 3 * MIB).await;
    let m = origin_at(body(), "m", 3 * MIB).await;
    let out = Out::new("preview");
    let ran = run_with(one_link(59), request(&p, vec![mirror(&m)], &out), SessionConfig::default(), Some(2 * MIB)).await;
    let s = ran.result.expect("the download");
    assert_exact(&s, &out);
    let at = ran.prefix_at.expect("the start was written");
    assert!(at < ran.elapsed.mul_f64(0.5), "the start at {at:?} of {:?}", ran.elapsed);
    assert!(share(&s, 1) > 0.2, "{:?}", s.per_source_bytes);
}

// ── F2: when the digest fails after a mirror wrote ────────────────────────
//
// Which committed ranges may be kept? Model A, provenance: every byte a
// mirror lane writes is recorded as the mirror's the moment it is written
// (before it is committed), kept in the manifest and the written journal, so
// a restart cannot lose it. On a failed SHA-2 check exactly those ranges are
// let go, mirrors are off for the download, and the rest (written from the
// download's own address) is kept. If the check fails again without mirrors,
// nothing is proven any more: everything is fetched again (model B).

/// A mirror that is right while it is checked and starts contributing, then
/// serves other bytes under the same ETag and date: only the digest can tell.
async fn turncoat(primary_bps: u64, mirror_bps: u64) -> (TestOrigin, TestOrigin) {
    let p = origin_at(body(), "v1", primary_bps).await;
    let m = origin_at(body(), "v1", mirror_bps).await;
    let mut bad = body().to_vec();
    for b in bad.iter_mut() {
        *b ^= 0x33;
    }
    // Past the check (a byte, then four 64 KiB windows), and some of the
    // file: from here on it lies.
    after_served(&m, 512 * 1024, move |b| b.body = bytes::Bytes::from(bad));
    (p, m)
}

fn manifest_at(path: &std::path::Path) -> Option<voltget_core::resume::ResumeManifest> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Every range `m` commits is the file's own bytes in the part file: no
/// suspect range survived because it was committed.
fn assert_committed_is_the_file(m: &voltget_core::resume::ResumeManifest, out: &Out) {
    let disk = std::fs::read(voltget_core::partial::part_path(&out.0)).expect("the part file");
    let truth = body();
    for r in m.committed.iter() {
        let (a, b) = (r.start as usize, r.end as usize);
        assert!(disk[a..b] == truth[a..b], "a committed range holds other bytes: {r:?}");
    }
    for r in m.mirror_written.iter() {
        assert!(!m.committed.intersects(r), "a range a mirror wrote is still committed: {r:?}");
    }
}

/// The recovery state on disk: the manifest and its backup let the mirrors'
/// bytes go, and no written journal from before is left to add them back.
fn assert_recovered(out: &Out) -> u64 {
    let store = ResumeStore::for_destination(&out.0);
    let main = manifest_at(store.manifest_path()).expect("the manifest");
    assert!(main.mirrors_refused, "mirrors are off for this download");
    assert_committed_is_the_file(&main, out);
    if let Some(backup) = manifest_at(store.backup_path()) {
        assert!(backup.mirrors_refused, "the backup is from after the failure");
        assert_committed_is_the_file(&backup, out);
    }
    assert!(!store.written_path().exists(), "the written journal from before is gone");
    main.bytes_committed
}

fn cfg_journal() -> SessionConfig {
    // The written journal saved often, so one exists when the check fails.
    SessionConfig { journal_interval: Duration::from_millis(50), ..SessionConfig::default() }
}

/// The user's scenario, start to finish: simultaneous use, a mirror that
/// contributes then lies, a SHA-2 failure, a restart, Resume, recovery from
/// the download's own address alone, a byte-exact file, and the replacement
/// credited once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_digest_failure_after_mirrors_wrote_is_recovered_across_a_restart() {
    let (p, m) = turncoat(4 * MIB, 16 * MIB).await;
    let out = Out::new("digest");
    let first = run_with(one_link(60), request(&p, vec![mirror(&m)], &out), cfg_journal(), None).await;
    let e = first.result.expect_err("the digest fails");
    assert!(matches!(e, Error::MirrorBytesDiscarded(_)), "{e:?}");
    assert!(!out.0.exists(), "the file never took its name");
    let kept = assert_recovered(&out);
    assert!(kept < SIZE as u64, "what the mirror wrote is no longer committed");
    let missing = SIZE as u64 - kept;
    let (p_first, m_first) = (served(&p), served(&m));

    // A new process: the session is prepared from what is on disk, and the
    // same request (mirrors and all) resumes.
    let second = run_with(one_link(60), request(&p, vec![mirror(&m)], &out), SessionConfig::default(), None).await;
    let s = second.result.expect("the resumed download");
    assert!(std::fs::read(&out.0).unwrap() == body().as_ref(), "the file is not byte-exact");
    // The digest checked is the file's: hashed while it downloaded, or at
    // completion, every byte once (ENG-063).
    assert_eq!(s.sha256.as_deref(), Some(sha256_hex(&body()).as_str()));
    assert_eq!(s.verify.hashed_during_transfer + s.verify.read_at_completion, SIZE as u64, "{:?}", s.verify);
    assert_eq!(served(&m), m_first, "mirrors are off for this download now");
    assert_eq!(s.per_source_bytes, std::collections::BTreeMap::from([(0, missing)]), "only the missing bytes, credited once");
    assert_eq!(s.boost.wire.useful_bytes, missing);
    // The engine fetched exactly the missing bytes as useful (above); what
    // else arrived (a response cut short, a tail taken over) is redundant,
    // counted as received and never as useful.
    assert!(s.boost.wire.received_bytes >= missing);
    assert!(s.boost.wire.received_bytes <= missing + missing / 2, "redundant transfer {} for {missing} missing", s.boost.wire.received_bytes - missing);
    // The origin sent at least the missing bytes and less than the whole
    // file: what was kept was not fetched again. (It sends more than the
    // engine reads: a dropped response's bytes already in its socket buffers
    // are written but never received, so the two are not compared.)
    let refetched = served(&p) - p_first;
    assert!(refetched >= missing && refetched < SIZE as u64, "fetched again {refetched} for {missing} missing of {SIZE}");
}

/// Interrupted while recovering: paused, restarted, finished, exact; the
/// mirror never asked again, and every byte credited once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recovery_interrupted_and_restarted_finishes_exact() {
    let (p, m) = turncoat(4 * MIB, 16 * MIB).await;
    let out = Out::new("digest-pause");
    let first = run_with(one_link(61), request(&p, vec![mirror(&m)], &out), cfg_journal(), None).await;
    assert!(matches!(first.result, Err(Error::MirrorBytesDiscarded(_))));
    let kept = assert_recovered(&out);
    let m_first = served(&m);

    // Recovery, paused halfway through what was missing.
    let halfway = kept + (SIZE as u64 - kept) / 2;
    let session = DownloadSession::prepare(request(&p, vec![mirror(&m)], &out), cfg_journal(), one_link(61)).await.unwrap();
    let pause = session.handle();
    let e = session
        .run(move |snap| {
            if snap.committed_bytes >= halfway {
                pause.cancel();
            }
        })
        .await
        .expect_err("paused");
    assert!(matches!(e, Error::Cancelled), "{e:?}");
    let store = ResumeStore::for_destination(&out.0);
    let mid = manifest_at(store.manifest_path()).expect("the manifest");
    assert!(mid.mirrors_refused && mid.mirror_written.is_empty());
    assert_committed_is_the_file(&mid, &out);

    let last = run_with(one_link(61), request(&p, vec![mirror(&m)], &out), SessionConfig::default(), None).await;
    let s = last.result.expect("finished");
    assert!(std::fs::read(&out.0).unwrap() == body().as_ref(), "the file is not byte-exact");
    assert_eq!(served(&m), m_first, "the mirror was never asked again");
    // What the last attempt credited is exactly what was still missing:
    // nothing written before the pause is counted again.
    let still = SIZE as u64 - manifest_or(&mid);
    assert!(s.boost.wire.useful_bytes <= still, "{} credited, {still} were missing at the pause", s.boost.wire.useful_bytes);
    assert_eq!(s.per_source_bytes.values().sum::<u64>(), s.boost.wire.useful_bytes);
}

fn manifest_or(m: &voltget_core::resume::ResumeManifest) -> u64 {
    m.bytes_committed
}

/// What was on disk when the check failed — the manifest, its backup, the
/// written journal, all committing the mirror's bytes — cannot bring them
/// back: not after the recovery state is saved, not over restarts, and not
/// even when the old journal is put back in place, which a journal from
/// before the failure is never applied over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_resume_state_from_before_the_failure_never_brings_back_suspect_ranges() {
    let (p, m) = turncoat(4 * MIB, 16 * MIB).await;
    let out = Out::new("digest-stale");
    let store = ResumeStore::for_destination(&out.0);
    // Keep the latest copies of the journal and the manifest as they were
    // during the attempt that will fail.
    let stash = std::env::temp_dir().join(format!("voltget-ms-stash-{}", std::process::id()));
    std::fs::create_dir_all(&stash).unwrap();
    let watch = {
        let (journal, manifest, stash) = (store.written_path().to_path_buf(), store.manifest_path().to_path_buf(), stash.clone());
        tokio::spawn(async move {
            loop {
                if let Ok(b) = std::fs::read(&journal) {
                    let _ = std::fs::write(stash.join("journal"), b);
                }
                if let Ok(b) = std::fs::read(&manifest) {
                    if manifest_at(&manifest).is_some_and(|m| !m.mirrors_refused) {
                        let _ = std::fs::write(stash.join("manifest"), b);
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    };
    let first = run_with(one_link(62), request(&p, vec![mirror(&m)], &out), cfg_journal(), None).await;
    watch.abort();
    assert!(matches!(first.result, Err(Error::MirrorBytesDiscarded(_))));
    // Before the failure, state committing the mirror's bytes existed.
    let stale_journal = std::fs::read(stash.join("journal")).expect("a written journal existed during the attempt");
    let stale_manifest = manifest_at(&stash.join("manifest")).expect("a manifest existed during the attempt");
    assert!(!stale_manifest.mirror_written.is_empty(), "the old manifest knew the mirror's ranges");

    // After the recovery state is saved, none of it remains.
    let kept = assert_recovered(&out);

    // Put the old journal back where it was: it is never applied over a
    // manifest that let the mirrors' bytes go.
    std::fs::write(store.written_path(), &stale_journal).unwrap();
    // Restart repeatedly: each time the state loaded commits only the file.
    for round in 0..3 {
        let session = DownloadSession::prepare(request(&p, vec![mirror(&m)], &out), SessionConfig::default(), one_link(62)).await.unwrap();
        let stop = session.handle();
        stop.cancel();
        let _ = session.run(|_| {}).await;
        let now = manifest_at(store.manifest_path()).expect("the manifest");
        assert!(now.mirrors_refused, "round {round}");
        assert!(now.bytes_committed <= kept, "round {round}: suspect ranges came back: {} > {kept}", now.bytes_committed);
        assert_committed_is_the_file(&now, &out);
    }
    let last = run_with(one_link(62), request(&p, vec![mirror(&m)], &out), SessionConfig::default(), None).await;
    last.result.expect("finished");
    assert!(std::fs::read(&out.0).unwrap() == body().as_ref(), "the file is not byte-exact");
    let _ = std::fs::remove_dir_all(&stash);
}

/// If the check fails again from the download's own address alone, nothing
/// on disk is proven any more: all of it is fetched again (model B).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_failure_without_mirrors_lets_everything_go() {
    let (p, m) = turncoat(8 * MIB, 16 * MIB).await;
    let out = Out::new("digest-twice");
    let first = run_with(one_link(63), request(&p, vec![mirror(&m)], &out), cfg_journal(), None).await;
    assert!(matches!(first.result, Err(Error::MirrorBytesDiscarded(_))));
    assert_recovered(&out);
    // The download's own address now lies too, in a byte the second run
    // fetches again: the last one the first run let go (a mirror wrote it).
    // A lie in the file's last byte was kept from the first run whenever the
    // download's own address had written that byte, and then the second run
    // fetched nothing it lied in and rightly published the file (4 runs in 12:
    // 66-…/tests/itg-fl-diag.log).
    let kept = manifest_at(ResumeStore::for_destination(&out.0).manifest_path()).expect("the manifest").committed;
    let lie = kept.gaps_within(SIZE as u64).last().map(|g| g.end - 1).expect("the first run let the mirror's bytes go");
    p.set(move |b| {
        let mut bad = body().to_vec();
        bad[lie as usize] ^= 1;
        b.body = bytes::Bytes::from(bad);
    });
    let second = run_with(one_link(63), request(&p, vec![mirror(&m)], &out), SessionConfig::default(), None).await;
    eprintln!("MEASURE second-failure kept={} lie_at={lie} second={:?}", kept.total_bytes(), second.result.as_ref().err());
    assert!(matches!(second.result, Err(Error::Integrity(_))), "{:?}", second.result.as_ref().err());
    let store = ResumeStore::for_destination(&out.0);
    let now = manifest_at(store.manifest_path()).expect("the manifest");
    assert_eq!(now.bytes_committed, 0, "nothing proven is kept");
    assert!(manifest_at(store.backup_path()).is_none_or(|b| b.bytes_committed == 0));
}
