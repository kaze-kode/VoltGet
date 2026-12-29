// SPDX-License-Identifier: AGPL-3.0-only
//! FTP and FTPS downloads as ordinary VoltGet jobs, against a real FTP
//! server on loopback: anonymous and logged in, plain, explicit and implicit
//! TLS, passive modes, resume with REST, a dropped connection retried, a
//! refused login not retried, and no password stored or sent in the clear.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadErrorKind, DownloadId, DownloadState, InterfaceSource, RetryPolicy,
    RetryTiming, VoltGetCore, WaitReason,
};
use voltget_core::interfaces::{DefaultRoutes, InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::ftp::{FtpBehaviour, FtpTls, TestFtp};
use voltget_testserver::Behaviour;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(981),
        ipv6_if_index: 981,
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
    let d = std::env::temp_dir().join(format!("voltget-ftp-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn start(dir: &Path) -> VoltGetCore {
    start_with(dir, |_| {}).await
}

async fn start_with(dir: &Path, tweak: impl FnOnce(&mut CoreConfig)) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.session.checkpoint_interval = Duration::from_millis(100);
    cfg.retry_timing = RetryTiming { base: Duration::from_millis(80), cap: Duration::from_millis(300), tick: Duration::from_millis(20) };
    tweak(&mut cfg);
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

async fn done(core: &VoltGetCore, id: DownloadId) -> voltget_app_api::DownloadSummary {
    until(core, id, "finish", |s| s.state.is_terminal()).await
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn body(len: usize) -> Vec<u8> {
    Behaviour::pseudo_random(len).to_vec()
}

#[tokio::test]
async fn an_anonymous_ftp_file_downloads_through_passive_mode() {
    let dir = scratch("anon");
    let data = body(700 * 1024);
    let ftp = TestFtp::start(FtpBehaviour::serving("/pub/tool.zip", data.clone())).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/pub/tool.zip", None), "")).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(s.file_name, "tool.zip");
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&data));
    assert_eq!(s.total_bytes, Some(data.len() as u64));
    assert!(ftp.stats.saw("EPSV") && ftp.stats.saw("TYPE I") && ftp.stats.saw("RETR /pub/tool.zip"));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn pasv_uses_the_control_host_whatever_address_the_server_names() {
    let dir = scratch("pasv");
    let data = body(64 * 1024);
    let mut b = FtpBehaviour::serving("/f.bin", data.clone());
    // No EPSV, and a PASV reply that names 10.9.8.7.
    b.epsv = false;
    let ftp = TestFtp::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/f.bin", None), "")).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&data));
    core.shutdown().await.unwrap();
}

/// A-08: a character of several bytes across the date's 14th byte ended the
/// task that asks the server about the file: the download waited for its
/// first answer for good.
#[tokio::test]
async fn a_malformed_date_from_the_server_does_not_stop_the_download() {
    let dir = scratch("date");
    let data = body(64 * 1024);
    let mut b = FtpBehaviour::serving("/f.bin", data.clone());
    b.modified = "2026092410150\u{e9}".into();
    let ftp = TestFtp::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/f.bin", None), "")).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&data));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_login_in_the_url_is_used_and_never_stored_or_shown() {
    let dir = scratch("login");
    let data = body(128 * 1024);
    let mut b = FtpBehaviour::serving("/private/report.pdf", data.clone());
    b.login = Some(("alice".into(), "ftp-pass-777".into()));
    let ftp = TestFtp::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let id = core
        .create_download(CreateDownloadRequest::new(ftp.url("ftp", "/private/report.pdf", Some(("alice", "ftp-pass-777"))), ""))
        .await
        .unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert!(!s.url.contains("ftp-pass-777") && !s.url.contains('@'), "shown as {}", s.url);
    core.shutdown().await.unwrap();
    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    assert!(!store.contains("ftp-pass-777"), "the password is not in the job store");
}

#[tokio::test]
async fn a_refused_login_waits_for_a_new_one_and_is_not_retried() {
    let dir = scratch("refused");
    let data = body(1024);
    let mut b = FtpBehaviour::serving("/f.bin", data.clone());
    b.login = Some(("alice".into(), "right".into()));
    let ftp = TestFtp::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/f.bin", Some(("alice", "wrong"))), "")).await.unwrap();
    let s = until(&core, id, "wait for a login", |s| s.waiting == Some(WaitReason::Credentials)).await;
    assert_eq!(s.state, DownloadState::Queued);
    let e = s.error.unwrap();
    assert_eq!(e.kind, DownloadErrorKind::AuthRequired);
    assert!(!e.retryable);
    let logins = ftp.stats.count("PASS");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(ftp.stats.count("PASS"), logins, "the wrong login is not tried again");
    core.set_download_login(id, Some(voltget_app_api::LoginRequest { username: "alice".into(), password: "right".into() })).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&data));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_and_implicit_tls_protect_the_login_and_the_data() {
    for (scheme, tls) in [("ftpes", FtpTls::Explicit), ("ftps", FtpTls::Implicit)] {
        let dir = scratch("tls");
        let data = body(300 * 1024);
        let mut b = FtpBehaviour::serving("/secure.iso", data.clone());
        b.tls = tls;
        b.login = Some(("bob".into(), "tls-secret".into()));
        let ftp = TestFtp::start(b).await.unwrap();
        voltget_core::net::tls::test_roots::add_der(ftp.cert_der());
        let core = start(&dir.0).await;
        let id = core.create_download(CreateDownloadRequest::new(ftp.url(scheme, "/secure.iso", Some(("bob", "tls-secret"))), "")).await.unwrap();
        let s = done(&core, id).await;
        assert_eq!(s.state, DownloadState::Completed, "{scheme}: {:?}", s.error);
        assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&data));
        assert!(!ftp.stats.password_in_clear.load(Ordering::Relaxed), "{scheme}: the password crossed in the clear");
        assert!(ftp.stats.data_tls.load(Ordering::Relaxed), "{scheme}: the data was not protected");
        core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn explicit_tls_that_the_server_refuses_never_falls_back_to_a_clear_password() {
    let dir = scratch("notls");
    let mut b = FtpBehaviour::serving("/f.bin", body(1024));
    b.login = Some(("bob".into(), "never-in-clear".into()));
    let ftp = TestFtp::start(b).await.unwrap();
    let core = start(&dir.0).await;
    core.set_retry_policy(RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftpes", "/f.bin", Some(("bob", "never-in-clear"))), "")).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Failed);
    assert!(!ftp.stats.saw("PASS") && !ftp.stats.saw("USER"), "no login was attempted without TLS");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_paused_ftp_download_resumes_with_rest_from_where_it_was() {
    let dir = scratch("resume");
    let data = body(2 * 1024 * 1024);
    let mut b = FtpBehaviour::serving("/big.bin", data.clone());
    b.throttle_bps = Some(512 * 1024);
    let ftp = TestFtp::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/big.bin", None), "")).await.unwrap();
    until(&core, id, "make progress", |s| s.downloaded_bytes > 300 * 1024).await;
    let dest = PathBuf::from(core.get_download(id).await.unwrap().summary.destination);
    assert!(!dest.exists() && core.partial_file(id).await.unwrap().exists(), "unfinished data is in its part file");
    core.pause(id).await.unwrap();
    until(&core, id, "pause", |s| s.state == DownloadState::Paused).await;
    ftp.set(|b| b.throttle_bps = None);
    core.resume(id).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&data));
    let rests = ftp.stats.rest_offsets.lock().unwrap().clone();
    assert!(rests.iter().any(|r| *r > 200 * 1024), "resumed with REST: {rests:?}");
    assert!(ftp.stats.bytes_sent.load(Ordering::Relaxed) < data.len() as u64 * 2, "not downloaded twice over");
    core.shutdown().await.unwrap();
}

/// A-01: an FTP download keeps the adapter it was started on, so under a VPN
/// that connected since it still left by the network card. From a server that
/// resumes it is stopped and goes on through the VPN; from one that cannot,
/// it would start over, and is left to finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ftp_download_goes_on_through_a_vpn_that_connects_if_it_can_resume() {
    const VPN: u32 = 982;
    for resumes in [true, false] {
        let dir = scratch(if resumes { "vpn-rest" } else { "vpn-no-rest" });
        let data = body(1024 * 1024);
        let mut b = FtpBehaviour::serving("/big.bin", data.clone());
        b.throttle_bps = Some(256 * 1024);
        b.rest = resumes;
        let ftp = TestFtp::start(b).await.unwrap();
        let route = Arc::new(AtomicU32::new(981));
        let asked = route.clone();
        let core = start_with(&dir.0, |cfg| {
            let vpn = NetInterface { id: InterfaceId::new(VPN), ipv6_if_index: VPN, name: "WireGuard".into(), kind: InterfaceKind::Vpn, has_gateway: false, ..adapter() };
            cfg.interfaces = InterfaceSource::Fixed(vec![adapter(), vpn]);
            cfg.route_probe = Some(Arc::new(move || DefaultRoutes { v4: Some(asked.load(Ordering::SeqCst)), v6: None }));
        })
        .await;
        let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/big.bin", None), "")).await.unwrap();
        until(&core, id, "make progress", |s| s.downloaded_bytes > 300 * 1024).await;
        route.store(VPN, Ordering::SeqCst);
        let s = done(&core, id).await;
        assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
        assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&data));
        let over: Vec<u32> = core.get_download(id).await.unwrap().per_interface.iter().map(|i| i.interface_id).collect();
        let rests = ftp.stats.rest_offsets.lock().unwrap().clone();
        if resumes {
            assert!(over.contains(&VPN), "it did not go on through the VPN: {over:?}");
            assert!(rests.iter().any(|r| *r > 200 * 1024), "resumed with REST: {rests:?}");
        } else {
            assert!(!over.contains(&VPN), "it was started over: {over:?} {rests:?}");
            assert_eq!(ftp.stats.count("RETR"), 1, "what it had was fetched again");
        }
        core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_dropped_data_connection_is_retried_and_resumed() {
    for rest in [true, false] {
        let dir = scratch("drop");
        let data = body(1024 * 1024);
        let mut b = FtpBehaviour::serving("/flaky.bin", data.clone());
        b.drop_first_after = Some(400 * 1024);
        b.rest = rest;
        let ftp = TestFtp::start(b).await.unwrap();
        let core = start(&dir.0).await;
        let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/flaky.bin", None), "")).await.unwrap();
        let s = done(&core, id).await;
        assert_eq!(s.state, DownloadState::Completed, "rest={rest}: {:?}", s.error);
        assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&data), "rest={rest}");
        let rests = ftp.stats.rest_offsets.lock().unwrap().clone();
        if rest {
            assert!(rests.iter().any(|r| *r > 0), "resumed where it was cut: {rests:?}");
        } else {
            assert!(rests.is_empty(), "no REST was answered, so it started over");
        }
        core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_missing_file_fails_without_being_retried() {
    let dir = scratch("missing");
    let ftp = TestFtp::start(FtpBehaviour::serving("/there.bin", body(10))).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/not-there.bin", None), "")).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Failed);
    assert!(!s.error.unwrap().retryable);
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_saved_site_login_is_used_for_an_ftp_server() {
    let dir = scratch("site");
    let data = body(32 * 1024);
    let mut b = FtpBehaviour::serving("/f.bin", data.clone());
    b.login = Some(("carol".into(), "saved-pw".into()));
    let ftp = TestFtp::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let url = ftp.url("ftp", "/f.bin", None);
    core.set_site_login(&url, "carol", "saved-pw").await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(url, "")).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert!(ftp.stats.saw("USER carol"));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn with_a_socks5_proxy_both_ftp_connections_go_through_it() {
    use voltget_testserver::{TestProxy, TestProxyKind};
    let dir = scratch("socks");
    let data = body(256 * 1024);
    let ftp = TestFtp::start(FtpBehaviour::serving("/via/proxy.bin", data.clone())).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let core = start(&dir.0).await;
    core.set_proxy(Some(voltget_app_api::ProxyInput {
        kind: voltget_app_api::ProxyKind::Socks5,
        host: "127.0.0.1".into(),
        port: proxy.port(),
        username: None,
        password: None,
        windows_sign_in: false,
        plain_http_via_get: false,
    }))
    .await
    .unwrap();
    let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/via/proxy.bin", None), "")).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&data));
    // The control connection and the passive data connection were both
    // tunnelled: nothing reached the server around the proxy.
    assert!(proxy.stats.tunnels.load(Ordering::Relaxed) >= 2, "control and data through the proxy");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn with_a_proxy_that_is_down_ftp_does_not_go_around_it() {
    let dir = scratch("socks-down");
    let data = body(64 * 1024);
    let ftp = TestFtp::start(FtpBehaviour::serving("/x.bin", data)).await.unwrap();
    let core = start(&dir.0).await;
    core.set_retry_policy(voltget_app_api::RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    // A port nothing listens on.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    core.set_proxy(Some(voltget_app_api::ProxyInput {
        kind: voltget_app_api::ProxyKind::Socks5,
        host: "127.0.0.1".into(),
        port: dead,
        username: None,
        password: None,
        windows_sign_in: false,
        plain_http_via_get: false,
    }))
    .await
    .unwrap();
    let id = core.create_download(CreateDownloadRequest::new(ftp.url("ftp", "/x.bin", None), "")).await.unwrap();
    let s = done(&core, id).await;
    assert_eq!(s.state, DownloadState::Failed);
    assert!(!ftp.stats.saw("USER"), "the server was reached around the proxy");
    core.shutdown().await.unwrap();
}
