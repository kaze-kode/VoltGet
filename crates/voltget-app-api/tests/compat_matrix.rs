// SPDX-License-Identifier: AGPL-3.0-only
//! The HTTP compatibility matrix: origins that behave the way real ones do,
//! including the broken ones, through the public Core API.
//!
//! Each case either finishes with a byte-exact file or stops with a reason
//! and nothing under the final name. Cases already proven elsewhere are
//! listed in `docs/HTTP-COMPATIBILITY.md` with the test that proves them;
//! this file holds the ones that were not.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, DownloadSummary, InterfaceSource, RetryPolicy,
    VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(961),
        ipv6_if_index: 961,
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

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "voltget-compat-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    let core = VoltGetCore::start(cfg).await.unwrap();
    // One attempt: each case is about what one attempt does with the origin.
    core.set_retry_policy(RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    core
}

async fn run(core: &VoltGetCore, req: CreateDownloadRequest) -> DownloadSummary {
    let id: DownloadId = core.create_download(req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state.is_terminal() {
            return s;
        }
        assert!(Instant::now() < deadline, "never finished: {:?} {} bytes", s.state, s.downloaded_bytes);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// Completed, and byte for byte what the origin serves.
fn intact(s: &DownloadSummary, origin: &TestOrigin) {
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    let got = std::fs::read(&s.destination).unwrap();
    assert_eq!(sha(&got), sha(origin.body().as_ref()), "the file differs from what the origin serves");
}

const LEN: usize = 3 * 1024 * 1024;

#[tokio::test]
async fn an_origin_that_advertises_ranges_but_ignores_them_still_gives_an_intact_file() {
    let dir = scratch("liar");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(LEN));
    b.support_ranges = false;
    b.claim_ranges_anyway = true;
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let s = run(&core, CreateDownloadRequest::new(origin.file_url(), "")).await;
    intact(&s, &origin);
    let d = core.get_download(s.id).await.unwrap();
    assert!(d.segmentation_note.is_some(), "the row says why it was one stream");
}

#[tokio::test]
async fn an_unknown_length_chunked_body_completes() {
    let dir = scratch("chunked");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(LEN));
    b.support_ranges = false;
    b.send_length = false;
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let s = run(&core, CreateDownloadRequest::new(origin.file_url(), "")).await;
    intact(&s, &origin);
    assert_eq!(s.total_bytes, Some(LEN as u64), "the length is known once it has all arrived");
}

#[tokio::test]
async fn a_body_cut_short_on_every_range_still_completes_intact() {
    let dir = scratch("cut");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(LEN));
    b.fail_after_bytes = Some(200 * 1024);
    // Paced, so what is sent before the cut reaches the wire: unpaced, the
    // test origin errors the body before hyper has flushed a byte of it.
    b.throttle_bps = Some(32 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let s = run(&core, CreateDownloadRequest::new(origin.file_url(), "")).await;
    intact(&s, &origin);
}

#[tokio::test]
async fn a_site_that_checks_the_referer_on_every_range_is_answered() {
    let dir = scratch("referer");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(LEN));
    b.require_headers = vec![("referer".into(), "https://files.example/page".into())];
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.referer = Some("https://files.example/page".into());
    intact(&run(&core, req).await, &origin);
    assert!(origin.stats().ranged_requests.load(Ordering::Relaxed) > 1, "it was segmented, and every range carried it");

    // Without it the site refuses, and the refusal is the answer — not a
    // hotlink page saved under the file's name.
    let s = run(&core, CreateDownloadRequest::new(origin.file_url(), "")).await;
    assert_eq!(s.state, DownloadState::Failed);
    assert!(s.error.unwrap().message.contains("403"));
    assert!(!Path::new(&s.destination).exists());
}

#[tokio::test]
async fn a_custom_header_a_site_requires_reaches_every_range() {
    let dir = scratch("header");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(LEN));
    b.require_headers = vec![("x-api-key".into(), "k-123".into()), ("user-agent".into(), "Tool/1.0".into())];
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.headers = vec![("X-Api-Key".into(), "k-123".into())];
    req.user_agent = Some("Tool/1.0".into());
    intact(&run(&core, req).await, &origin);
    assert!(origin.stats().ranged_requests.load(Ordering::Relaxed) > 1);
}

#[tokio::test]
async fn an_origin_with_no_validator_at_all_still_downloads_intact() {
    let dir = scratch("novalidator");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(LEN));
    b.etag = None;
    b.last_modified = None;
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    intact(&run(&core, CreateDownloadRequest::new(origin.file_url(), "")).await, &origin);
}

#[tokio::test]
async fn last_modified_alone_is_enough_to_download_intact() {
    let dir = scratch("lastmod");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(LEN));
    b.etag = None;
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    intact(&run(&core, CreateDownloadRequest::new(origin.file_url(), "")).await, &origin);
}

#[tokio::test]
async fn a_slow_body_completes_intact() {
    let dir = scratch("slow");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(512 * 1024));
    b.throttle_bps = Some(256 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    intact(&run(&core, CreateDownloadRequest::new(origin.file_url(), "")).await, &origin);
}

#[tokio::test]
async fn a_body_that_stalls_once_is_taken_over_and_completes() {
    let dir = scratch("stall");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(LEN));
    b.stall_sources = vec![("127.0.0.1".parse().unwrap(), 64 * 1024)];
    b.stall_limit = Some(1);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    intact(&run(&core, CreateDownloadRequest::new(origin.file_url(), "")).await, &origin);
    assert!(origin.stats().stalled_responses.load(Ordering::Relaxed) >= 1, "the stall happened");
}

#[tokio::test]
async fn a_redirect_chain_to_another_origin_ends_at_the_real_file() {
    let dir = scratch("xorigin");
    let target = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(LEN))).await.unwrap();
    let mut b = Behaviour::serving(Vec::<u8>::new());
    b.redirect_to = Some((302, target.url("/redirect/3")));
    let front = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let s = run(&core, CreateDownloadRequest::new(front.url("/redirect-to"), "")).await;
    intact(&s, &target);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http2_over_tls_downloads_intact_on_one_adapter() {
    let dir = scratch("h2");
    let (origin, ca) = TestOrigin::start_tls(Behaviour::serving(Behaviour::pseudo_random(LEN))).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let core = start(&dir.0).await;
    let s = run(&core, CreateDownloadRequest::new(origin.file_url(), "")).await;
    intact(&s, &origin);
    assert!(origin.stats().h2_connections.load(Ordering::Relaxed) >= 1, "it negotiated HTTP/2");
}

/// HTTP/2 flow control is not what limits a connection. A window caps a
/// connection at one window per round trip: at hyper's default 2 MiB, 32 MiB
/// over one connection 300 ms away cannot take less than 4.8 s, whatever
/// the line. Through a real round trip (`LatencyProxy`), on one connection.
///
/// On several threads: the origin, the path and the engine take their turns
/// on one otherwise, and a slow processor is measured instead of the line.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http2_is_not_held_to_a_small_window_per_round_trip() {
    const SIZE: usize = 32 * 1024 * 1024;
    let dir = scratch("h2-window");
    let (origin, ca) = TestOrigin::start_tls(Behaviour::serving(Behaviour::pseudo_random(SIZE))).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let path = voltget_testserver::LatencyProxy::start(origin.addr(), Duration::from_millis(300), 4 * SIZE).await.unwrap();
    let url = origin.file_url().replace(&format!(":{}/", origin.addr().port()), &format!(":{}/", path.port()));
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(url, "");
    req.policy.acceleration = Some(voltget_app_api::dto::Acceleration::SingleConnection);
    let started = Instant::now();
    let s = run(&core, req).await;
    let took = started.elapsed();
    intact(&s, &origin);
    assert!(origin.stats().h2_connections.load(Ordering::Relaxed) >= 1, "it negotiated HTTP/2");
    assert!(took < Duration::from_millis(3600), "32 MiB over one HTTP/2 connection took {took:?}");
}

/// An HTTPS address the user typed is never moved to plain HTTP behind
/// their back: the redirect is refused, the plain-HTTP origin is never
/// asked, and the failure says why. (Browser links were already refused;
/// MASTER PROMPT 2 extends it to every download.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_typed_https_download_is_never_downgraded_to_http() {
    let dir = scratch("downgrade");
    let plain = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(LEN))).await.unwrap();
    let mut b = Behaviour::serving(Behaviour::pseudo_random(LEN));
    b.routes.push(voltget_testserver::Route::redirect("/go.bin", plain.file_url()));
    let (secure, ca) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    let core = start(&dir.0).await;
    let s = run(&core, CreateDownloadRequest::new(secure.url("/go.bin"), "")).await;
    assert_eq!(s.state, DownloadState::Failed);
    assert_eq!(s.error.as_ref().map(|e| e.code), Some(voltget_app_api::ErrorCode::InsecureRedirect), "{:?}", s.error);
    assert_eq!(plain.stats().total_requests.load(Ordering::Relaxed), 0, "the plain-HTTP origin was asked");
}
