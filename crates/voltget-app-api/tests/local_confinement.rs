// SPDX-License-Identifier: AGPL-3.0-only
//! A URL the user typed may point at this computer; what it leads to may not.
//!
//! A public server that redirects to `127.0.0.1`, or a landing page whose
//! candidate link is a loopback address, would otherwise use VoltGet to send
//! requests to services bound to this machine. Browser links and provider
//! answers were already confined; a typed URL was not (MASTER PROMPT 2
//! resolver review). Now a typed URL whose own host is not this computer is
//! confined the same way, and one aimed here still works.
//!
//! "Not this computer" is played by this machine's private LAN address: it is
//! not loopback, so it is judged like any other host, and private LAN
//! addresses stay reachable by design. The Core reaches it through an HTTP
//! proxy on that address, which resolves and connects for it: a socket bound
//! to the LAN address cannot reach loopback, and one bound to loopback cannot
//! reach the LAN address, so without the proxy a refusal could be the
//! route's rather than the policy's. Through it, the loopback service is
//! reachable unless VoltGet refuses to ask for it.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use voltget_app_api::{dto::{ProxyInput, ProxyKind}, CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, ErrorCode, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, Route, TestOrigin, TestProxy, TestProxyKind};

/// The adapter `ip` belongs to. A loopback address gets a synthetic one; this
/// machine's LAN address gets its real adapter's interface indexes, since
/// Windows pins a connection only to an adapter it has, and one it will not
/// pin is not made (NET-D3b).
fn adapter(ip: IpAddr) -> NetInterface {
    let (index, v6_index) = (!ip.is_loopback())
        .then(|| voltget_core::interfaces::enumerate().ok())
        .flatten()
        .and_then(|all| all.into_iter().find(|i| i.ipv4.iter().any(|a| IpAddr::V4(*a) == ip)))
        .map(|real| (real.id.if_index, real.ipv6_if_index))
        .unwrap_or((983, 983));
    NetInterface {
        id: InterfaceId::new(index),
        ipv6_if_index: v6_index,
        name: "Ethernet".into(),
        description: "test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: match ip {
            IpAddr::V4(v4) => vec![v4],
            IpAddr::V6(_) => vec![],
        },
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
    let d = std::env::temp_dir().join(format!("voltget-confine-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Dir(d)
}

async fn start(dir: &Path, ip: IpAddr) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter(ip)]);
    cfg.network_probe = Some(std::sync::Arc::new(|| true));
    VoltGetCore::start(cfg).await.unwrap()
}

/// A Core on `ip` whose traffic goes through an HTTP proxy listening there.
async fn start_proxied(dir: &Path, ip: IpAddr) -> (VoltGetCore, TestProxy) {
    let proxy = TestProxy::start_on(ip, TestProxyKind::Http, None).await.unwrap();
    let core = start(dir, ip).await;
    core.set_proxy(Some(ProxyInput { kind: ProxyKind::Http, host: ip.to_string(), port: proxy.addr.port(), username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    (core, proxy)
}

/// This machine's private LAN address, if it has one (no packet is sent).
fn lan_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if v4.is_private() => Some(IpAddr::V4(v4)),
        _ => None,
    }
}

async fn until_done(core: &VoltGetCore, id: DownloadId, within: Duration) -> DownloadState {
    let deadline = Instant::now() + within;
    loop {
        let s = core.get_download(id).await.unwrap().summary.state;
        if s.is_terminal() || Instant::now() > deadline {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The local service a redirect or a link tries to reach.
async fn local_service() -> TestOrigin {
    TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap()
}

/// A mirror added to a typed download is judged (probed and, at the same
/// size, sampled) under the download's confinement: one that redirects into
/// this computer is never followed there (O-NET-D1).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_typed_downloads_mirror_that_redirects_into_this_computer_is_never_contacted() {
    let ip = lan_ip().expect("this test needs a private LAN address");
    let dir = scratch("mirror-redirect");
    let local = local_service().await;
    let body = Behaviour::pseudo_random(256 * 1024);
    let public = TestOrigin::start_on(std::net::SocketAddr::new(ip, 0), Behaviour::serving(body.clone())).await.unwrap();
    let mut m = Behaviour::serving(body);
    m.routes.push(Route::redirect("/mirror.bin", local.file_url()));
    let mirror = TestOrigin::start_on(std::net::SocketAddr::new(ip, 0), m).await.unwrap();
    // Through the proxy, so only the policy can keep the redirect from
    // loopback (see the module note).
    let (core, _proxy) = start_proxied(&dir.0, ip).await;
    let mut req = CreateDownloadRequest::new(public.file_url(), "");
    req.start_immediately = false;
    let id = core.create_download(req).await.unwrap();
    core.add_source(id, &mirror.url("/mirror.bin")).await.unwrap();
    let _ = core.check_sources(id).await;
    assert!(mirror.stats().total_requests.load(Ordering::Relaxed) > 0, "the mirror was never judged");
    assert_eq!(local.stats().total_requests.load(Ordering::Relaxed), 0, "the mirror's redirect reached this computer");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_typed_url_that_redirects_into_this_computer_is_refused() {
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: no private LAN address on this machine");
        return;
    };
    let dir = scratch("redirect");
    let local = local_service().await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
    b.routes.push(Route::redirect("/go.bin", local.file_url()));
    let public = TestOrigin::start_on(std::net::SocketAddr::new(ip, 0), b).await.unwrap();
    let (core, _proxy) = start_proxied(&dir.0, ip).await;
    let id = core.create_download(CreateDownloadRequest::new(public.url("/go.bin"), "")).await.unwrap();
    assert_eq!(until_done(&core, id, Duration::from_secs(30)).await, DownloadState::Failed);
    let err = core.get_download(id).await.unwrap().summary.error.unwrap();
    assert_eq!(err.code, ErrorCode::BlockedDestination, "{}", err.message);
    assert_eq!(local.stats().total_requests.load(Ordering::Relaxed), 0, "the local service was reached");
    core.shutdown().await.unwrap();
}

/// A stream probed before it is downloaded is confined as its download
/// would be: a typed address elsewhere cannot redirect it here (MP3 Phase
/// J request 1, `VoltGetCore::probe_stream`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_probed_stream_that_redirects_into_this_computer_is_refused() {
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: no private LAN address on this machine");
        return;
    };
    let dir = scratch("probe-redirect");
    let local = local_service().await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
    b.routes.push(Route::redirect("/live.m3u8", local.file_url()));
    let public = TestOrigin::start_on(std::net::SocketAddr::new(ip, 0), b).await.unwrap();
    let (core, _proxy) = start_proxied(&dir.0, ip).await;
    let mut req = CreateDownloadRequest::new(public.url("/live.m3u8"), "");
    req.media = Some(voltget_app_api::MediaRequest::new(voltget_app_api::MediaKind::Stream, voltget_app_api::MediaQuality::Best));
    assert!(core.probe_stream(&req).await.is_err());
    assert_eq!(local.stats().total_requests.load(Ordering::Relaxed), 0, "the local service was reached");
    assert!(core.list_downloads().await.is_empty());
    core.shutdown().await.unwrap();
}

/// The Add dialog's probe of a typed address is confined as the download it
/// may become (`probe_url_in`): a server elsewhere cannot redirect it here.
/// It was left unconfined, which also kept the download from riding its
/// connection (W2 GUI-016 PB-8).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_add_dialogs_probe_of_a_typed_url_that_redirects_into_this_computer_is_refused() {
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: no private LAN address on this machine");
        return;
    };
    let dir = scratch("dialog-probe-redirect");
    let local = local_service().await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
    b.routes.push(Route::redirect("/go.bin", local.file_url()));
    let public = TestOrigin::start_on(std::net::SocketAddr::new(ip, 0), b).await.unwrap();
    let (core, _proxy) = start_proxied(&dir.0, ip).await;
    assert!(core.probe_url(&public.url("/go.bin")).await.is_err(), "the probe followed the redirect into this computer");
    assert_eq!(local.stats().total_requests.load(Ordering::Relaxed), 0, "the local service was reached");
    assert!(public.stats().total_requests.load(Ordering::Relaxed) > 0, "the address itself was never asked");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_landing_page_cannot_point_a_typed_download_into_this_computer() {
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: no private LAN address on this machine");
        return;
    };
    let dir = scratch("page");
    let local = local_service().await;
    let page = format!(
        "<html><body><a download=\"report.bin\" href=\"{}\">Download report.bin</a></body></html>",
        local.url("/report.bin")
    );
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
    b.routes.push(Route::new("/files/report.bin", "text/html; charset=utf-8", page));
    let public = TestOrigin::start_on(std::net::SocketAddr::new(ip, 0), b).await.unwrap();
    let (core, _proxy) = start_proxied(&dir.0, ip).await;
    let id = core.create_download(CreateDownloadRequest::new(public.url("/files/report.bin"), "")).await.unwrap();
    assert_eq!(until_done(&core, id, Duration::from_secs(30)).await, DownloadState::Failed);
    assert_eq!(local.stats().total_requests.load(Ordering::Relaxed), 0, "a page's link reached the local service");
    let d = core.get_download(id).await.unwrap();
    assert!(
        !Path::new(&d.summary.destination).is_file(),
        "nothing may be published for a refused link"
    );
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_typed_url_aimed_at_this_computer_still_downloads() {
    let dir = scratch("own");
    let local = local_service().await;
    let core = start(&dir.0, "127.0.0.1".parse().unwrap()).await;
    let id = core.create_download(CreateDownloadRequest::new(local.file_url(), "")).await.unwrap();
    assert_eq!(until_done(&core, id, Duration::from_secs(30)).await, DownloadState::Completed);
    core.shutdown().await.unwrap();
}

/// Audit run 3, F7 (and run 5): a link Add Download read from the clipboard
/// or a dropped file (a web page can set the clipboard), and a browser's link
/// that came with none of the browser's headers, are probed as a page's
/// link: never on this computer, by address or by name. Typed, the same
/// link still is (`a_typed_url_aimed_at_this_computer_still_downloads`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pasted_or_browser_link_aimed_at_this_computer_is_not_probed_there() {
    use voltget_app_api::{DownloadSource, DownloadSourceKind, ProbeContext};
    let dir = scratch("pasted-probe");
    let local = local_service().await;
    let core = start(&dir.0, "127.0.0.1".parse().unwrap()).await;
    let named = local.file_url().replace("127.0.0.1", "localhost");
    for kind in [DownloadSourceKind::Clipboard, DownloadSourceKind::BrowserAdd] {
        let from = Some(DownloadSource { kind, browser: None, private: false });
        for url in [local.file_url(), named.clone()] {
            assert!(core.probe_url_from(&url, &ProbeContext::default(), from.clone()).await.is_err(), "{kind:?}: {url} was probed");
        }
    }
    assert_eq!(local.stats().total_requests.load(Ordering::Relaxed), 0, "the local service was reached");
    // The same address typed is the user's: probed.
    assert!(core.probe_url_from(&local.file_url(), &ProbeContext::default(), None).await.is_ok());
    core.shutdown().await.unwrap();
}

/// Round 93: Add Download now probes (and, by default, pre-downloads) a link
/// the browser sent on its own. A page's link whose host *name* leads to this
/// computer (the bridge refuses only literal loopback addresses) is never
/// probed there; the same name typed by the person still is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pages_link_named_to_this_computer_is_not_probed_there() {
    let dir = scratch("page-probe-name");
    let local = local_service().await;
    let core = start(&dir.0, "127.0.0.1".parse().unwrap()).await;
    let named = local.file_url().replace("127.0.0.1", "localhost");
    let page = voltget_app_api::ProbeContext { referrer: Some("https://site.example/page".into()), cookie: None, user_agent: Some("Mozilla/5.0".into()) };
    assert!(core.probe_url_in(&named, &page).await.is_err(), "a page's link reached this computer by name");
    assert_eq!(local.stats().total_requests.load(Ordering::Relaxed), 0, "the local service was reached");
    core.shutdown().await.unwrap();
}
