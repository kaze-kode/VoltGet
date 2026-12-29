// SPDX-License-Identifier: AGPL-3.0-only
//! HTTP/3 (MP3 Phase D): the same download, carried over QUIC.
//!
//! The origin is the test server answering HTTP/3 on its TLS port and saying
//! so (`Alt-Svc`), with a certificate trusted only by this test. What is
//! checked is that HTTP/3 changes the transport and nothing else: the file
//! is exact, ranges and resume are exact, a preview comes first, a cancel
//! stops, and HTTP/3 is used only when asked for, never through a proxy,
//! and given up gracefully for TCP when UDP does not get through.
#![cfg(feature = "test-trust-roots")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: usize = 1024 * 1024;

fn link(id: u32) -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: id,
        name: format!("Link{id}"),
        description: "synthetic test adapter".into(),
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
        Self(std::env::temp_dir().join(format!("voltget-h3-{tag}-{}.bin", std::process::id())))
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

async fn h3_origin(b: Behaviour) -> TestOrigin {
    let (origin, ca) = TestOrigin::start_tls_h3(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    origin
}

fn cfg(http3: bool) -> SessionConfig {
    let mut c = SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(100), ..SessionConfig::default() };
    c.client.http3 = http3;
    c
}

fn count(a: &AtomicU64) -> u64 {
    a.load(Ordering::Relaxed)
}

async fn download(origin: &TestOrigin, out: &TempFile, cfg: SessionConfig, id: u32) {
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg, link(id)).await.unwrap();
    session.run(|_| {}).await.expect("download completes");
}

/// One test at a time: a QUIC handshake gets 300 ms before the connection goes
/// over TCP, and tests racing each other for a slow processor lose that race.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_moves_to_http3_when_the_origin_offers_it() {
    let _one = ONE.lock().await;
    let body = Behaviour::pseudo_random(24 * MIB);
    let origin = h3_origin(Behaviour::serving(body.clone())).await;
    let out = TempFile::new("moves");
    download(&origin, &out, cfg(true), 9301).await;
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "exact file over HTTP/3");
    let st = origin.stats();
    let (h3, all) = (count(&st.h3_requests), count(&st.total_requests));
    println!("h3 requests {h3} of {all}; h3 connections {}", count(&st.h3_connections));
    assert!(count(&st.h3_connections) >= 1, "QUIC was used");
    // The first answer (over TCP) is where the origin says it speaks HTTP/3;
    // from then on the ranges go over QUIC.
    assert!(h3 >= all.saturating_sub(2) && h3 > 0, "{h3} of {all} requests over HTTP/3");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http3_is_used_only_when_asked_for() {
    let _one = ONE.lock().await;
    let body = Behaviour::pseudo_random(4 * MIB);
    let origin = h3_origin(Behaviour::serving(body.clone())).await;
    let out = TempFile::new("off");
    download(&origin, &out, cfg(false), 9302).await;
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    assert_eq!(count(&origin.stats().h3_connections), 0, "advertised but not asked for: TCP only");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn when_udp_does_not_get_through_tcp_carries_the_download_and_quic_is_not_retried_at_once() {
    let _one = ONE.lock().await;
    let body = Behaviour::pseudo_random(4 * MIB);
    let mut origin = h3_origin(Behaviour::serving(body.clone())).await;
    // Learn the offer, then lose UDP: the origin still advertises HTTP/3.
    let first = TempFile::new("learn");
    download(&origin, &first, cfg(true), 9303).await;
    origin.stop_h3();
    let h3_before = count(&origin.stats().h3_requests);

    let out = TempFile::new("fallback");
    let started = Instant::now();
    download(&origin, &out, cfg(true), 9303).await;
    let fell_back = started.elapsed();
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "exact over TCP");
    assert_eq!(count(&origin.stats().h3_requests), h3_before, "nothing more over HTTP/3");
    // At most one QUIC handshake timeout (3 s), then TCP.
    assert!(fell_back < Duration::from_secs(10), "fell back in {fell_back:?}");

    // Marked broken on this adapter: the next download does not wait again.
    let again = TempFile::new("again");
    let started = Instant::now();
    download(&origin, &again, cfg(true), 9303).await;
    assert!(started.elapsed() < Duration::from_secs(3), "no second wait: {:?}", started.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http3_never_goes_around_a_proxy() {
    let _one = ONE.lock().await;
    let body = Behaviour::pseudo_random(4 * MIB);
    let origin = h3_origin(Behaviour::serving(body.clone())).await;
    let proxy = voltget_testserver::TestProxy::start(voltget_testserver::TestProxyKind::Http, None).await.unwrap();
    let mut c = cfg(true);
    c.client.proxy = Some(Arc::new(voltget_core::net::proxy::Proxy::new(voltget_core::net::proxy::ProxyKind::Http, "127.0.0.1", proxy.port())));
    for i in 0..2 {
        let out = TempFile::new(&format!("proxy{i}"));
        download(&origin, &out, c.clone(), 9304).await;
        assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    }
    assert_eq!(count(&origin.stats().h3_connections), 0, "a proxy carries TCP; QUIC would bypass it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ranges_survive_broken_responses_and_a_resume_is_exact_over_http3() {
    let _one = ONE.lock().await;
    let body = Behaviour::pseudo_random(16 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(4_000_000);
    let origin = h3_origin(b).await;
    let out = TempFile::new("resume");
    // Learn the offer first so the interrupted run is on HTTP/3 throughout.
    let warm = TempFile::new("resume-warm");
    origin.set(|b| b.throttle_bps = None);
    download(&origin, &warm, cfg(true), 9305).await;
    origin.set(|b| b.throttle_bps = Some(4_000_000));
    {
        let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
        let session = DownloadSession::prepare(req, cfg(true), link(9305)).await.unwrap();
        let committed = Arc::new(AtomicU64::new(0));
        let seen = committed.clone();
        let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
        let until = Instant::now() + Duration::from_secs(30);
        while committed.load(Ordering::Relaxed) < body.len() as u64 / 3 {
            assert!(Instant::now() < until, "the first run never reached a third");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        running.abort();
        let _ = running.await;
    }
    // Every response now breaks off after 1 MiB: the ranges are asked for
    // again and still land exactly.
    origin.set(|b| {
        b.throttle_bps = None;
        b.fail_after_bytes = Some(MIB as u64);
    });
    let h3_before = count(&origin.stats().h3_requests);
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg(true), link(9305)).await.unwrap();
    let restored = session.restored_bytes();
    assert!(restored > 0 && restored < body.len() as u64, "restored {restored}");
    session.run(|_| {}).await.expect("completes despite broken responses");
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "resumed file exact");
    assert!(count(&origin.stats().h3_requests) > h3_before, "the resume ran over HTTP/3");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_preview_comes_first_and_a_cancel_stops_over_http3() {
    let _one = ONE.lock().await;
    let body = Behaviour::pseudo_random(32 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(2_000_000);
    let origin = h3_origin(b).await;
    let warm = TempFile::new("prev-warm");
    origin.set(|b| b.throttle_bps = None);
    download(&origin, &warm, cfg(true), 9306).await;
    origin.set(|b| b.throttle_bps = Some(2_000_000));

    let out = TempFile::new("preview");
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg(true), link(9306)).await.unwrap();
    let handle = session.handle();
    handle.want_prefix(4 * MIB as u64);
    let running = tokio::spawn(session.run(|_| {}));
    let until = Instant::now() + Duration::from_secs(30);
    while handle.written_prefix() < 4 * MIB as u64 {
        assert!(Instant::now() < until, "the preview's start never arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Still downloading: the bytes are in the part file.
    let disk = std::fs::read(voltget_core::partial::part_path(&out.0)).unwrap();
    assert_eq!(&disk[..4 * MIB], &body[..4 * MIB], "the start is on disk, exact, first");
    handle.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(10), running).await.expect("a cancel stops promptly").unwrap();
    assert!(ended.is_err(), "cancelled, not completed");
    assert!(count(&origin.stats().h3_requests) > 0);
}

// ── O3-9: the HTTP/3 security controls, end to end ───────────────────────

/// A client on `link(id)` that may use HTTP/3. Each test uses its own
/// adapter id: what an origin said about HTTP/3 is remembered per adapter.
fn h3_client(id: u32) -> voltget_core::net::InterfaceClient {
    let tls = voltget_core::net::tls::client_config().unwrap();
    let opts = voltget_core::net::ClientConfigOpts { http3: true, ..Default::default() };
    voltget_core::net::InterfaceClient::new(link(id).remove(0), tls, opts, Arc::new(AtomicU64::new(0)))
}

async fn get(c: &voltget_core::net::InterfaceClient, url: &str, local: voltget_core::net::context::LocalDestinations) -> voltget_core::Result<voltget_core::net::HttpVersion> {
    use http_body_util::BodyExt;
    let mut req = http::Request::get(url).body(http_body_util::Full::new(bytes::Bytes::new())).unwrap();
    req.extensions_mut().insert(local);
    let r = c.send(req).await?;
    let version = r.version;
    let _ = r.response.into_body().collect().await;
    Ok(version)
}

/// A TCP-only HTTPS origin, trusted, whose `/alt` answer advertises `alt`.
async fn advertising(alt: String) -> TestOrigin {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.routes = vec![voltget_testserver::Route::new("/alt", "text/plain", "ok").with_header("Alt-Svc", alt)];
    let (origin, ca) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    origin
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_http3_endpoint_with_an_untrusted_certificate_is_never_used() {
    let _one = ONE.lock().await;
    use voltget_core::net::context::LocalDestinations::Allow;
    // Control: the same arrangement with a trusted endpoint is taken.
    let trusted = h3_origin(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await;
    let front = advertising(format!("h3=\":{}\"; ma=60", trusted.h3_port().unwrap())).await;
    let c = h3_client(9311);
    get(&c, &front.url("/alt"), Allow).await.unwrap();
    assert_eq!(get(&c, &front.url("/file"), Allow).await.unwrap(), voltget_core::net::HttpVersion::Http3, "control: HTTP/3 taken");
    assert!(count(&trusted.stats().h3_requests) >= 1);

    // An endpoint whose certificate nothing here trusts.
    let (untrusted, _ca_not_added) = TestOrigin::start_tls_h3(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let front = advertising(format!("h3=\":{}\"; ma=60", untrusted.h3_port().unwrap())).await;
    let c = h3_client(9312);
    get(&c, &front.url("/alt"), Allow).await.unwrap();
    let v = get(&c, &front.url("/file"), Allow).await.expect("TCP carries it");
    assert_ne!(v, voltget_core::net::HttpVersion::Http3);
    assert_eq!(count(&untrusted.stats().h3_requests), 0, "no request went to an endpoint whose certificate failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http3_obeys_the_refusal_of_this_computer() {
    let _one = ONE.lock().await;
    use voltget_core::net::context::LocalDestinations::{Allow, Deny};
    let origin = h3_origin(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await;
    let c = h3_client(9313);
    get(&c, &origin.file_url(), Allow).await.unwrap();
    assert_eq!(get(&c, &origin.file_url(), Allow).await.unwrap(), voltget_core::net::HttpVersion::Http3, "control: HTTP/3 in use");
    let (conns, requests) = (count(&origin.stats().h3_connections), count(&origin.stats().total_requests));
    assert!(get(&c, &origin.file_url(), Deny).await.is_err(), "this computer is refused");
    assert_eq!(count(&origin.stats().h3_connections), conns, "no QUIC connection to a refused address");
    assert_eq!(count(&origin.stats().total_requests), requests, "nothing reached it at all");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_alt_svc_naming_another_host_is_never_taken() {
    let _one = ONE.lock().await;
    use voltget_core::net::context::LocalDestinations::Allow;
    // Its certificate is for `localhost` and trusted, and the QUIC handshake
    // would present the origin's own name: only the host rule stops it.
    let other = h3_origin(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await;
    let front = advertising(format!("h3=\"127.0.0.1:{}\"; ma=60", other.h3_port().unwrap())).await;
    let c = h3_client(9314);
    get(&c, &front.url("/alt"), Allow).await.unwrap();
    for _ in 0..2 {
        assert_ne!(get(&c, &front.url("/file"), Allow).await.unwrap(), voltget_core::net::HttpVersion::Http3);
    }
    assert_eq!(count(&other.stats().h3_connections), 0, "another host's endpoint was never contacted");
}

// ── N-NET-13: HTTP/3 lost and churned, again and again ─────────────────────

use std::sync::{Mutex, OnceLock};
use voltget_core::net::quic::H3_CONNECT_TIMEOUT;

type Lines = Arc<Mutex<Vec<(Instant, String)>>>;

/// INFO lines as they were written, each with when. One subscriber per test
/// binary; only the loop below reads it.
fn log() -> &'static Lines {
    static BUF: OnceLock<Lines> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf: Lines = Arc::default();
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || Line(sink.clone()))
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one subscriber per test binary");
        buf
    })
}

struct Line(Lines);

impl std::io::Write for Line {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().push((Instant::now(), String::from_utf8_lossy(b).into_owned()));
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// When adapter `id` gave HTTP/3 up for TCP, from `since`.
fn fallbacks(id: u32, since: Instant) -> Vec<Instant> {
    let tag = format!("adapter=Link{id} ");
    log()
        .lock()
        .unwrap()
        .iter()
        .filter(|(t, l)| *t >= since && l.contains("HTTP/3 unavailable") && l.contains(&tag))
        .map(|(t, _)| *t)
        .collect()
}

/// Connections that gave up together: all within one handshake timeout of
/// the first, so nothing waited a second time.
fn one_wave(at: &[Instant]) -> bool {
    match (at.iter().min(), at.iter().max()) {
        (Some(a), Some(b)) => *b - *a < H3_CONNECT_TIMEOUT,
        _ => true,
    }
}

fn exact_file(out: &TempFile, body: &[u8]) -> Result<(), String> {
    match std::fs::read(&out.0) {
        Ok(got) if got == body => Ok(()),
        _ => Err("the file is not byte-exact".into()),
    }
}

async fn timed(origin: &TestOrigin, id: u32, tag: &str) -> Result<(Duration, TempFile), String> {
    let out = TempFile::new(&format!("{tag}-{id}"));
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let started = Instant::now();
    let session = DownloadSession::prepare(req, cfg(true), link(id)).await.map_err(|e| format!("{tag}: {e}"))?;
    session.run(|_| {}).await.map_err(|e| format!("{tag}: {e}"))?;
    Ok((started.elapsed(), out))
}

/// The QUIC server goes away while the download runs over it: TCP carries
/// the rest after one wait, and the next download on the adapter does not
/// wait at all.
async fn quic_stopped_mid_download(id: u32) -> Result<String, String> {
    let body = Behaviour::pseudo_random(24 * MIB);
    let mut origin = h3_origin(Behaviour::serving(body.clone())).await;
    timed(&origin, id, "stop-warm").await?;
    origin.set(|b| b.origin_capacity_bps = Some(6 * MIB as u64));
    let out = TempFile::new(&format!("stop-{id}"));
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let session = DownloadSession::prepare(req, cfg(true), link(id)).await.map_err(|e| e.to_string())?;
    let committed = Arc::new(AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = Instant::now() + Duration::from_secs(30);
    while committed.load(Ordering::Relaxed) < body.len() as u64 / 3 {
        if Instant::now() > until {
            return Err("never reached a third".into());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let h3_before = count(&origin.stats().h3_requests);
    let stopped = Instant::now();
    origin.stop_h3();
    running.await.unwrap().map_err(|e| format!("failed once QUIC stopped: {e}"))?;
    exact_file(&out, &body)?;
    let tcp_after = origin.stats().spans().iter().filter_map(|s| s.first_byte).filter(|t| *t >= stopped).min().map(|t| t - stopped);
    let waves = fallbacks(id, stopped);
    origin.set(|b| b.origin_capacity_bps = None);
    let (next, _) = timed(&origin, id, "stop-next").await?;
    let h3_after = count(&origin.stats().h3_requests);
    let line = format!(
        "TCP's first byte {tcp_after:?} after QUIC stopped, {} fallbacks in one wave: {}, next download {next:?}, h3 requests after the stop {}",
        waves.len(),
        one_wave(&waves),
        h3_after - h3_before
    );
    let ok = one_wave(&waves) && tcp_after.is_some_and(|t| t < 2 * H3_CONNECT_TIMEOUT) && next < H3_CONNECT_TIMEOUT && h3_after == h3_before;
    if ok { Ok(line) } else { Err(line) }
}

/// UDP lost between two downloads: the next one waits once, the one after
/// not at all.
async fn udp_lost_after_learning(id: u32) -> Result<String, String> {
    let body = Behaviour::pseudo_random(8 * MIB);
    let mut origin = h3_origin(Behaviour::serving(body.clone())).await;
    timed(&origin, id, "udp-warm").await?;
    origin.stop_h3();
    let since = Instant::now();
    let (first, out) = timed(&origin, id, "udp-first").await?;
    exact_file(&out, &body)?;
    let waves = fallbacks(id, since);
    let (second, out) = timed(&origin, id, "udp-second").await?;
    exact_file(&out, &body)?;
    let line = format!("{} fallbacks in one wave: {}, first {first:?}, second {second:?}", waves.len(), one_wave(&waves));
    if one_wave(&waves) && first < 2 * H3_CONNECT_TIMEOUT + Duration::from_secs(2) && second < H3_CONNECT_TIMEOUT {
        Ok(line)
    } else {
        Err(line)
    }
}

/// What the origin says about HTTP/3 changes between downloads: a short
/// `ma` runs out, a port nothing answers on, back to the right one, `clear`.
/// The dead port costs one head start, never the 3 s handshake limit; while a
/// probe to it is still running in the download, the good port is not tried.
/// `clear` is checked where the client really receives it (F15, S3
/// 2026-10-21): with a fresh working alternative the client goes straight to
/// it (RFC 7838 §2.4) and never asks the origin, so the old step could only
/// pass through a broken mark from an earlier failure, never through `clear`.
/// Another adapter is not held to this one's state.
async fn alt_svc_churn(id: u32) -> Result<String, String> {
    let body = Behaviour::pseudo_random(8 * MIB);
    let back = h3_origin(Behaviour::serving(body.clone())).await;
    let (front, ca) = TestOrigin::start_tls(Behaviour::serving(body.clone())).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let good = back.h3_port().unwrap();
    let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let h3 = || count(&back.stats().h3_requests);
    let mut steps = Vec::new();
    let mut ok = true;

    front.advertise_alt_svc(Some(&format!("h3=\":{good}\"; ma=1")));
    let before = h3();
    let (t, out) = timed(&front, id, "churn-learn").await?;
    exact_file(&out, &body)?;
    ok &= h3() > before;
    steps.push(format!("ma=1: {t:?}, {} over HTTP/3", h3() - before));

    tokio::time::sleep(Duration::from_millis(1500)).await;
    front.advertise_alt_svc(Some(&format!("h3=\":{dead}\"; ma=60")));
    let (before, since) = (h3(), Instant::now());
    let (t, out) = timed(&front, id, "churn-dead").await?;
    exact_file(&out, &body)?;
    let waves = fallbacks(id, since);
    ok &= one_wave(&waves) && h3() == before && t < H3_CONNECT_TIMEOUT;
    steps.push(format!("dead port: {t:?}, {} fallbacks in one wave: {}", waves.len(), one_wave(&waves)));

    front.advertise_alt_svc(Some(&format!("h3=\":{good}\"; ma=60")));
    let (before, since) = (h3(), Instant::now());
    let (t, out) = timed(&front, id, "churn-after").await?;
    exact_file(&out, &body)?;
    let waves = fallbacks(id, since);
    ok &= waves.is_empty() && h3() == before && t < H3_CONNECT_TIMEOUT;
    steps.push(format!("good port again: {t:?}, {} fallbacks, {} over HTTP/3", waves.len(), h3() - before));

    // `clear`, received. Control first: the good port is fresh (ma=60) and
    // usable, so a fresh adapter goes over HTTP/3 without asking the origin.
    front.advertise_alt_svc(Some(&format!("h3=\":{good}\"; ma=60")));
    let before = h3();
    let (_, out) = timed(&front, id + 3, "churn-fresh").await?;
    exact_file(&out, &body)?;
    let control = h3() > before;
    ok &= control;
    // Then the origin says `clear` on a response the client reads: through a
    // proxy (QUIC never goes there; the Alt-Svc of the TCP answer is read).
    front.advertise_alt_svc(Some("clear"));
    let proxy = voltget_testserver::TestProxy::start(voltget_testserver::TestProxyKind::Http, None).await.unwrap();
    let mut via = cfg(true);
    via.client.proxy = Some(Arc::new(voltget_core::net::proxy::Proxy::new(voltget_core::net::proxy::ProxyKind::Http, "127.0.0.1", proxy.port())));
    let served = count(&front.stats().total_requests);
    let out = TempFile::new(&format!("churn-say-clear-{id}"));
    let req = DownloadRequest::new(front.file_url(), &out.0).unwrap();
    DownloadSession::prepare(req, via, link(id + 4)).await.map_err(|e| e.to_string())?.run(|_| {}).await.map_err(|e| e.to_string())?;
    exact_file(&out, &body)?;
    let told = count(&front.stats().total_requests) > served;
    ok &= told;
    // A fresh adapter, no mark anywhere: no QUIC connection at all, the
    // origin itself serves the file, no fallback, no wait.
    let (before, quic, by_front, since) = (h3(), count(&back.stats().h3_connections), count(&front.stats().total_requests), Instant::now());
    let (t, out) = timed(&front, id + 5, "churn-clear").await?;
    exact_file(&out, &body)?;
    let waves = fallbacks(id + 5, since);
    let new_quic = count(&back.stats().h3_connections) - quic;
    ok &= h3() == before && new_quic == 0 && count(&front.stats().total_requests) > by_front && waves.is_empty() && t < H3_CONNECT_TIMEOUT;
    steps.push(format!(
        "clear (received; control over HTTP/3: {control}, clear served: {told}): {t:?}, {} fallbacks, {} over HTTP/3, {new_quic} QUIC connections",
        waves.len(),
        h3() - before
    ));

    front.advertise_alt_svc(Some(&format!("h3=\":{good}\"; ma=60")));
    let before = h3();
    let (t, out) = timed(&front, id + 1, "churn-other").await?;
    exact_file(&out, &body)?;
    ok &= h3() > before;
    steps.push(format!("another adapter: {t:?}, {} over HTTP/3", h3() - before));
    let line = steps.join("; ");
    if ok { Ok(line) } else { Err(line) }
}

/// Through a proxy, never QUIC, whatever the origin offers.
async fn proxied(id: u32) -> Result<String, String> {
    let body = Behaviour::pseudo_random(4 * MIB);
    let origin = h3_origin(Behaviour::serving(body.clone())).await;
    let proxy = voltget_testserver::TestProxy::start(voltget_testserver::TestProxyKind::Http, None).await.unwrap();
    let mut c = cfg(true);
    c.client.proxy = Some(Arc::new(voltget_core::net::proxy::Proxy::new(voltget_core::net::proxy::ProxyKind::Http, "127.0.0.1", proxy.port())));
    for i in 0..2 {
        let out = TempFile::new(&format!("proxied-{id}-{i}"));
        let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
        let session = DownloadSession::prepare(req, c.clone(), link(id)).await.map_err(|e| e.to_string())?;
        session.run(|_| {}).await.map_err(|e| e.to_string())?;
        exact_file(&out, &body)?;
    }
    let quic = count(&origin.stats().h3_connections);
    let line = format!("{quic} QUIC connections, {} tunnels", proxy.stats.tunnels.load(Ordering::Relaxed));
    if quic == 0 { Ok(line) } else { Err(line) }
}

/// N-NET-13. `VOLTGET_H3_RUNS` runs (20) of every case above.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-NET-13 loop: VOLTGET_H3_RUNS"]
async fn http3_lost_or_churned_falls_back_once_and_stays_exact_again_and_again() {
    let _one = ONE.lock().await;
    log();
    let runs: u32 = std::env::var("VOLTGET_H3_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
    let mut failed = 0;
    for n in 0..runs {
        let base = 9400 + n * 10;
        let results = [
            ("QUIC stopped mid-download", quic_stopped_mid_download(base).await),
            ("UDP lost after learning", udp_lost_after_learning(base + 1).await),
            ("Alt-Svc churn", alt_svc_churn(base + 2).await),
            ("through a proxy", proxied(base + 4).await),
        ];
        for (what, r) in results {
            failed += r.is_err() as u32;
            println!("run {}/{runs} {what} {}: {}", n + 1, if r.is_ok() { "PASS" } else { "FAIL" }, r.unwrap_or_else(|e| e));
        }
    }
    assert_eq!(failed, 0, "{failed} cases failed");
}
