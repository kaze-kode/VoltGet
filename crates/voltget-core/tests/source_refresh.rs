// SPDX-License-Identifier: AGPL-3.0-only
//! One file, a link per network, with no provider in the engine.
//!
//! The origin issues links per address (`voltget_testserver::BoundLinks`):
//! `/dl/<token>/<key>/file.bin` serves the file only to the address its token
//! was issued to; any other gets `302` to a repair page. The links are handed
//! out by a canonical address that redirects (`/get/<key>`, the generic case:
//! signed CDN links, redirect-generated links) and by a JSON API
//! (`/api/link/<key>`, answered here by a made-up provider, "Acme Vault", with
//! a resolver of its own). Adapter A is 127.0.0.1, B is 127.0.0.2.
//!
//! What a real file host did, measured, and what this reproduces: the link a
//! browser was given got 206 over one network and a redirect over the other;
//! the second network, asking for itself, got a link that served it the same
//! bytes.
//!
//! Its own test binary: the log is captured process-wide and every test
//! checks it holds no link, token, file key or address.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::RequestContext;
use voltget_core::net::InterfaceClient;
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::scheduler::policy::{LinkHealth, SourceState};
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::source::{fetch_page, BoxFuture, ResolveError, SourceResolver};
use voltget_core::telemetry::ProgressSnapshot;
use voltget_core::LinkFailure;
use voltget_testserver::{Behaviour, BoundLinks, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const A: &str = "127.0.0.1";
const B: &str = "127.0.0.2";
const KEY: &str = "abc123key";

// ── a provider the engine has never heard of ───────────────────────────────

/// "Acme Vault": its links come from an API answering `{"url": "..."}`. Its
/// resolver is all of its code; nothing in the engine knows it exists.
#[derive(Debug)]
struct AcmeVaultResolver {
    api: String,
}

impl SourceResolver for AcmeVaultResolver {
    fn provider(&self) -> &'static str {
        "acme_vault"
    }

    fn resolve<'a>(&'a self, client: &'a InterfaceClient, ctx: &'a RequestContext) -> BoxFuture<'a, Result<String, ResolveError>> {
        Box::pin(async move {
            let body = fetch_page(client, ctx, &self.api, &|_| true, 64 * 1024).await?;
            let v: serde_json::Value = serde_json::from_str(&body).map_err(|_| ResolveError::NoLink)?;
            v.get("url").and_then(|u| u.as_str()).map(str::to_string).ok_or(ResolveError::NoLink)
        })
    }
}

// ── the log, captured ──────────────────────────────────────────────────────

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

fn log_text() -> String {
    String::from_utf8_lossy(&log_buffer().lock().unwrap()).into_owned()
}

/// The log's lines about one interface (tests share the log).
fn about(if_index: u32) -> Vec<String> {
    let iface = format!("iface=if#{if_index} ");
    log_text().lines().filter(|l| l.contains(&iface)).map(str::to_string).collect()
}

fn count(lines: &[String], what: &str) -> usize {
    lines.iter().filter(|l| l.contains(what)).count()
}

/// No link, token, file key, repair page or address anywhere in the log.
fn assert_log_is_clean(origin: &TestOrigin) {
    let log = log_text();
    let port = format!(":{}", origin.addr().port());
    for needle in ["SECRET-TOKEN", "/dl/", "/get/", "/api/", KEY, "download_repair", "qkey", "http://", A, B, port.as_str()] {
        assert!(!log.contains(needle), "the log contains {needle:?}:\n{log}");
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

fn aliases_available() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn two(tag: u32) -> Vec<Arc<NetInterface>> {
    vec![iface(tag, "SrcEthernet", A), iface(tag + 1, "SrcWiFi", B)]
}

fn quick() -> SessionConfig {
    let mut c = SessionConfig {
        boost: BoostMode::Auto,
        telemetry_interval: Duration::from_millis(100),
        checkpoint_interval: Duration::from_millis(200),
        // Probation is not what these tests are about.
        link_rejoin_after: Duration::from_secs(600),
        ..SessionConfig::default()
    };
    c.controller.observation_window = Duration::from_millis(900);
    c.controller.settle = Duration::from_millis(300);
    c.controller.min_segment = 256 * KIB;
    c.chunk_policy.min_chunk = 256 * KIB;
    c.chunk_policy.max_chunk = 8 * MIB;
    c.chunk_policy.target_chunk_duration = Duration::from_millis(500);
    c.chunk_policy.tail_threshold = 4 * MIB;
    c.min_steal_bytes = 128 * KIB;
    c.permits = ConnectionPermits::new(c.limits);
    c
}

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        Self(std::env::temp_dir().join(format!("voltget-src-{tag}-{}.bin", std::process::id())))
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

fn origin_url(o: &TestOrigin) -> String {
    format!("http://{}", o.addr())
}

/// A host issuing links per address, each network at 3 MiB/s, with no
/// validator (sameness rests on the bytes).
async fn file_host(size: u64, shape: impl FnOnce(&mut BoundLinks)) -> Arc<TestOrigin> {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.link_capacity_by_source = vec![(ip(A), 3 * MIB), (ip(B), 3 * MIB)];
    b.etag = None;
    b.last_modified = None;
    let mut links = BoundLinks::new(KEY);
    shape(&mut links);
    b.bound_links = Some(links);
    Arc::new(TestOrigin::start(b).await.unwrap())
}

/// The generic case: the download is its canonical address, which redirects
/// each network to a link of its own. No resolver is given.
fn canonical(o: &TestOrigin, out: &TempFile) -> DownloadRequest {
    DownloadRequest::new(o.url(&format!("/get/{KEY}")), &out.0).unwrap()
}

/// Acme Vault's case: the download is the direct link issued to A (what a
/// browser hands over), with Acme's resolver.
fn acme(o: &TestOrigin, out: &TempFile) -> DownloadRequest {
    let link = o.behaviour_snapshot().bound_links.unwrap().link_for(&origin_url(o), ip(A));
    let mut req = DownloadRequest::new(link, &out.0).unwrap();
    req.resolver = Some(Arc::new(AcmeVaultResolver { api: o.url(&format!("/api/link/{KEY}")) }));
    req
}

struct Run {
    snapshots: Vec<ProgressSnapshot>,
    per_link: Vec<u64>,
    exact: bool,
}

async fn download(o: &TestOrigin, req: DownloadRequest, links: Vec<Arc<NetInterface>>, watch: impl Fn(&ProgressSnapshot) + Send + Sync + 'static) -> Run {
    download_with(o, req, quick(), links, watch).await
}

async fn download_with(o: &TestOrigin, req: DownloadRequest, cfg: SessionConfig, links: Vec<Arc<NetInterface>>, watch: impl Fn(&ProgressSnapshot) + Send + Sync + 'static) -> Run {
    let ids: Vec<InterfaceId> = links.iter().map(|l| l.id).collect();
    let dest = req.destination.clone();
    let session = DownloadSession::prepare(req, cfg, links).await.unwrap();
    let snaps: Arc<Mutex<Vec<ProgressSnapshot>>> = Arc::default();
    let sink = snaps.clone();
    let summary = session
        .run(move |s| {
            watch(&s);
            sink.lock().unwrap().push(s);
        })
        .await
        .expect("the download completes");
    let per_link = ids.iter().map(|id| summary.per_interface_bytes.get(id).copied().unwrap_or(0)).collect();
    let exact = std::fs::read(&dest).unwrap() == o.body().as_ref();
    let snapshots = std::mem::take(&mut *snaps.lock().unwrap());
    Run { snapshots, per_link, exact }
}

fn last_link(run: &Run, if_index: u32) -> voltget_core::telemetry::LinkTelemetry {
    run.snapshots.iter().rev().find_map(|s| s.links.iter().find(|l| l.interface_id == if_index).cloned()).unwrap()
}

fn both_at_once() -> (Arc<AtomicBool>, impl Fn(&ProgressSnapshot) + Send + Sync + 'static) {
    let flag = Arc::new(AtomicBool::new(false));
    let seen = flag.clone();
    (flag, move |s: &ProgressSnapshot| {
        if s.links.iter().filter(|l| l.active_connections > 0).count() == 2 {
            seen.store(true, Ordering::Relaxed);
        }
    })
}

// ── A. an ordinary server: nothing extra ───────────────────────────────────

/// One URL that works on every network and does not redirect: no resolver,
/// no page, no sample, both networks carry the file, and the log says
/// nothing about sources.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_an_ordinary_server_uses_one_url_everywhere_and_resolves_nothing() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let mut b = Behaviour::serving(Behaviour::pseudo_random(24 * MIB as usize));
    b.link_capacity_by_source = vec![(ip(A), 3 * MIB), (ip(B), 3 * MIB)];
    let o = TestOrigin::start(b).await.unwrap();
    let out = TempFile::new("a");
    let run = download(&o, DownloadRequest::new(o.file_url(), &out.0).unwrap(), two(1101), |_| {}).await;

    assert!(run.exact);
    assert!(run.per_link[0] > 0 && run.per_link[1] > 0, "both networks carried the file: {:?}", run.per_link);
    for l in [1101, 1102] {
        assert_eq!(count(&about(l), "link"), 0, "{:?}", about(l));
        assert_eq!(last_link(&run, l).source, None, "a network on the download's own URL has no source of its own");
    }
    assert_log_is_clean(&o);
}

// ── B. a link bound to one network: the other gets its own ─────────────────

/// The canonical address redirected A to A's link; that link, refused to B.
/// B follows the canonical address again, through B, gets its own link, which
/// is shown to serve the same file (length, and windows of what A has already
/// written, byte for byte), and B joins: both networks carry ranges of the one
/// file at once. No resolver was given: this is the engine's generic one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn b_a_network_turned_away_follows_the_canonical_address_itself_and_joins() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = file_host(32 * MIB, |_| {}).await;
    let out = TempFile::new("b");
    let (flag, watch) = both_at_once();
    let run = download(&o, canonical(&o, &out), two(1201), watch).await;

    assert!(run.exact, "the file is exactly the origin's");
    assert!(run.per_link[1] > 2 * MIB, "B carried its share with its own link: {:?}", run.per_link);
    assert!(run.per_link[0] > 2 * MIB, "{:?}", run.per_link);
    assert!(flag.load(Ordering::Relaxed), "both networks downloaded at the same time");
    assert!(o.stats().pages_for(ip(B)) >= 1, "B asked the canonical address itself");
    let wifi = last_link(&run, 1202);
    assert_eq!(wifi.source, Some(SourceState::Own), "{wifi:?}");
    assert_eq!(wifi.failure, None);
    let b = about(1202);
    for line in ["refreshing its link", "source identity verified", "joined the download with its own link"] {
        assert_eq!(count(&b, line), 1, "{line}: {b:?}");
    }
    assert!(b.iter().any(|l| l.contains("refreshing its link") && l.contains("status=302")), "{b:?}");
    assert!(b.iter().any(|l| l.contains("source resolved for this network") && l.contains("stage=\"redirect\"")), "the address, followed again: {b:?}");
    assert_eq!(count(&about(1201), "refreshing its link"), 0, "{:?}", about(1201));
    assert_log_is_clean(&o);
}

// ── C. the same length, another file: never spliced ────────────────────────

/// B's own link serves a file of the same length with other bytes. The
/// samples differ, so B never joins and never writes a byte; A finishes the
/// file exactly, and B says why it is out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c_a_link_to_another_file_of_the_same_size_never_writes_a_byte() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let mut other = Behaviour::pseudo_random(24 * MIB as usize).to_vec();
    for b in other.iter_mut().step_by(4096) {
        *b = b.wrapping_add(3);
    }
    let other = bytes::Bytes::from(other);
    let o = file_host(24 * MIB, move |l| l.other_file_for = vec![(ip(B), other)]).await;
    let out = TempFile::new("c");
    let run = download(&o, canonical(&o, &out), two(1301), |_| {}).await;

    assert!(run.exact, "the file is exactly the origin's, not a mix");
    assert_eq!(run.per_link[1], 0, "B never wrote a byte");
    assert_eq!(run.per_link[0], 24 * MIB);
    let wifi = last_link(&run, 1302);
    assert_eq!(wifi.health, LinkHealth::Offline, "{wifi:?}");
    assert_eq!(wifi.failure, Some(LinkFailure::SourceMismatch), "{wifi:?}");
    assert_eq!(wifi.source, Some(SourceState::Failed), "{wifi:?}");
    let b = about(1302);
    assert_eq!(count(&b, "source identity mismatch"), 1, "{b:?}");
    assert!(b.iter().any(|l| l.contains("source identity mismatch") && l.contains("reason=\"bytes\"")), "{b:?}");
    assert_eq!(count(&b, "joined the download"), 0, "{b:?}");
    assert_log_is_clean(&o);
}

// ── D. an adapter's own link expires: only it refreshes ────────────────────

/// B joins with its own link; later that link expires. Only B asks again,
/// the new link is verified, B rejoins, and the download never restarts: the
/// origin sends little more than the file once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn d_an_expired_adapter_link_is_refreshed_alone_and_the_download_carries_on() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = file_host(48 * MIB, |_| {}).await;
    let out = TempFile::new("d");
    let expired_at = Arc::new(AtomicU64::new(0));
    let watcher = {
        let (o, expired_at) = (o.clone(), expired_at.clone());
        move |s: &ProgressSnapshot| {
            let b = s.links.iter().find(|l| l.interface_id == 1402).map(|l| l.bytes_committed).unwrap_or(0);
            if b > 3 * MIB && expired_at.load(Ordering::Relaxed) == 0 {
                expired_at.store(b, Ordering::Relaxed);
                o.set(|x| x.bound_links.as_mut().unwrap().expire(ip(B)));
            }
        }
    };
    let pages_a_before = o.stats().pages_for(ip(A));
    let run = download(&o, canonical(&o, &out), two(1401), watcher).await;

    let at = expired_at.load(Ordering::Relaxed);
    assert!(at > 0, "B's link was expired mid-download");
    assert!(run.exact);
    assert!(run.per_link[1] > at + MIB, "B carried bytes again after its link expired: {} then {}", at, run.per_link[1]);
    // The probe asked once for A; A never needed another link.
    assert_eq!(o.stats().pages_for(ip(A)) - pages_a_before, 1, "A never refreshed");
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    assert!(sent < 48 * MIB + 6 * MIB, "no restart: {sent} bytes sent for a {} byte file", 48 * MIB);
    let b = about(1402);
    assert_eq!(count(&b, "source identity verified"), 2, "{b:?}");
    assert_eq!(count(&b, "joined the download with its own link"), 2, "{b:?}");
    assert_eq!(count(&about(1401), "refreshing its link"), 0, "{:?}", about(1401));
    assert_log_is_clean(&o);
}

// ── E. no link to be had: the others carry on ──────────────────────────────

/// B cannot get a link (its request to the canonical address fails). The
/// download finishes on A, B is out and says it could not get a link, and
/// nothing fails globally.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e_a_network_that_cannot_get_a_link_is_benched_and_the_download_finishes() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = file_host(24 * MIB, |l| l.page_fails_for = vec![ip(B)]).await;
    let out = TempFile::new("e");
    let run = download(&o, canonical(&o, &out), two(1501), |_| {}).await;

    assert!(run.exact);
    assert_eq!(run.per_link[1], 0);
    let wifi = last_link(&run, 1502);
    assert_eq!(wifi.health, LinkHealth::Offline, "{wifi:?}");
    assert_eq!(wifi.failure, Some(LinkFailure::SourceUnavailable), "{wifi:?}");
    let b = about(1502);
    assert!(b.iter().any(|l| l.contains("could not refresh its link") && l.contains("reason=\"page_unavailable\"") && l.contains("status=500")), "{b:?}");
    assert_log_is_clean(&o);
}

// ── H. a provider of its own: the engine does not care which ───────────────

/// The download is the direct link issued to A; a made-up provider, Acme
/// Vault, supplies its resolver (a JSON API). B, refused A's link, asks Acme
/// through B, gets its own link, is verified and joins. Nothing in the
/// engine was changed for Acme, and nothing in it names any provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h_a_provider_the_engine_has_never_heard_of_plugs_in_through_its_resolver() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = file_host(32 * MIB, |_| {}).await;
    let out = TempFile::new("h");
    let (flag, watch) = both_at_once();
    let run = download(&o, acme(&o, &out), two(1701), watch).await;

    assert!(run.exact);
    assert!(run.per_link[1] > 2 * MIB, "{:?}", run.per_link);
    assert!(flag.load(Ordering::Relaxed));
    assert_eq!(o.stats().path_hits(&format!("/api/link/{KEY}")), 1, "Acme was asked once, for B");
    assert_eq!(o.stats().pages_for(ip(B)), 1);
    assert_eq!(o.stats().path_hits(&format!("/get/{KEY}")), 0, "the generic resolver stayed out of it");
    let b = about(1702);
    assert!(b.iter().any(|l| l.contains("source resolved for this network") && l.contains("stage=\"acme_vault\"")), "the provider's resolver, after the generic stages found nothing: {b:?}");
    assert_eq!(count(&b, "joined the download with its own link"), 1, "{b:?}");
    assert_log_is_clean(&o);
}

// ── I. the page the download came from: a file host, generically ───────────

/// The download is the direct link issued to A, and the browser came from
/// the file's page (the download's `Referer`). No resolver is given. B,
/// refused A's link, follows it again (a repair page, no link on it), then
/// reads the page the download came from, through B: its download button
/// carries B's own link, with the file's name and key in it, and the probe
/// gives the same length. It is taken, verified byte for byte, and B joins.
/// A file host's shape, handled with no code for any file host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i_a_network_reads_the_page_the_download_came_from_for_a_link_of_its_own() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = file_host(32 * MIB, |_| {}).await;
    let out = TempFile::new("i");
    let link = o.behaviour_snapshot().bound_links.unwrap().link_for(&origin_url(&o), ip(A));
    let mut req = DownloadRequest::new(link, &out.0).unwrap();
    req.context.referer = Some(o.url(&format!("/file/{KEY}")));
    let (flag, watch) = both_at_once();
    let run = download(&o, req, two(1801), watch).await;

    assert!(run.exact);
    assert!(run.per_link[1] > 2 * MIB, "B carried its share with the link from the page: {:?}", run.per_link);
    assert!(flag.load(Ordering::Relaxed), "both networks downloaded at the same time");
    assert_eq!(o.stats().pages_for(ip(B)), 1, "B read the page once, for itself");
    assert_eq!(o.stats().pages_for(ip(A)), 0, "A never needed it");
    let wifi = last_link(&run, 1802);
    assert_eq!(wifi.source, Some(SourceState::Own), "{wifi:?}");
    let b = about(1802);
    assert!(b.iter().any(|l| l.contains("source resolved for this network") && l.contains("stage=\"origin_page\"")), "{b:?}");
    assert_eq!(count(&b, "joined the download with its own link"), 1, "{b:?}");
    assert_log_is_clean(&o);
}

// ── G. resume after every link expired ─────────────────────────────────────

/// Paused part way; every link it had expires. On resume the download is
/// still known by the link it was saved with, which is now turned away: the
/// provider's resolver gets a fresh one, the bytes on disk are shown to be
/// that file's, and only what is missing is fetched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g_a_resume_after_its_links_expired_resolves_fresh_ones_and_keeps_its_bytes() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = file_host(32 * MIB, |_| {}).await;
    let out = TempFile::new("g");
    // The download as it was saved: the link it was handed, which is about
    // to expire, is still what it is known by.
    let saved = acme(&o, &out);
    {
        let session = DownloadSession::prepare(saved.clone(), quick(), vec![iface(1601, "SrcEthernet", A)]).await.unwrap();
        let committed = Arc::new(AtomicU64::new(0));
        let seen = committed.clone();
        let run = tokio::spawn(async move { session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)).await });
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while committed.load(Ordering::Relaxed) < 12 * MIB {
            assert!(std::time::Instant::now() < deadline, "the first run never got far");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        run.abort();
        let _ = run.await;
    }
    // Every link issued so far is dead.
    o.set(|x| {
        let l = x.bound_links.as_mut().unwrap();
        l.expire(ip(A));
        l.expire(ip(B));
    });

    let before = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let session = DownloadSession::prepare(saved, quick(), two(1601)).await.unwrap();
    let restored = session.restored_bytes();
    let resume_log: Vec<String> = log_text().lines().filter(|l| l.contains("resume") || l.contains("fresh link") || l.contains("starting over")).map(str::to_string).collect();
    assert!(restored >= 10 * MIB, "the bytes on disk were kept: {restored}\n{resume_log:#?}");
    let summary = session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), o.body().as_ref(), "the resumed file is exact");
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed) - before;
    let missing = 32 * MIB - restored;
    assert!(sent < missing + 4 * MIB, "only the rest was fetched: {sent} sent, {missing} missing");
    assert!(o.stats().path_hits(&format!("/api/link/{KEY}")) >= 1);
    assert!(summary.per_interface_bytes.values().sum::<u64>() <= missing + MIB);
    let log = log_text();
    assert!(log.contains("resolved a fresh link") && log.contains("sampled bytes match"), "{log}");
    assert_log_is_clean(&o);
}

// ── J. a link that says when it expires: renewed before it is refused ──────

/// [`quick`] with at most sixteen connections on the link. Volt Boost's
/// probing on this capacity-bound link, on `quick`'s short windows under a
/// loaded run, now and then wins a step by the line's noise and climbs
/// 8 → 16 → 24 → 36 → 54 (66-…/tests/itg-jtimeline.log): the ahead proof's
/// windows then get a 55th of 1 MiB/s and took 9.5–10.1 s of the 10 s left,
/// against 1.6–2.5 s at sixteen (`tests/itg-jmeasure.log`). What these tests
/// prove is the renewal, not the level.
fn renewing() -> SessionConfig {
    let mut c = quick();
    c.limits.per_download = 16;
    c.limits.per_interface = 16;
    c.permits = ConnectionPermits::new(c.limits);
    c
}

/// ENG-044: the canonical address hands out signed links that say they
/// expire 20 s after they were issued (`?Expires=`), and the host refuses
/// one (403) from then on. The download lasts longer than a link does. Its
/// next link is asked for ahead of expiry (at half a link's life here, the
/// floor of `source::expiry`; a real link gets at least 30 s), proven
/// against the bytes on disk and used in place of the old one while the old
/// one still works: no request ever meets an expired link, and the file is
/// exact. The proof reads through the same simulated link the download
/// fills, so the half-life left must cover it under a loaded test run: at
/// 12 s and 384 KiB/s it once took 6.6 s, more than the 6 s there were.
/// Each window shares the link with the download's n connections, one
/// (n + 1)th of it, so they are held to [`renewing`]'s sixteen.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn j_a_link_that_says_when_it_expires_is_renewed_before_it_is_refused() {
    log_buffer();
    let o = file_host(28 * MIB, |l| {
        l.lifetime = Some(Duration::from_secs(20));
        l.expired_status = Some(403);
    })
    .await;
    // About 28 s for the file: longer than one link lives.
    o.set(|b| b.link_capacity_by_source = vec![(ip(A), MIB)]);
    let out = TempFile::new("ahead");
    // Committed bytes over time, for the longest pause in the download.
    let seen: Arc<Mutex<Vec<(Instant, u64)>>> = Arc::default();
    let sink = seen.clone();
    // The most connections the link carried: the proof shares it with them.
    let peak = Arc::new(AtomicU64::new(0));
    let most = peak.clone();
    let run = download_with(&o, canonical(&o, &out), renewing(), vec![iface(2101, "SrcEthernet", A)], move |s| {
        sink.lock().unwrap().push((Instant::now(), s.committed_bytes));
        let on_link = s.links.iter().filter(|l| l.interface_id == 2101).map(|l| l.active_connections as u64).max().unwrap_or(0);
        most.fetch_max(on_link, Ordering::Relaxed);
    })
    .await;
    assert!(run.exact);
    let a = about(2101);
    // The asked/renewed pairs, for the margin each renewal left: each
    // proof's seconds from its ask, by the log's own clock.
    for l in a.iter().filter(|l| l.contains("ahead of")) {
        eprintln!("{l}");
    }
    let clock = |l: &String| l.get(11..26).and_then(|t| Some(t.get(0..2)?.parse::<f64>().ok()? * 3600.0 + t.get(3..5)?.parse::<f64>().ok()? * 60.0 + t.get(6..)?.parse::<f64>().ok()?));
    let asked: Vec<f64> = a.iter().filter(|l| l.contains("asking for the next one ahead of time")).filter_map(clock).collect();
    let renewed: Vec<f64> = a.iter().filter(|l| l.contains("renewed ahead of expiry")).filter_map(clock).collect();
    let proofs: Vec<String> = asked.iter().zip(&renewed).map(|(a, r)| format!("{:.2}", r - a)).collect();
    eprintln!("MEASURE renewal proof_s={proofs:?} peak_connections={}", peak.load(Ordering::Relaxed));
    assert_eq!(
        o.stats().refused_responses.load(Ordering::Relaxed),
        0,
        "a request met an expired link: the refresh came too late (proofs {proofs:?} s, at most {} connections on the link): {a:?}",
        peak.load(Ordering::Relaxed)
    );
    let renewals = count(&a, "renewed ahead of expiry");
    assert!(renewals >= 1, "{a:?}");
    assert_eq!(count(&a, "refreshing its link"), 0, "no refusal-driven refresh was needed: {a:?}");
    assert_log_is_clean(&o);

    // No dip at a renewal: the bytes never stop for a second, from the first
    // to the last (telemetry every 100 ms).
    let stall = longest_stall(&seen.lock().unwrap(), 28 * MIB);
    println!("longest pause in committed bytes: {stall:?} over {renewals} renewal(s)");
    assert!(stall < Duration::from_secs(1), "the download paused {stall:?} around a renewal");

    // The same budget as the same download from links that never expire:
    // one more ask of the canonical address per renewal and nothing else,
    // and no more bytes than the control's plus each renewal's proof. (The
    // number of ranged requests is not compared here: how this download
    // splits into requests follows its pace, and two runs of it differ by
    // more than a renewal costs, 46 and 66 of them. The request budget is
    // compared request for request on one connection, in
    // `j_one_connection_spends_the_controls_requests_plus_the_same_few_per_renewal`.)
    let c = file_host(28 * MIB, |_| {}).await;
    c.set(|b| b.link_capacity_by_source = vec![(ip(A), MIB)]);
    let cout = TempFile::new("ahead-control");
    let control = download_with(&c, canonical(&c, &cout), renewing(), vec![iface(2102, "SrcEthernet", A)], |_| {}).await;
    assert!(control.exact);
    let canonical_path = format!("/get/{KEY}");
    let (asks, asks_control) = (o.stats().path_hits(&canonical_path), c.stats().path_hits(&canonical_path));
    let over = |s: &voltget_testserver::Stats| s.body_bytes_sent.load(Ordering::Relaxed).saturating_sub(28 * MIB);
    let (extra, extra_control) = (over(o.stats()), over(c.stats()));
    let proof: u64 = a
        .iter()
        .filter(|l| l.contains("renewed ahead of expiry"))
        .filter_map(|l| l.split("bytes=").nth(1)?.split_whitespace().next()?.parse::<u64>().ok())
        .sum();
    println!(
        "asks of the canonical address: {asks} (control {asks_control}); bytes past the file: {extra} (control {extra_control}, proofs {proof}); requests: {} (control {})",
        o.stats().total_requests.load(Ordering::Relaxed),
        c.stats().total_requests.load(Ordering::Relaxed)
    );
    assert_eq!(asks_control, 1, "the control asks once");
    assert_eq!(asks, 1 + renewals as u64, "one ask per renewal, no more");
    assert!(extra <= extra_control + proof + MIB, "renewals cost more bytes than their proofs: {extra} vs {extra_control} + {proof}");
}

/// ENG-044, the request budget itself. With one connection fetching the file
/// as a single range (`SingleConnection`), how the download splits into
/// requests no longer follows its pace, so the same download from links that
/// expire and from links that never do can be compared request for request:
/// every request beyond the control's belongs to a renewal, and each renewal
/// costs the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn j_one_connection_spends_the_controls_requests_plus_the_same_few_per_renewal() {
    log_buffer();
    let single = || SessionConfig { boost: BoostMode::SingleConnection, ..quick() };
    let o = file_host(28 * MIB, |l| {
        l.lifetime = Some(Duration::from_secs(20));
        l.expired_status = Some(403);
    })
    .await;
    o.set(|b| b.link_capacity_by_source = vec![(ip(A), MIB)]);
    let out = TempFile::new("single-ahead");
    let seen: Arc<Mutex<Vec<(Instant, u64)>>> = Arc::default();
    let sink = seen.clone();
    let run = download_with(&o, canonical(&o, &out), single(), vec![iface(2111, "SrcEthernet", A)], move |s| sink.lock().unwrap().push((Instant::now(), s.committed_bytes))).await;
    assert!(run.exact);
    let a = about(2111);
    assert_eq!(o.stats().refused_responses.load(Ordering::Relaxed), 0, "a request met an expired link: {a:?}");
    let renewals = count(&a, "renewed ahead of expiry") as u64;
    assert!(renewals >= 1, "{a:?}");
    assert_eq!(count(&a, "refreshing its link"), 0, "{a:?}");
    let stall = longest_stall(&seen.lock().unwrap(), 28 * MIB);
    assert!(stall < Duration::from_secs(1), "the download paused {stall:?} around a renewal");

    let c = file_host(28 * MIB, |_| {}).await;
    c.set(|b| b.link_capacity_by_source = vec![(ip(A), MIB)]);
    let cout = TempFile::new("single-ahead-control");
    let control = download_with(&c, canonical(&c, &cout), single(), vec![iface(2112, "SrcEthernet", A)], |_| {}).await;
    assert!(control.exact);
    let n = |s: &voltget_testserver::Stats| (s.total_requests.load(Ordering::Relaxed), s.ranged_requests.load(Ordering::Relaxed));
    let ((total, ranged), (total_c, ranged_c)) = (n(o.stats()), n(c.stats()));
    let canonical_path = format!("/get/{KEY}");
    let windows: u64 = a
        .iter()
        .filter(|l| l.contains("renewed ahead of expiry"))
        .filter_map(|l| l.split("windows=").nth(1)?.split_whitespace().next()?.parse::<u64>().ok())
        .sum();
    let (asks, asks_c) = (o.stats().path_hits(&canonical_path), c.stats().path_hits(&canonical_path));
    println!("ENG044-BUDGET renewals {renewals}; windows {windows}; requests {total} (control {total_c}); ranged {ranged} (control {ranged_c}); canonical asks {asks} (control {asks_c}); stall {stall:?}");
    // Every request beyond the control's is a renewal's. Each renewal asks the
    // canonical address once, and makes 2 ranged requests (the redirect
    // target's check and the proof's one-byte probe) plus one per window it
    // compared (logged), and no more. W1 left one slack a renewal (24 of 28
    // renewals): the proof shared the link, the one request's rate dipped,
    // and the straggler rule gave its future back, to be asked for again by
    // the same connection. C1: with one connection on the only link, nothing
    // is given back for its rate, so the budget is exact.
    assert_eq!(asks_c, 1, "the control asks once");
    assert_eq!(asks, 1 + renewals, "one ask per renewal, no more");
    assert_eq!(total - ranged, asks, "every request that is not ranged is an ask of the canonical address");
    assert_eq!(total_c - ranged_c, asks_c);
    let budget = ranged_c + 2 * renewals + windows;
    assert_eq!(ranged, budget, "ranged requests: the control's {ranged_c} + {renewals} renewal(s) × 2 + {windows} windows = {budget}");
}

/// The longest time committed bytes stood still between the first byte and
/// the last.
fn longest_stall(samples: &[(Instant, u64)], total: u64) -> Duration {
    let mut longest = Duration::ZERO;
    let mut last: Option<(Instant, u64)> = None;
    for &(t, b) in samples {
        match last {
            None if b > 0 => last = Some((t, b)),
            Some((t0, b0)) if b > b0 => {
                longest = longest.max(t.duration_since(t0));
                last = Some((t, b));
            }
            _ => {}
        }
        if b >= total {
            break;
        }
    }
    longest
}

// ── N-RES-B1. links that keep expiring, one network at a time ──────────────

/// B's link expires four times, each after B has rejoined with a fresh link
/// and carried 2 MiB more with it. Every refresh works, so B rejoins every
/// time: a budget meant for links that do not work is not spent by links
/// that do (N-RES-B1: the budget of three refreshes in ten minutes counted
/// these, and the fourth benched a healthy network).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_whose_working_links_keep_expiring_rejoins_every_time() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    let o = file_host(64 * MIB, |_| {}).await;
    // Slow enough that the four expiries, each a refresh away from the next,
    // all come before the file is done.
    o.set(|b| b.link_capacity_by_source = vec![(ip(A), MIB), (ip(B), MIB)]);
    let out = TempFile::new("rejoin");
    // (expiries, B's bytes when it last rejoined, waiting for a rejoin, seen it refreshing)
    let state = Arc::new(Mutex::new((0u32, 0u64, false, false)));
    let watcher = {
        let (o, state) = (o.clone(), state.clone());
        move |s: &ProgressSnapshot| {
            let Some(l) = s.links.iter().find(|l| l.interface_id == 2002) else { return };
            let own = matches!(l.source, Some(SourceState::Own));
            let mut st = state.lock().unwrap();
            if st.2 {
                // An expiry only counts once B has been refreshed and is back.
                if !own {
                    st.3 = true;
                } else if st.3 {
                    *st = (st.0, l.bytes_committed, false, false);
                }
            } else if st.0 < 4 && own && l.bytes_committed >= st.1 + 2 * MIB {
                st.0 += 1;
                st.2 = true;
                o.set(|x| x.bound_links.as_mut().unwrap().expire(ip(B)));
            }
        }
    };
    let run = download(&o, canonical(&o, &out), two(2001), watcher).await;
    assert!(run.exact);
    assert_eq!(state.lock().unwrap().0, 4, "B's link was expired four times");
    let b = about(2002);
    assert_eq!(count(&b, "joined the download with its own link"), 5, "the first join and one per expiry: {b:?}");
    assert_ne!(last_link(&run, 2002).health, LinkHealth::Offline, "B is still in the download: {:?}", last_link(&run, 2002));
    assert_log_is_clean(&o);
}

fn env_secs(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Every `VOLTGET_EXPIRY_EVERY_SECS` (30) one network's link expires, A and B
/// in turn, for `VOLTGET_EXPIRY_SOAK_SECS` (600) of downloading at 128 KiB/s
/// per network. Each expired network gets a fresh link and carries bytes
/// again before its next expiry; the other keeps carrying bytes meanwhile;
/// the file is exact, never restarted, and the log holds no link.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-RES-B1 soak: 10 minutes by default (VOLTGET_EXPIRY_SOAK_SECS, VOLTGET_EXPIRY_EVERY_SECS)"]
async fn links_expiring_every_thirty_seconds_are_refreshed_one_network_at_a_time() {
    if !aliases_available() {
        return;
    }
    log_buffer();
    const RATE: u64 = 128 * KIB;
    let soak = env_secs("VOLTGET_EXPIRY_SOAK_SECS", 600);
    let every = Duration::from_secs(env_secs("VOLTGET_EXPIRY_EVERY_SECS", 30));
    let size = 2 * RATE * soak;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.link_capacity_by_source = vec![(ip(A), RATE), (ip(B), RATE)];
    b.etag = None;
    b.last_modified = None;
    b.bound_links = Some(BoundLinks::new(KEY));
    let o = Arc::new(TestOrigin::start(b).await.unwrap());
    let out = TempFile::new("expiry-soak");

    // (seconds since start, A committed, B committed, A health, B health)
    type Sample = (f64, u64, u64, LinkHealth, LinkHealth);
    let samples: Arc<Mutex<Vec<Sample>>> = Arc::default();
    let started = std::time::Instant::now();
    let sink = samples.clone();
    let session = DownloadSession::prepare(canonical(&o, &out), quick(), two(1901)).await.unwrap();
    let mut run = tokio::spawn(async move {
        session
            .run(move |s| {
                let link = |id: u32| s.links.iter().find(|l| l.interface_id == id).map(|l| (l.bytes_committed, l.health));
                if let (Some(a), Some(b)) = (link(1901), link(1902)) {
                    sink.lock().unwrap().push((started.elapsed().as_secs_f64(), a.0, b.0, a.1, b.1));
                }
            })
            .await
    });

    // (seconds since start, which network)
    let mut expiries: Vec<(f64, &str)> = Vec::new();
    let result = loop {
        tokio::select! {
            r = &mut run => break r.unwrap(),
            _ = tokio::time::sleep(every) => {
                let (name, addr) = if expiries.len() % 2 == 0 { ("A", A) } else { ("B", B) };
                o.set(|x| x.bound_links.as_mut().unwrap().expire(ip(addr)));
                expiries.push((started.elapsed().as_secs_f64(), name));
                assert!(started.elapsed() < Duration::from_secs(soak * 4), "no end after {:?}: a hang", started.elapsed());
            }
        }
    };
    let elapsed = started.elapsed().as_secs_f64();
    let samples = std::mem::take(&mut *samples.lock().unwrap());
    let at = |t: f64| samples.iter().rev().find(|s| s.0 <= t).copied();

    // Per expiry: did the other network carry bytes until the next expiry,
    // and did the expired one carry bytes again before its own next one?
    let (mut stalled_other, mut never_back) = (0, 0);
    for (i, (t, name)) in expiries.iter().enumerate() {
        let other_end = expiries.get(i + 1).map_or(elapsed, |e| e.0);
        let own_end = expiries.get(i + 2).map_or(elapsed, |e| e.0);
        let (Some(s0), Some(s1), Some(s2)) = (at(*t), at(other_end), at(own_end)) else { continue };
        let (own, other) = if *name == "A" { (s2.1 - s0.1, s1.2 - s0.2) } else { (s2.2 - s0.2, s1.1 - s0.1) };
        stalled_other += usize::from(other == 0);
        never_back += usize::from(own == 0);
        eprintln!("t={t:>6.1}s expire {name}: other +{} KiB until the next expiry, {name} +{} KiB before its own next", other / KIB, own / KIB);
    }
    let (a, b) = (about(1901), about(1902));
    eprintln!(
        "N-RES-B1: {} expiries in {elapsed:.1}s, {}; joined A {} B {}; refreshing A {} B {}; could not refresh A {} B {}",
        expiries.len(),
        if result.is_ok() { "completed" } else { "failed" },
        count(&a, "joined the download with its own link"),
        count(&b, "joined the download with its own link"),
        count(&a, "refreshing its link"),
        count(&b, "refreshing its link"),
        count(&a, "could not refresh its link"),
        count(&b, "could not refresh its link"),
    );
    if let Some(last) = samples.last() {
        eprintln!("final: A {} KiB {:?}, B {} KiB {:?}", last.1 / KIB, last.3, last.2 / KIB, last.4);
    }

    assert_log_is_clean(&o);
    let summary = result.expect("the download completes");
    assert!(std::fs::read(&out.0).unwrap() == o.body().as_ref(), "the file is exactly the origin's");
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    assert!(sent < size + size / 10, "no restart: {sent} bytes sent for {size}");
    assert!(expiries.len() >= 2, "too short to expire both networks");
    assert_eq!(stalled_other, 0, "the healthy network stopped while the other refreshed");
    assert_eq!(never_back, 0, "an expired network never carried bytes again before its next expiry");
    assert_eq!(summary.per_interface_bytes.values().sum::<u64>(), size);
}
