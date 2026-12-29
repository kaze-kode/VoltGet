// SPDX-License-Identifier: AGPL-3.0-only
//! Windows sign-in (Negotiate, NTLM) through the Core: which identity a
//! download offers, a refused sign-in waiting for a login, a change of
//! policy or login letting it go again, and HTTPS with the TLS channel bound
//! in. The origin checks every token with Windows itself.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, LoginRequest, VoltGetCore, WaitReason, WindowsSignIn};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin, WindowsAuth, WindowsScheme};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(962),
        ipv6_if_index: 962,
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
    let d = std::env::temp_dir().join(format!("voltget-winsign-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    VoltGetCore::start(cfg).await.unwrap()
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, pred: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if pred(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {:?} {:?}", s.state, s.waiting, s.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn windows_origin(scheme: WindowsScheme, len: usize) -> (Behaviour, Vec<u8>) {
    let body = Behaviour::pseudo_random(len);
    let mut b = Behaviour::serving(body.clone());
    b.windows_auth = Some(WindowsAuth::new(scheme));
    (b, body.to_vec())
}

async fn add(core: &VoltGetCore, dir: &Path, url: String, login: Option<LoginRequest>) -> DownloadId {
    let mut req = CreateDownloadRequest::new(url, dir.join("downloads").to_string_lossy());
    req.login = login;
    core.create_download(req).await.unwrap()
}

/// An intranet address (here loopback) is offered the Windows logon by
/// default: the download signs in and finishes, nothing asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_intranet_site_gets_the_windows_logon_by_default() {
    let dir = scratch("intranet");
    let core = start(&dir.0).await;
    let (b, body) = windows_origin(WindowsScheme::Both, 3 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let id = add(&core, &dir.0, origin.file_url(), None).await;
    let s = until(&core, id, "completed", |s| s.state.is_terminal()).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    let file = core.get_download(id).await.unwrap().summary.destination;
    assert_eq!(std::fs::read(file).unwrap(), body);
    assert!(origin.stats().windows.authenticated() >= 1);
    let _ = core.shutdown().await;
}

/// With the intranet turned off the site is refused a sign-in and the
/// download waits for a login, not failing; adding the site to the list
/// lets it go again, and it finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_site_outside_the_policy_waits_until_the_policy_lets_it_in() {
    let dir = scratch("policy");
    let core = start(&dir.0).await;
    core.set_windows_sign_in(WindowsSignIn { intranet: false, sites: vec![] }).await.unwrap();
    let (b, body) = windows_origin(WindowsScheme::Negotiate, 256 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let id = add(&core, &dir.0, origin.file_url(), None).await;
    until(&core, id, "waiting for a login", |s| s.waiting == Some(WaitReason::Credentials)).await;
    assert!(origin.stats().header_seen("authorization").is_none(), "the Windows logon was not offered");
    let saved = core.set_windows_sign_in(WindowsSignIn { intranet: false, sites: vec!["127.0.0.1".into()] }).await.unwrap();
    assert_eq!(saved.sites, ["127.0.0.1"]);
    let s = until(&core, id, "completed", |s| s.state.is_terminal()).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(std::fs::read(&s.destination).unwrap(), body);
    let _ = core.shutdown().await;
}

/// A login given for the download is what signs in (the origin sees its
/// user); Windows refuses it, the download waits, and taking the login away
/// (the Windows logon then applies) lets it finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_given_login_signs_in_as_itself_and_can_be_replaced() {
    let dir = scratch("login");
    let core = start(&dir.0).await;
    let (b, body) = windows_origin(WindowsScheme::Ntlm, 256 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let wrong = LoginRequest { username: r"NOSUCHDOMAIN\carol".into(), password: "not-hers".into() };
    let id = add(&core, &dir.0, origin.file_url(), Some(wrong)).await;
    until(&core, id, "waiting for a login", |s| s.waiting == Some(WaitReason::Credentials)).await;
    let attempted = origin.stats().windows.attempted.lock().unwrap().clone();
    assert!(attempted.iter().any(|a| a.eq_ignore_ascii_case(r"NOSUCHDOMAIN\carol")), "{attempted:?}");
    core.set_download_login(id, None).await.unwrap();
    let s = until(&core, id, "completed", |s| s.state.is_terminal()).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(std::fs::read(&s.destination).unwrap(), body);
    // Nothing of the refused password reached the store.
    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap_or_default();
    assert!(!store.contains("not-hers"));
    let _ = core.shutdown().await;
}

/// Over HTTPS: the first request goes as any does, HTTP/2 included; the
/// origin, like IIS, will not sign in over HTTP/2, so the download signs in
/// on connections of its own that speak HTTP/1.1, with the TLS channel's
/// binding in the handshake.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn windows_sign_in_over_https_uses_http_1_1() {
    let dir = scratch("https");
    let core = start(&dir.0).await;
    let (b, body) = windows_origin(WindowsScheme::Negotiate, 1024 * 1024);
    let (origin, ca) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    // `localhost` is intranet too.
    let id = add(&core, &dir.0, origin.file_url(), None).await;
    let s = until(&core, id, "completed", |s| s.state.is_terminal()).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(std::fs::read(&s.destination).unwrap(), body);
    // Signed in, and only ever on HTTP/1.1 (the origin refuses HTTP/2).
    assert!(origin.stats().windows.authenticated() >= 1);
    let _ = core.shutdown().await;
}

#[tokio::test]
async fn the_policy_survives_a_restart_and_bad_sites_are_refused() {
    let dir = scratch("persist");
    let core = start(&dir.0).await;
    assert!(core.set_windows_sign_in(WindowsSignIn { intranet: true, sites: vec!["https://x.example".into()] }).await.is_err());
    core.set_windows_sign_in(WindowsSignIn { intranet: false, sites: vec!["*.Corp.Example".into()] }).await.unwrap();
    let _ = core.shutdown().await;
    let core = start(&dir.0).await;
    assert_eq!(core.windows_sign_in().await, WindowsSignIn { intranet: false, sites: vec!["*.corp.example".into()] });
    let _ = core.shutdown().await;
}
