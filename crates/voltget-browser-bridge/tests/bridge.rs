// SPDX-License-Identifier: AGPL-3.0-only
//! The bridge service and server, driven with real protocol messages against
//! a real Core and a real origin.
//!
//! Browser handoffs refuse loopback URLs, so the origin binds to one of this
//! machine's own non-loopback addresses. A machine with none skips these
//! tests with a visible message rather than passing silently.

use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, DownloadId, DownloadState, InterfaceSource, VoltGetCore};
use voltget_browser::frame::{read_frame, write_frame};
use voltget_browser::origin::{Allowlist, CallerOrigin, CHROMIUM_EXTENSION_ID, FIREFOX_EXTENSION_ID};
use voltget_browser::protocol::*;
use voltget_browser::validate::BrowserCookie;
use voltget_browser_bridge::{BridgeEvent, BridgePolicy, BridgeService, InsecureDecision};
use voltget_core::interfaces::NetInterface;
use voltget_testserver::{Behaviour, TestOrigin};

const INSTALL: &str = "0f1e2d3c-4b5a-4968-8778-695a4b3c2d1e";

fn chrome() -> CallerOrigin {
    CallerOrigin::Chromium(CHROMIUM_EXTENSION_ID.into())
}

/// A usable adapter with a non-loopback IPv4 address.
/// An adapter the Core would use by default: a VPN or virtual adapter that
/// happens to be up is not one, so a machine with a VPN running still tests
/// over its LAN.
fn lan_adapter() -> Option<NetInterface> {
    voltget_core::interfaces::enumerate()
        .ok()?
        .into_iter()
        .find(|i| i.eligible_by_default() && i.primary_ipv4().is_some_and(|a| !a.is_loopback() && !a.is_link_local()))
}

struct Setup {
    service: Arc<BridgeService>,
    core: Arc<VoltGetCore>,
    adapter: NetInterface,
    dir: std::path::PathBuf,
}

impl Drop for Setup {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

/// Every test origin is plain HTTP on the LAN address. Tests about other
/// behaviour trust that host, as a user would have after the first prompt;
/// the plain-HTTP prompt itself is tested with [`setup_untrusted`].
async fn setup() -> Option<Setup> {
    let s = setup_untrusted().await?;
    s.service.trust_http_site(&s.adapter.primary_ipv4().unwrap().to_string()).unwrap();
    Some(s)
}

async fn setup_untrusted() -> Option<Setup> {
    let Some(adapter) = lan_adapter() else {
        eprintln!("skipping: no non-loopback IPv4 adapter to serve a handoff origin from");
        return None;
    };
    // A counter, not only the clock: the Windows clock ticks in 100 ns steps,
    // and two tests starting together must never share a state directory.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "voltget-bridge-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter.clone()]);
    tokio::fs::create_dir_all(dir.join("downloads")).await.unwrap();
    let core = Arc::new(VoltGetCore::start(cfg).await.unwrap());
    let service = Arc::new(BridgeService::new(core.clone(), &dir.join("state"), "3.0.0-test").unwrap());
    Some(Setup { service, core, adapter, dir })
}

async fn origin_on(adapter: &NetInterface, b: Behaviour) -> TestOrigin {
    let ip = adapter.primary_ipv4().unwrap();
    TestOrigin::start_on(format!("{ip}:0").parse().unwrap(), b).await.unwrap()
}

fn client() -> ClientInfo {
    client_for(INSTALL)
}

fn client_for(install_id: &str) -> ClientInfo {
    ClientInfo {
        browser: BrowserKind::Brave,
        browser_version: "153.1.95".into(),
        extension_version: "3.0.0".into(),
        install_id: install_id.into(),
    }
}

fn env(id: &str, auth: Option<Auth>, body: Request) -> RequestEnvelope {
    RequestEnvelope {
        v: 1,
        id: id.into(),
        auth,
        launch: false,
        body,
    }
}

async fn pair(service: &BridgeService, origin: &CallerOrigin) -> Auth {
    pair_install(service, origin, INSTALL).await
}

async fn pair_install(service: &BridgeService, origin: &CallerOrigin, install_id: &str) -> Auth {
    let r = service
        .handle(origin, env("p1", None, Request::PairRequest(PairRequest { client: client_for(install_id) })))
        .await;
    let Response::PairPending(p) = r.body else { panic!("{:?}", r.body) };
    // The UI sees the same code the popup shows.
    let pending = service.pending_pairings();
    assert!(pending.iter().any(|x| x.pairing_id == p.pairing_id && x.code == p.code));
    assert!(service.resolve_pairing(&p.pairing_id, true));
    let r = service
        .handle(
            origin,
            env(
                "p2",
                None,
                Request::PairPoll(PairPoll {
                    install_id: install_id.into(),
                    pairing_id: p.pairing_id,
                }),
            ),
        )
        .await;
    let Response::Paired(Paired { token }) = r.body else { panic!("{:?}", r.body) };
    Auth {
        install_id: install_id.into(),
        token,
    }
}

fn handoff(url: String, id: &str) -> Handoff {
    Handoff {
        handoff_id: id.into(),
        url,
        referrer: None,
        file_name: Some("handed.bin".into()),
        mime: None,
        total_bytes: None,
        private: false,
        cookies: vec![],
        user_agent: None,
        observed: None,
    }
}

async fn wait_done(core: &VoltGetCore, id: DownloadId) -> DownloadState {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let d = core.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            return d.summary.state;
        }
        assert!(Instant::now() < deadline, "download stuck in {:?}", d.summary.state);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn nothing_but_bootstrap_works_before_pairing() {
    let Some(s) = setup().await else { return };
    let hello = s
        .service
        .handle(&chrome(), env("h", None, Request::Hello(Hello { client: client() })))
        .await;
    assert!(matches!(hello.body, Response::HelloOk(ref h) if !h.paired && h.protocol == 1));

    for body in [
        Request::Status,
        Request::Unpair,
        Request::from(handoff("https://example.com/a.bin".into(), "11111111-1111-4111-8111-111111111111")),
    ] {
        let r = s.service.handle(&chrome(), env("x", None, body)).await;
        assert_eq!(r.body, Response::Unauthorized);
    }
    // A made-up token fails the same way, and nothing was created.
    let fake = Auth {
        install_id: INSTALL.into(),
        token: "a".repeat(64),
    };
    let r = s.service.handle(&chrome(), env("x", Some(fake), Request::Status)).await;
    assert_eq!(r.body, Response::Unauthorized);
    assert!(s.core.list_downloads().await.is_empty());
}

#[tokio::test]
async fn a_paired_token_only_works_for_the_origin_that_paired() {
    let Some(s) = setup().await else { return };
    let auth = pair(&s.service, &chrome()).await;
    let ok = s.service.handle(&chrome(), env("s", Some(auth.clone()), Request::Status)).await;
    assert!(matches!(ok.body, Response::Status(_)));
    let hello = s
        .service
        .handle(&chrome(), env("h", Some(auth.clone()), Request::Hello(Hello { client: client() })))
        .await;
    assert!(matches!(hello.body, Response::HelloOk(ref h) if h.paired));

    let firefox = CallerOrigin::Firefox(FIREFOX_EXTENSION_ID.into());
    let r = s.service.handle(&firefox, env("s", Some(auth.clone()), Request::Status)).await;
    assert_eq!(r.body, Response::Unauthorized, "a token copied to another extension must not work");

    // Unpairing from the extension revokes it.
    let r = s.service.handle(&chrome(), env("u", Some(auth.clone()), Request::Unpair)).await;
    assert_eq!(r.body, Response::Unpaired);
    let r = s.service.handle(&chrome(), env("s", Some(auth), Request::Status)).await;
    assert_eq!(r.body, Response::Unauthorized);
}

#[tokio::test]
async fn a_handoff_is_durable_idempotent_and_downloads_with_its_cookie() {
    let Some(s) = setup().await else { return };
    let body = Behaviour::pseudo_random(256 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.require_cookie = Some("sid=browser-session".into());
    let origin = origin_on(&s.adapter, b).await;
    let auth = pair(&s.service, &chrome()).await;
    let host = s.adapter.primary_ipv4().unwrap().to_string();

    let hid = "22222222-3333-4444-8555-666666666666";
    let mut h = handoff(origin.file_url(), hid);
    h.cookies = vec![BrowserCookie {
        name: "sid".into(),
        value: "browser-session".into(),
        domain: host,
        path: "/".into(),
        secure: false,
        host_only: true, partition: None,
    }];

    let first = s
        .service
        .handle(&chrome(), env("h1", Some(auth.clone()), Request::from(h.clone())))
        .await;
    let Response::HandoffAccepted(a) = first.body else { panic!("{:?}", first.body) };
    assert!(!a.duplicate);

    // The acceptance is already on disk: the job store names it.
    let store = std::fs::read_to_string(
        std::path::Path::new(&s.core.get_download(DownloadId(a.download_id)).await.unwrap().summary.destination)
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("state/voltget-jobs.json"),
    )
    .unwrap();
    assert!(store.contains(hid), "the handoff id must be persisted with the job");
    assert!(!store.contains("browser-session"), "the cookie must not be on disk in plaintext");

    // A retry after a crash gets the same download, not a second one.
    let again = s
        .service
        .handle(&chrome(), env("h2", Some(auth.clone()), Request::from(h)))
        .await;
    assert!(matches!(again.body, Response::HandoffAccepted(ref r) if r.duplicate && r.download_id == a.download_id));
    assert_eq!(s.core.list_downloads().await.len(), 1);

    let status = s
        .service
        .handle(&chrome(), env("st", Some(auth), Request::HandoffStatus(HandoffRef { handoff_id: hid.into() })))
        .await;
    assert!(matches!(status.body, Response::HandoffState(ref st) if st.download_id == Some(a.download_id)));

    let id = DownloadId(a.download_id);
    assert_eq!(wait_done(&s.core, id).await, DownloadState::Completed);
    let d = s.core.get_download(id).await.unwrap();
    assert_eq!(std::fs::read(d.summary.destination).unwrap(), body.as_ref());
}

/// The browser's User-Agent reaches the site; what the extension may do is
/// recorded for the settings; a browser the user turned off keeps its
/// download.
#[tokio::test]
async fn browser_context_permissions_and_refused_browsers() {
    let Some(s) = setup().await else { return };
    const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/153.0.0.0 Safari/537.36";
    let body = Behaviour::pseudo_random(64 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.require_user_agent = Some(UA.into());
    let origin = origin_on(&s.adapter, b).await;
    let auth = pair(&s.service, &chrome()).await;

    let hello = s
        .service
        .handle(&chrome(), env("h0", Some(auth.clone()), Request::Hello(Hello { client: client() })))
        .await;
    let Response::HelloOk(ok) = hello.body else { panic!("{:?}", hello.body) };
    assert!(ok.features.iter().any(|f| f == "user_agent"));

    let mut h = handoff(origin.file_url(), "33333333-3333-4444-8555-666666666666");
    h.user_agent = Some(UA.into());
    let r = s.service.handle(&chrome(), env("h1", Some(auth.clone()), Request::from(h))).await;
    let Response::HandoffAccepted(a) = r.body else { panic!("{:?}", r.body) };
    assert_eq!(wait_done(&s.core, DownloadId(a.download_id)).await, DownloadState::Completed, "the origin saw the browser's User-Agent");

    let state = ClientState { incognito_allowed: Some(false), host_access: Some(true), file_urls_allowed: None };
    let mut events = s.service.subscribe();
    let r = s.service.handle(&chrome(), env("c1", Some(auth.clone()), Request::ClientState(state))).await;
    assert!(matches!(r.body, Response::ClientStateOk), "{:?}", r.body);
    assert!(matches!(events.try_recv(), Ok(BridgeEvent::ClientsChanged)));
    assert_eq!(s.service.clients()[0].state, Some(state));
    // The same report again changes nothing and says nothing.
    s.service.handle(&chrome(), env("c2", Some(auth.clone()), Request::ClientState(state))).await;
    assert!(events.try_recv().is_err());
    // Without a token it is refused like any other request.
    let r = s.service.handle(&chrome(), env("c3", None, Request::ClientState(state))).await;
    assert!(matches!(r.body, Response::Unauthorized));

    // Turned off for Brave (the paired client): the browser keeps it.
    s.service
        .set_policy(BridgePolicy { refused_browsers: vec![BrowserKind::Brave], ..BridgePolicy::default() })
        .unwrap();
    let r = s
        .service
        .handle(&chrome(), env("h2", Some(auth), Request::from(handoff(origin.file_url(), "44444444-3333-4444-8555-666666666666"))))
        .await;
    assert!(matches!(r.body, Response::HandoffRejected(ref x) if x.reason == RejectReason::BrowserNotAccepted), "{:?}", r.body);
    assert_eq!(s.core.list_downloads().await.len(), 1, "nothing created for the refused one");
}

#[tokio::test]
async fn hostile_handoffs_are_refused_and_leave_nothing_behind() {
    let Some(s) = setup().await else { return };
    let auth = pair(&s.service, &chrome()).await;

    let loopback = handoff("http://127.0.0.1:9222/json/version".into(), "33333333-3333-4333-8333-333333333333");
    let r = s.service.handle(&chrome(), env("a", Some(auth.clone()), Request::from(loopback))).await;
    assert!(matches!(r.body, Response::HandoffRejected(ref x) if x.reason == RejectReason::BlockedAddress));

    let mut foreign_cookie = handoff("https://files.example.com/a.bin".into(), "44444444-4444-4444-8444-444444444444");
    foreign_cookie.cookies = vec![BrowserCookie {
        name: "bank".into(),
        value: "s3cr3t".into(),
        domain: "bank.example".into(),
        path: "/".into(),
        secure: true,
        host_only: true, partition: None,
    }];
    let r = s.service.handle(&chrome(), env("b", Some(auth.clone()), Request::from(foreign_cookie))).await;
    assert!(matches!(r.body, Response::HandoffRejected(ref x) if x.reason == RejectReason::InvalidRequest && !x.message.contains("s3cr3t")));

    s.service.set_policy(BridgePolicy { allow_private: false, ..BridgePolicy::default() }).unwrap();
    let mut private = handoff("https://files.example.com/p.bin".into(), "55555555-5555-4555-8555-555555555555");
    private.private = true;
    let r = s.service.handle(&chrome(), env("c", Some(auth), Request::from(private))).await;
    assert!(matches!(r.body, Response::HandoffRejected(ref x) if x.reason == RejectReason::PrivateNotAllowed));

    assert!(s.core.list_downloads().await.is_empty());

    // The choice outlives a restart: a new service over the same state still
    // refuses private windows, rather than quietly going back to allowing them.
    let again = BridgeService::new(s.core.clone(), &s.dir.join("state"), "3.0.0-test").unwrap();
    assert!(!again.policy().allow_private, "the private-window policy was not kept");
    again.set_policy(BridgePolicy { allow_private: true, ..BridgePolicy::default() }).unwrap();
    let third = BridgeService::new(s.core.clone(), &s.dir.join("state"), "3.0.0-test").unwrap();
    assert!(third.policy().allow_private);
}

#[tokio::test]
async fn a_plain_http_handoff_waits_for_the_user_and_trusting_the_site_stops_asking() {
    let Some(s) = setup_untrusted().await else { return };
    let body = Behaviour::pseudo_random(256 * 1024);
    let origin = origin_on(&s.adapter, Behaviour::serving(body.clone())).await;
    let auth = pair(&s.service, &chrome()).await;
    let mut events = s.service.subscribe();

    let url = format!("{}?token=secret-query-value", origin.file_url());
    let r = s
        .service
        .handle(&chrome(), env("h1", Some(auth.clone()), Request::from(handoff(url, "a1a1a1a1-0000-4000-8000-000000000001"))))
        .await;
    // Accepted — durable, so the browser can let go of its copy — but held.
    let Response::HandoffAccepted(a) = r.body else { panic!("{:?}", r.body) };
    let id = DownloadId(a.download_id);
    let held = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let BridgeEvent::InsecureDownloadHeld(h) = events.recv().await.unwrap() {
                break h;
            }
        }
    })
    .await
    .expect("VoltGet announces the held download to its window");
    assert_eq!(held.download_id, a.download_id);
    assert_eq!(held.host, s.adapter.primary_ipv4().unwrap().to_string());
    let shown = serde_json::to_string(&held).unwrap();
    assert!(!shown.contains("secret-query-value") && !shown.contains("/file"), "the prompt shows the host only: {shown}");

    tokio::time::sleep(Duration::from_millis(500)).await;
    let d = s.core.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Queued);
    assert_eq!(d.summary.hold, Some(voltget_app_api::DownloadHold::InsecureConnection));
    assert_eq!(origin.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0, "nothing is fetched before the user decides");
    assert!(matches!(s.core.start_download(id).await, Err(voltget_app_api::CoreApiError::AwaitingConfirmation(_))));
    assert_eq!(s.service.held_downloads().await.len(), 1);

    // "Download anyway", don't ask again for this site.
    s.service
        .decide_insecure(a.download_id, InsecureDecision::Download { trust_site: true })
        .await
        .unwrap();
    assert_eq!(wait_done(&s.core, id).await, DownloadState::Completed);
    assert!(s.service.held_downloads().await.is_empty());
    assert!(s.service.decide_insecure(a.download_id, InsecureDecision::Cancel).await.is_err(), "a decision applies once");

    // The next plain-HTTP download from that site starts straight away.
    let r = s
        .service
        .handle(&chrome(), env("h2", Some(auth), Request::from(handoff(origin.file_url(), "a1a1a1a1-0000-4000-8000-000000000002"))))
        .await;
    let Response::HandoffAccepted(b) = r.body else { panic!("{:?}", r.body) };
    assert_eq!(wait_done(&s.core, DownloadId(b.download_id)).await, DownloadState::Completed);
    assert_eq!(s.service.trusted_http_sites(), vec![s.adapter.primary_ipv4().unwrap().to_string()]);
}

#[tokio::test]
async fn cancelling_a_plain_http_download_removes_it_and_a_hold_survives_a_restart() {
    let Some(s) = setup_untrusted().await else { return };
    let origin = origin_on(&s.adapter, Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await;
    let auth = pair(&s.service, &chrome()).await;
    let mut ids = Vec::new();
    for (i, hid) in ["b2b2b2b2-0000-4000-8000-000000000001", "b2b2b2b2-0000-4000-8000-000000000002"].into_iter().enumerate() {
        let r = s
            .service
            .handle(&chrome(), env(&format!("h{i}"), Some(auth.clone()), Request::from(handoff(origin.file_url(), hid))))
            .await;
        let Response::HandoffAccepted(a) = r.body else { panic!("{:?}", r.body) };
        ids.push(a.download_id);
    }

    // "Cancel" on the first.
    s.service.decide_insecure(ids[0], InsecureDecision::Cancel).await.unwrap();
    assert!(s.core.get_download(DownloadId(ids[0])).await.is_none());

    // The second is still held after VoltGet restarts: nothing starts it quietly.
    s.core.shutdown().await.unwrap();
    let mut cfg = CoreConfig::new(s.dir.join("state"), s.dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![s.adapter.clone()]);
    let core = Arc::new(VoltGetCore::start(cfg).await.unwrap());
    let service = BridgeService::new(core.clone(), &s.dir.join("state"), "3.0.0-test").unwrap();
    let held = service.held_downloads().await;
    assert_eq!(held.iter().map(|h| h.download_id).collect::<Vec<_>>(), vec![ids[1]]);
    assert!(matches!(core.start_download(DownloadId(ids[1])).await, Err(voltget_app_api::CoreApiError::AwaitingConfirmation(_))));
    assert!(core.resume(DownloadId(ids[1])).await.is_err());
    assert_eq!(origin.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert!(service.trusted_http_sites().is_empty(), "cancelling never trusts a site");
    core.shutdown().await.unwrap();
}

/// Round 97 (B4): releasing a plain-HTTP handoff still waiting for the user
/// also settles its "Connection isn't secure" prompt.
#[tokio::test]
async fn releasing_a_held_plain_http_handoff_settles_its_prompt() {
    let Some(s) = setup_untrusted().await else { return };
    let origin = origin_on(&s.adapter, Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await;
    let auth = pair(&s.service, &chrome()).await;
    let mut events = s.service.subscribe();
    let hid = "c3c3c3c3-0000-4000-8000-000000000001";
    let r = s
        .service
        .handle(&chrome(), env("h1", Some(auth.clone()), Request::from(handoff(origin.file_url(), hid))))
        .await;
    let Response::HandoffAccepted(a) = r.body else { panic!("{:?}", r.body) };
    let r = s
        .service
        .handle(&chrome(), env("r", Some(auth), Request::HandoffRelease(HandoffRef { handoff_id: hid.into() })))
        .await;
    assert!(matches!(r.body, Response::HandoffReleased(ref x) if x.released), "{:?}", r.body);
    let resolved = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let BridgeEvent::InsecureDownloadResolved { download_id } = events.recv().await.unwrap() {
                break download_id;
            }
        }
    })
    .await
    .expect("the prompt for a released download is left on screen");
    assert_eq!(resolved, a.download_id);
    assert!(s.service.held_downloads().await.is_empty());
}

#[tokio::test]
async fn a_handoff_cannot_reach_this_machine_through_a_redirect() {
    let Some(s) = setup().await else { return };
    // A service bound to loopback, as a local admin or debugging API would be.
    let local = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1024)))
        .await
        .unwrap();
    // A page's link on a LAN address that passes URL validation, then
    // redirects to that loopback service.
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
    b.redirect_to = Some((302, local.file_url()));
    let origin = origin_on(&s.adapter, b).await;
    let auth = pair(&s.service, &chrome()).await;

    let r = s
        .service
        .handle(
            &chrome(),
            env(
                "h",
                Some(auth),
                Request::from(handoff(origin.url("/redirect-to"), "88888888-8888-4888-8888-888888888888")),
            ),
        )
        .await;
    let Response::HandoffAccepted(a) = r.body else { panic!("{:?}", r.body) };
    let id = DownloadId(a.download_id);
    assert_eq!(wait_done(&s.core, id).await, DownloadState::Failed);
    let d = s.core.get_download(id).await.unwrap();
    let err = d.summary.error.expect("a failed download says why");
    // Windows also refuses a socket bound to a LAN adapter connecting to
    // loopback (WSAEADDRNOTAVAIL), so without the policy this download fails
    // too — with that OS error. The message shows it was the policy that
    // refused, before any connection was attempted; the policy is what stops
    // link-local destinations, which a real adapter can reach.
    assert!(err.message.contains("points at this computer"), "{}", err.message);
    assert_eq!(
        local.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "the loopback service must never be contacted"
    );
}

#[tokio::test]
async fn a_stream_from_the_browser_cannot_reach_this_machine_through_a_segment_redirect() {
    let Some(s) = setup().await else { return };
    let local = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(4096))).await.unwrap();
    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.routes = vec![
        voltget_testserver::Route::new(
            "/show/index.m3u8",
            "application/vnd.apple.mpegurl",
            "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg1.ts\n#EXT-X-ENDLIST\n",
        ),
        voltget_testserver::Route::redirect("/show/seg1.ts", local.file_url()),
    ];
    let origin = origin_on(&s.adapter, b).await;
    let auth = pair(&s.service, &chrome()).await;
    let r = s
        .service
        .handle(
            &chrome(),
            env(
                "add",
                Some(auth),
                Request::Add(Add {
                    items: vec![AddItem {
                        url: origin.url("/show/index.m3u8"),
                        kind: AddKind::Stream,
                        referrer: None,
                        file_name: None,
                        quality: Some(Quality::Best),
                        cookies: vec![],
                        user_agent: None,
                    }],
                    private: false,
                    start: true,
                    review: false,
                }),
            ),
        )
        .await;
    let Response::Added(added) = r.body else { panic!("{:?}", r.body) };
    let id = DownloadId(added.results[0].download_id.expect("stream accepted"));
    assert_eq!(wait_done(&s.core, id).await, DownloadState::Failed);
    let err = s.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(err.message.contains("points at this computer"), "{}", err.message);
    assert_eq!(local.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0, "the local service is never contacted");
}

#[tokio::test]
async fn releasing_a_handoff_removes_voltgets_copy() {
    let Some(s) = setup().await else { return };
    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * 1024 * 1024));
    b.throttle_bps = Some(200_000);
    let origin = origin_on(&s.adapter, b).await;
    let auth = pair(&s.service, &chrome()).await;
    let hid = "66666666-6666-4666-8666-666666666666";

    let r = s
        .service
        .handle(&chrome(), env("h", Some(auth.clone()), Request::from(handoff(origin.file_url(), hid))))
        .await;
    let Response::HandoffAccepted(a) = r.body else { panic!("{:?}", r.body) };
    let dest = s.core.get_download(DownloadId(a.download_id)).await.unwrap().summary.destination;

    // Another paired profile that learns the id can neither see nor release it.
    let other = pair_install(&s.service, &chrome(), "7a6b5c4d-3e2f-4a1b-9c8d-7e6f5a4b3c2d").await;
    let r = s
        .service
        .handle(&chrome(), env("o1", Some(other.clone()), Request::HandoffStatus(HandoffRef { handoff_id: hid.into() })))
        .await;
    assert!(matches!(r.body, Response::HandoffState(ref st) if st.download_id.is_none()));
    let r = s
        .service
        .handle(&chrome(), env("o2", Some(other), Request::HandoffRelease(HandoffRef { handoff_id: hid.into() })))
        .await;
    assert!(matches!(r.body, Response::HandoffReleased(ref x) if !x.released));
    assert!(s.core.get_download(DownloadId(a.download_id)).await.is_some());

    let r = s
        .service
        .handle(&chrome(), env("r", Some(auth.clone()), Request::HandoffRelease(HandoffRef { handoff_id: hid.into() })))
        .await;
    assert!(matches!(r.body, Response::HandoffReleased(ref x) if x.released));
    assert!(s.core.get_download(DownloadId(a.download_id)).await.is_none());
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::path::Path::new(&dest).exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!std::path::Path::new(&dest).exists(), "the partial file must be removed");

    // Releasing again, or an unknown id, releases nothing.
    let r = s
        .service
        .handle(&chrome(), env("r", Some(auth), Request::HandoffRelease(HandoffRef { handoff_id: hid.into() })))
        .await;
    assert!(matches!(r.body, Response::HandoffReleased(ref x) if !x.released));
}

#[tokio::test]
async fn the_connection_handler_enforces_preface_and_allowlist() {
    let Some(s) = setup().await else { return };
    let allow = Allowlist::builtin();

    // A preface for an extension VoltGet does not trust closes the connection.
    let (mut host, app) = tokio::io::duplex(64 * 1024);
    let svc = s.service.clone();
    let allow2 = allow.clone();
    let task = tokio::spawn(async move { voltget_browser_bridge::server::handle_connection(app, &svc, &allow2).await });
    let bad = HostPreface {
        host_v: 1,
        origin: CallerOrigin::Chromium("abcdefghijklmnopabcdefghijklmnop".into()),
    };
    write_frame(&mut host, &serde_json::to_vec(&bad).unwrap()).await.unwrap();
    assert!(task.await.unwrap().is_err());

    // A proper preface, then a request, gets an answer; malformed frames get errors.
    let (mut host, app) = tokio::io::duplex(64 * 1024);
    let svc = s.service.clone();
    tokio::spawn(async move { voltget_browser_bridge::server::handle_connection(app, &svc, &allow).await });
    let good = HostPreface {
        host_v: 1,
        origin: chrome(),
    };
    write_frame(&mut host, &serde_json::to_vec(&good).unwrap()).await.unwrap();
    write_frame(&mut host, br#"{"v":1,"id":"q","body":{"type":"status"}}"#).await.unwrap();
    let r: ResponseEnvelope = serde_json::from_slice(&read_frame(&mut host).await.unwrap().unwrap()).unwrap();
    assert_eq!((r.id.as_str(), r.body), ("q", Response::Unauthorized));
    write_frame(&mut host, b"not json").await.unwrap();
    let r: ResponseEnvelope = serde_json::from_slice(&read_frame(&mut host).await.unwrap().unwrap()).unwrap();
    assert!(matches!(r.body, Response::Error(ref e) if e.code == ErrorCode::BadRequest));
}

#[cfg(any(windows, target_os = "linux"))]
#[tokio::test]
async fn the_pipe_server_refuses_a_client_that_is_not_the_expected_host() {
    let Some(s) = setup().await else { return };
    let name = format!(
        "{}-bridgetest-{}-{:x}",
        voltget_browser::pipe::pipe_name().unwrap(),
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    );
    let cfg = voltget_browser_bridge::ServerConfig {
        pipe_name: name.clone(),
        expected_host: std::path::PathBuf::from(r"C:\definitely\not\this\test.exe"),
        allowlist: Allowlist::builtin(),
    };
    tokio::spawn(voltget_browser_bridge::server::serve(s.service.clone(), cfg));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut client = voltget_browser::pipe::connect(&name, Duration::from_secs(3)).await.unwrap();
    let preface = HostPreface {
        host_v: 1,
        origin: chrome(),
    };
    // The server drops the connection without reading; either the write or
    // the read fails, and no response ever arrives.
    let _ = write_frame(&mut client, &serde_json::to_vec(&preface).unwrap()).await;
    let _ = write_frame(&mut client, br#"{"v":1,"id":"q","body":{"type":"status"}}"#).await;
    let got = tokio::time::timeout(Duration::from_secs(3), read_frame(&mut client)).await;
    assert!(
        matches!(got, Ok(Ok(None)) | Ok(Err(_))),
        "a client that is not the host must get no answer: {got:?}"
    );
}

/// The control for the refusal above (ENG-081): the check lets the expected
/// host through, so the real native host still connects. Here the expected
/// host is this test binary, which is what the client in this process runs.
#[cfg(any(windows, target_os = "linux"))]
#[tokio::test]
async fn the_pipe_server_answers_the_expected_host() {
    let Some(s) = setup().await else { return };
    let name = format!(
        "{}-bridgetest-ok-{}-{:x}",
        voltget_browser::pipe::pipe_name().unwrap(),
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    );
    let cfg = voltget_browser_bridge::ServerConfig {
        pipe_name: name.clone(),
        expected_host: std::env::current_exe().unwrap(),
        allowlist: Allowlist::builtin(),
    };
    tokio::spawn(voltget_browser_bridge::server::serve(s.service.clone(), cfg));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut client = voltget_browser::pipe::connect(&name, Duration::from_secs(3)).await.unwrap();
    let preface = HostPreface {
        host_v: 1,
        origin: chrome(),
    };
    write_frame(&mut client, &serde_json::to_vec(&preface).unwrap()).await.unwrap();
    write_frame(&mut client, br#"{"v":1,"id":"q","body":{"type":"status"}}"#).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(3), read_frame(&mut client)).await;
    assert!(matches!(got, Ok(Ok(Some(_)))), "the expected host must be answered: {got:?}");
}

/// Browser-assisted resolution (MP3 Phase H, R2/R3). The address the browser
/// asked answers only with a page VoltGet cannot read a link from (a page
/// only a script gets through). The browser saw the file come from a signed
/// link on another origin that wants its session cookie.
///
/// With that evidence the download comes from the signed link, byte for
/// byte, with the cookie for that origin alone, and neither the signed link
/// nor the cookie is written down. Without it, the same handoff saves the
/// page, as it always did.
#[tokio::test]
async fn what_the_browser_saw_succeed_is_used_when_the_address_leads_only_to_a_page() {
    let Some(s) = setup().await else { return };
    let host = s.adapter.primary_ipv4().unwrap().to_string();
    let body = Behaviour::pseudo_random(300_000);
    // The file, on its own origin, only for the browser's session.
    let mut fb = Behaviour::serving(body.clone());
    fb.require_headers = vec![("cookie".into(), "cdn_session=from-the-browser".into())];
    let files = origin_on(&s.adapter, fb).await;
    // The address the browser asked: a page with nothing to follow.
    let page_html = b"<html><body><script>start()</script><p>Preparing your download</p></body></html>".to_vec();
    let mut pb = Behaviour::serving(Behaviour::pseudo_random(10));
    pb.routes = vec![voltget_testserver::Route::new("/get/report", "text/html; charset=utf-8", page_html.clone())];
    let pages = origin_on(&s.adapter, pb).await;
    let auth = pair(&s.service, &chrome()).await;

    let asked = pages.url("/get/report?id=7");
    let signed = files.url("/cdn/report.bin?Expires=4000000000&Signature=SIGSECRET");
    let observed = Observed {
        final_url: signed.clone(),
        method: ObservedMethod::Get,
        relation: ObservedRelation::Download,
        mime: Some("application/octet-stream".into()),
        total_bytes: Some(body.len() as u64),
        cookies: vec![BrowserCookie {
            name: "cdn_session".into(),
            value: "from-the-browser".into(),
            domain: host.clone(),
            path: "/".into(),
            secure: false,
            host_only: true, partition: None,
        }],
    };

    // With the evidence.
    let mut h = handoff(asked.clone(), "77777777-1111-4111-8111-000000000001");
    h.file_name = Some("report.bin".into());
    h.observed = Some(observed);
    let r = s.service.handle(&chrome(), env("e1", Some(auth.clone()), Request::from(h))).await;
    let Response::HandoffAccepted(a) = r.body else { panic!("{:?}", r.body) };
    let id = DownloadId(a.download_id);
    assert_eq!(wait_done(&s.core, id).await, DownloadState::Completed);
    let d = s.core.get_download(id).await.unwrap();
    assert!(std::fs::read(&d.summary.destination).unwrap() == body.as_ref(), "the file, from the link the browser saw");
    assert_eq!(d.summary.url, asked, "known by the address the browser asked");

    // Nothing of the evidence is written down.
    let store = std::fs::read_to_string(s.dir.join("state").join("voltget-jobs.json")).unwrap();
    for secret in ["SIGSECRET", "from-the-browser", "cdn_session", "/cdn/report.bin"] {
        assert!(!store.contains(secret), "{secret} reached the job store");
    }

    // Without it: the page is saved as the page it is.
    let mut plain = handoff(asked, "77777777-1111-4111-8111-000000000002");
    plain.file_name = Some("report-plain.bin".into());
    let r = s.service.handle(&chrome(), env("e2", Some(auth), Request::from(plain))).await;
    let Response::HandoffAccepted(b) = r.body else { panic!("{:?}", r.body) };
    let plain_id = DownloadId(b.download_id);
    assert_eq!(wait_done(&s.core, plain_id).await, DownloadState::Completed);
    let p = s.core.get_download(plain_id).await.unwrap();
    assert_eq!(std::fs::read(&p.summary.destination).unwrap(), page_html, "no evidence, no file: only the page");
}

/// "Download with VoltGet" on a link (Owner Override 05): checked exactly as
/// any browser link is, nothing created, and the link handed to the desktop
/// for its Add Download window — where the user confirms it, or not.
#[tokio::test]
async fn a_link_from_the_browser_menu_is_reviewed_in_voltget_not_created() {
    let Some(s) = setup().await else { return };
    let auth = pair(&s.service, &chrome()).await;
    let add = |url: &str, kind: AddKind| {
        Request::Add(Add {
            items: vec![AddItem {
                url: url.into(),
                kind,
                referrer: Some("https://www.example.com/releases/".into()),
                file_name: None,
                quality: None,
                cookies: vec![BrowserCookie {
                    name: "sid".into(),
                    value: "SECRET-SESSION".into(),
                    domain: "cdn.example.com".into(),
                    path: "/".into(),
                    secure: true,
                    host_only: true, partition: None,
                }],
                user_agent: Some("Mozilla/5.0 (Windows NT 10.0) Chrome/153.0".into()),
            }],
            private: false,
            start: true,
            review: true,
        })
    };
    assert!(FEATURES.contains(&"review"), "the app says it takes review, so a new extension sends it");

    let mut events = s.service.subscribe();
    let r = s.service.handle(&chrome(), env("r1", Some(auth.clone()), add("https://cdn.example.com/files/setup-1.2.exe", AddKind::File))).await;
    let Response::Added(added) = r.body else { panic!("{:?}", r.body) };
    assert_eq!((added.results[0].download_id, added.results[0].error.as_deref()), (None, None), "accepted for review, nothing created");
    let Ok(BridgeEvent::ReviewRequested(links)) = events.try_recv() else { panic!("the desktop is told") };
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].url, "https://cdn.example.com/files/setup-1.2.exe");
    assert_eq!(links[0].referrer.as_deref(), Some("https://www.example.com/releases/"));
    assert_eq!(links[0].cookie.as_deref(), Some("sid=SECRET-SESSION"), "what the browser would send, for a download behind a sign-in");
    assert_eq!(links[0].user_agent.as_deref(), Some("Mozilla/5.0 (Windows NT 10.0) Chrome/153.0"));
    // Who sent it goes with it, for the download the window creates (run-2
    // lead 1): the same source an add without the window gets.
    assert!(links[0].browser.is_some() && !links[0].private);
    let source = links[0].source();
    assert_eq!((source.kind, source.browser.clone(), source.private), (voltget_app_api::DownloadSourceKind::BrowserAdd, links[0].browser.clone(), false));
    // Never in a log line.
    let debug = format!("{:?}", BridgeEvent::ReviewRequested(links.clone()));
    assert!(!debug.contains("SECRET-SESSION") && !debug.contains("setup-1.2"), "{debug}");
    assert!(s.core.list_downloads().await.is_empty(), "nothing is created until the user confirms");

    // Checked as any browser link: this computer, another scheme, a video
    // site's page — refused, and nothing reaches the desktop.
    for (url, kind) in [
        ("http://127.0.0.1:8080/x.exe", AddKind::File),
        ("http://localhost/x.exe", AddKind::File),
        ("http://169.254.1.1/x.exe", AddKind::File),
        ("file:///C:/Windows/win.ini", AddKind::File),
        ("javascript:alert(1)", AddKind::File),
        ("https://www.youtube.com/watch?v=x", AddKind::MediaPage),
    ] {
        let r = s.service.handle(&chrome(), env("r2", Some(auth.clone()), add(url, kind))).await;
        match r.body {
            Response::Added(a) => assert!(a.results[0].error.is_some() && a.results[0].download_id.is_none(), "{url}"),
            other => assert!(matches!(other, Response::Error(_)), "{url}: {other:?}"),
        }
        assert!(events.try_recv().is_err(), "{url} must not reach the Add window");
    }
    assert!(s.core.list_downloads().await.is_empty());

    // Without a token, nothing at all.
    let r = s.service.handle(&chrome(), env("r3", None, add("https://cdn.example.com/a.zip", AddKind::File))).await;
    assert!(matches!(r.body, Response::Unauthorized));
    assert!(events.try_recv().is_err());
}

// ── Video Intelligence (media_v2): the video tab and the context menu ────

/// `n` MPEG-TS packets: 188 bytes each, sync byte 0x47, a distinct payload.
fn ts_packets(tag: u8, packets: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(packets * 188);
    for p in 0..packets {
        v.push(0x47);
        v.extend((1..188).map(|i| tag.wrapping_mul(31).wrapping_add((p * 7 + i) as u8)));
    }
    v
}

/// One muxed HLS variant of two segments, and the bytes it makes.
async fn talk_origin(adapter: &NetInterface) -> (TestOrigin, Vec<u8>) {
    let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\"\nv/index.m3u8\n";
    let media = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\ns1.ts\n#EXTINF:6,\ns2.ts\n#EXT-X-ENDLIST\n";
    let (s1, s2) = (ts_packets(1, 5), ts_packets(2, 5));
    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.routes = vec![
        voltget_testserver::Route::new("/talk/master.m3u8", "application/vnd.apple.mpegurl", master),
        voltget_testserver::Route::new("/talk/v/index.m3u8", "application/vnd.apple.mpegurl", media),
        voltget_testserver::Route::new("/talk/v/s1.ts", "video/mp2t", s1.clone()),
        voltget_testserver::Route::new("/talk/v/s2.ts", "video/mp2t", s2.clone()),
    ];
    (origin_on(adapter, b).await, [s1, s2].concat())
}

fn analyze_req(o: &TestOrigin, title: &str) -> Request {
    Request::MediaAnalyze(Box::new(MediaAnalyze {
        page_url: o.url("/watch/talk"),
        page_title: Some(title.into()),
        candidates: vec![MediaCandidate { url: o.url("/talk/master.m3u8"), kind: CandidateKind::Hls, mime: None, size: None, cookies: vec![] }],
        cookies: vec![],
        user_agent: None,
        private: false,
        embedder_url: None,
        progress: false,
        fresh: false,
        target: None,
        duration_ms: None,
        several: false,
    }))
}

fn download_req(analysis_id: &str, option_id: &str, confirm: bool) -> Request {
    Request::MediaDownload(MediaDownload {
        analysis_id: analysis_id.into(),
        option_id: option_id.into(),
        audio_language: None,
        subtitles: vec![],
        subtitle_mode: SubtitleMode::Sidecar,
        confirm,
        private: false,
        output: None,
    })
}

/// The analysis, and its first video choice's id.
async fn analyse(s: &Setup, auth: &Auth, o: &TestOrigin, title: &str) -> (serde_json::Value, String) {
    let r = s.service.handle(&chrome(), env("m1", Some(auth.clone()), analyze_req(o, title))).await;
    let Response::MediaAnalysis(MediaAnalysisOk { analysis }) = r.body else { panic!("{:?}", r.body) };
    assert_eq!(analysis["state"], "ready", "{analysis}");
    let option = analysis["video"][0]["id"].as_str().expect("a video choice").to_string();
    (analysis, option)
}

/// The next event matching `f`, skipping others; none within 2 s fails.
async fn next_event<T>(events: &mut tokio::sync::broadcast::Receiver<BridgeEvent>, mut f: impl FnMut(BridgeEvent) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, events.recv()).await {
            Ok(Ok(e)) => {
                if let Some(t) = f(e) {
                    return t;
                }
            }
            other => panic!("the expected event never came: {other:?}"),
        }
    }
}

#[tokio::test]
async fn the_video_tab_reads_a_page_and_downloads_the_choice_without_any_address_reaching_the_page() {
    let s = setup().await.expect("these tests need a non-loopback IPv4 adapter");
    let auth = pair(&s.service, &chrome()).await;
    assert!(FEATURES.contains(&"media_v2"), "the app says it takes media_analyze and media_download");
    let (o, bytes) = talk_origin(&s.adapter).await;

    // A title longer than the Core keeps names the file, cut; it does not refuse the page.
    let long_title = "Rivers ".repeat(120);
    let (analysis, option) = analyse(&s, &auth, &o, &long_title).await;
    assert_eq!(analysis["title"].as_str().unwrap().chars().count(), voltget_app_api::MAX_MEDIA_TITLE_CHARS);
    let text = analysis.to_string();
    for leak in [o.url("/").as_str(), "m3u8", "/talk/"] {
        assert!(!text.contains(leak), "the page would learn {leak:?}: {text}");
    }

    let mut events = s.service.subscribe();
    let r = s.service.handle(&chrome(), env("m2", Some(auth.clone()), download_req(analysis["analysis_id"].as_str().unwrap(), &option, false))).await;
    let Response::MediaQueued(q) = r.body else { panic!("{:?}", r.body) };
    assert_eq!(q.confirmation, "started");
    let id = q.download_id.expect("created at once");
    next_event(&mut events, |e| matches!(e, BridgeEvent::DownloadStarted { download_id } if download_id == id).then_some(())).await;
    assert_eq!(wait_done(&s.core, DownloadId(id)).await, DownloadState::Completed);
    let d = s.core.get_download(DownloadId(id)).await.unwrap();
    assert!(std::fs::read(&d.summary.destination).unwrap() == bytes, "the stream's segments, in order");
}

#[tokio::test]
async fn the_context_menu_asks_in_voltget_and_only_the_users_answer_creates_the_download() {
    let s = setup().await.expect("these tests need a non-loopback IPv4 adapter");
    let auth = pair(&s.service, &chrome()).await;
    let (o, bytes) = talk_origin(&s.adapter).await;
    let (analysis, option) = analyse(&s, &auth, &o, "A talk about rivers").await;
    let aid = analysis["analysis_id"].as_str().unwrap().to_string();

    let mut events = s.service.subscribe();
    let r = s.service.handle(&chrome(), env("m3", Some(auth.clone()), download_req(&aid, &option, true))).await;
    let Response::MediaQueued(q) = r.body else { panic!("{:?}", r.body) };
    assert_eq!((q.confirmation.as_str(), q.download_id), ("shown", None));
    let view = next_event(&mut events, |e| match e {
        BridgeEvent::ConfirmDownload(v) => Some(v),
        _ => None,
    })
    .await;
    assert_eq!(view.items.len(), 1);
    let item = &view.items[0];
    assert!(item.media && item.choice.is_some(), "{item:?}");
    assert_eq!(item.title.as_deref(), Some("A talk about rivers"));
    assert_eq!(item.host, s.adapter.primary_ipv4().unwrap().to_string());
    assert_eq!(view.browser.as_deref(), Some("Brave"));
    assert!(s.core.list_downloads().await.is_empty(), "nothing exists until the user starts it");
    assert_eq!(s.service.pending_confirmation(&view.confirm_id), Some(view.clone()));

    // Started from VoltGet's window, under the name the user typed there.
    let ids = s.service.confirm_pending(&view.confirm_id, None, Some("Rivers talk".into()), true).await.unwrap();
    assert_eq!(ids.len(), 1);
    next_event(&mut events, |e| matches!(&e, BridgeEvent::ConfirmResolved { confirm_id } if *confirm_id == view.confirm_id).then_some(())).await;
    assert_eq!(wait_done(&s.core, DownloadId(ids[0])).await, DownloadState::Completed);
    let d = s.core.get_download(DownloadId(ids[0])).await.unwrap();
    assert_eq!(std::path::Path::new(&d.summary.destination).file_stem().unwrap(), "Rivers talk");
    assert!(std::fs::read(&d.summary.destination).unwrap() == bytes);
    assert!(s.service.confirm_pending(&view.confirm_id, None, None, true).await.is_err(), "an answer applies once");
    assert_eq!(s.service.pending_confirmation(&view.confirm_id), None);

    // Closing the window creates nothing.
    let r = s.service.handle(&chrome(), env("m4", Some(auth.clone()), download_req(&aid, &option, true))).await;
    assert!(matches!(r.body, Response::MediaQueued(_)), "{:?}", r.body);
    let second = next_event(&mut events, |e| match e {
        BridgeEvent::ConfirmDownload(v) => Some(v),
        _ => None,
    })
    .await;
    s.service.dismiss_pending(&second.confirm_id);
    next_event(&mut events, |e| matches!(&e, BridgeEvent::ConfirmResolved { confirm_id } if *confirm_id == second.confirm_id).then_some(())).await;
    assert_eq!(s.core.list_downloads().await.len(), 1, "only the confirmed download exists");
}

#[tokio::test]
async fn plain_http_media_from_an_untrusted_site_waits_for_the_user_even_from_the_video_tab() {
    let s = setup_untrusted().await.expect("these tests need a non-loopback IPv4 adapter");
    let auth = pair(&s.service, &chrome()).await;
    let (o, bytes) = talk_origin(&s.adapter).await;
    let (analysis, option) = analyse(&s, &auth, &o, "A talk about rivers").await;

    let mut events = s.service.subscribe();
    let r = s.service.handle(&chrome(), env("m5", Some(auth.clone()), download_req(analysis["analysis_id"].as_str().unwrap(), &option, false))).await;
    let Response::MediaQueued(q) = r.body else { panic!("{:?}", r.body) };
    assert_eq!(q.confirmation, "held", "plain HTTP from an untrusted site is never started on the page's word");
    let id = q.download_id.unwrap();
    let held = next_event(&mut events, |e| match e {
        BridgeEvent::InsecureDownloadHeld(h) => Some(h),
        _ => None,
    })
    .await;
    assert_eq!(held.download_id, id);
    let d = s.core.get_download(DownloadId(id)).await.unwrap();
    assert_eq!(d.summary.hold, Some(voltget_app_api::DownloadHold::InsecureConnection));
    assert!(!d.summary.state.is_terminal());
    assert_eq!(o.stats().path_hits("/talk/v/s1.ts"), 0, "nothing of the media is fetched while it waits");

    s.service.decide_insecure(id, InsecureDecision::Download { trust_site: false }).await.unwrap();
    assert_eq!(wait_done(&s.core, DownloadId(id)).await, DownloadState::Completed);
    assert!(std::fs::read(&s.core.get_download(DownloadId(id)).await.unwrap().summary.destination).unwrap() == bytes);
}

#[tokio::test]
async fn media_requests_need_pairing_and_a_choice_the_core_offered() {
    let s = setup().await.expect("these tests need a non-loopback IPv4 adapter");
    let (o, _) = talk_origin(&s.adapter).await;
    let r = s.service.handle(&chrome(), env("u1", None, analyze_req(&o, "x"))).await;
    assert!(matches!(r.body, Response::Unauthorized), "{:?}", r.body);
    let r = s.service.handle(&chrome(), env("u2", None, download_req("a", "v1", false))).await;
    assert!(matches!(r.body, Response::Unauthorized), "{:?}", r.body);

    let auth = pair(&s.service, &chrome()).await;
    let r = s.service.handle(&chrome(), env("u3", Some(auth.clone()), download_req("no-such-analysis", "v1", false))).await;
    assert!(matches!(r.body, Response::Error(_)), "{:?}", r.body);
    let (analysis, _) = analyse(&s, &auth, &o, "x").await;
    let r = s.service.handle(&chrome(), env("u4", Some(auth.clone()), download_req(analysis["analysis_id"].as_str().unwrap(), "made-up", false))).await;
    assert!(matches!(r.body, Response::Error(_)), "{:?}", r.body);
    let bad_page = Request::MediaAnalyze(Box::new(MediaAnalyze {
        page_url: "file:///C:/Windows/win.ini".into(),
        page_title: None,
        candidates: vec![],
        cookies: vec![],
        user_agent: None,
        private: false,
        embedder_url: None,
        progress: false,
        fresh: false,
        target: None,
        duration_ms: None,
        several: false,
    }));
    let r = s.service.handle(&chrome(), env("u5", Some(auth.clone()), bad_page)).await;
    assert!(matches!(r.body, Response::Error(_)), "{:?}", r.body);
    // Round 93: the embedding page is only ever an http(s) address without
    // credentials (it becomes a referer); anything else refuses the request.
    for bad in ["file:///C:/Windows/win.ini", "https://u:p@blog.example/", "javascript:alert(1)"] {
        let req = Request::MediaAnalyze(Box::new(MediaAnalyze {
            page_url: o.url("/watch/talk"),
            page_title: None,
            candidates: vec![],
            cookies: vec![],
            user_agent: None,
            private: false,
            embedder_url: Some(bad.into()),
            progress: false,
            fresh: false,
            target: None,
            duration_ms: None,
            several: false,
        }));
        let r = s.service.handle(&chrome(), env("u6", Some(auth.clone()), req)).await;
        assert!(matches!(r.body, Response::Error(_)), "{bad}: {:?}", r.body);
    }
    assert!(s.core.list_downloads().await.is_empty());
}

/// Refresh Download Address, "Get It from the Browser" (ENG-045): armed for a
/// download, the next link the browser hands over from its site is that
/// download's new link — with the browser's cookie — not a new download; the
/// browser is answered as for an accepted handoff (and told so if it asks
/// again). Spent after one link; disarmed, links are new downloads again.
#[tokio::test]
async fn an_armed_refresh_takes_the_browsers_next_link_from_the_site_instead_of_a_new_download() {
    let Some(s) = setup().await else { return };
    let origin = origin_on(&s.adapter, Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await;
    let auth = pair(&s.service, &chrome()).await;
    let host = s.adapter.primary_ipv4().unwrap().to_string();
    let mut req = voltget_app_api::CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("expired.bin".into());
    let id = s.core.create_download(req).await.unwrap();
    let mut events = s.service.subscribe();

    s.service.arm_refresh(id.0).await.unwrap();
    let hid = "33333333-4444-4555-8666-777777777777";
    let mut h = handoff(format!("{}?sig=fresh", origin.file_url()), hid);
    h.referrer = Some(format!("http://{host}/watch"));
    h.cookies = vec![BrowserCookie { name: "sid".into(), value: "fresh".into(), domain: host.clone(), path: "/".into(), secure: false, host_only: true, partition: None }];
    let r = s.service.handle(&chrome(), env("r1", Some(auth.clone()), Request::from(h))).await;
    let Response::HandoffAccepted(a) = r.body else { panic!("{:?}", r.body) };
    assert_eq!(a.download_id, id.0, "the link went to the download being refreshed");
    assert_eq!(s.core.list_downloads().await.len(), 1, "a new download was made");
    let (to, link) = next_event(&mut events, |e| match e {
        BridgeEvent::RefreshCaptured { download_id, link } => Some((download_id, link)),
        _ => None,
    })
    .await;
    assert_eq!(to, id.0);
    assert_eq!(link.url, format!("{}?sig=fresh", origin.file_url()));
    assert_eq!(link.cookie.as_deref(), Some("sid=fresh"));
    assert!(!format!("{link:?}").contains("fresh\""), "the cookie reached a Debug string");
    // Asked again later, the browser hears it was taken.
    let status = s.service.handle(&chrome(), env("r2", Some(auth.clone()), Request::HandoffStatus(HandoffRef { handoff_id: hid.into() }))).await;
    assert!(matches!(status.body, Response::HandoffState(ref st) if st.download_id == Some(id.0)));

    // Spent: the next link is a new download.
    let r = s.service.handle(&chrome(), env("r3", Some(auth.clone()), Request::from(handoff(origin.file_url(), "44444444-5555-4666-8777-888888888888")))).await;
    let Response::HandoffAccepted(b) = r.body else { panic!("{:?}", r.body) };
    assert_ne!(b.download_id, id.0);
    assert_eq!(s.core.list_downloads().await.len(), 2);

    // Disarmed (the dialog closed): a new download too.
    s.service.arm_refresh(id.0).await.unwrap();
    s.service.disarm_refresh(id.0);
    let r = s.service.handle(&chrome(), env("r4", Some(auth), Request::from(handoff(origin.file_url(), "55555555-6666-4777-8888-999999999999")))).await;
    let Response::HandoffAccepted(c) = r.body else { panic!("{:?}", r.body) };
    assert_ne!(c.download_id, id.0);
    assert_eq!(s.core.list_downloads().await.len(), 3);
}

// ── analyses beside everything else (VC-01, VC-02) ──────────────────────

async fn open(s: &Setup) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<Result<(), String>>) {
    let (mut host, app) = tokio::io::duplex(2 * voltget_browser::MAX_FRAME_BYTES);
    let service = s.service.clone();
    let task = tokio::spawn(async move { voltget_browser_bridge::server::handle_connection(app, &service, &voltget_browser::origin::Allowlist::builtin()).await });
    let p = HostPreface { host_v: 1, origin: chrome() };
    voltget_browser::frame::write_frame(&mut host, &serde_json::to_vec(&p).unwrap()).await.unwrap();
    (host, task)
}

async fn say(host: &mut tokio::io::DuplexStream, e: RequestEnvelope) {
    voltget_browser::frame::write_frame(host, &serde_json::to_vec(&e).unwrap()).await.unwrap();
}

async fn hear(host: &mut tokio::io::DuplexStream) -> ResponseEnvelope {
    let f = tokio::time::timeout(Duration::from_secs(10), voltget_browser::frame::read_frame(host)).await.expect("an answer").unwrap().unwrap();
    serde_json::from_slice(&f).unwrap()
}

/// A stream whose master takes `wait` to answer, and a quick one.
async fn slow_and_quick(adapter: &NetInterface, wait: Duration) -> TestOrigin {
    let media = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6,\ns1.ts\n#EXT-X-ENDLIST\n";
    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.routes = vec![
        voltget_testserver::Route::new("/slow.m3u8", "application/vnd.apple.mpegurl", media).delayed(wait),
        voltget_testserver::Route::new("/quick.m3u8", "application/vnd.apple.mpegurl", media),
    ];
    origin_on(adapter, b).await
}

fn read_of(o: &TestOrigin, path: &str) -> Request {
    let Request::MediaAnalyze(mut m) = analyze_req(o, "A talk") else { unreachable!() };
    m.candidates[0].url = o.url(path);
    Request::MediaAnalyze(m)
}

#[tokio::test]
async fn a_slow_analysis_holds_up_nothing_else_on_its_connection() {
    let s = setup().await.expect("these tests need a non-loopback IPv4 adapter");
    let auth = pair(&s.service, &chrome()).await;
    let o = slow_and_quick(&s.adapter, Duration::from_secs(3)).await;
    let (mut host, _task) = open(&s).await;
    let t = Instant::now();
    say(&mut host, env("slow", Some(auth.clone()), read_of(&o, "/slow.m3u8"))).await;
    say(&mut host, env("quick", Some(auth.clone()), read_of(&o, "/quick.m3u8"))).await;
    say(&mut host, env("status", Some(auth.clone()), Request::Status)).await;
    let mut order = Vec::new();
    for _ in 0..3 {
        let r = hear(&mut host).await;
        order.push((r.id, t.elapsed()));
    }
    println!("answered: {order:?}");
    assert_eq!(order[2].0, "slow");
    assert!(order[1].1 < Duration::from_secs(1), "{order:?}");
    assert!(order[2].1 >= Duration::from_secs(3));
}

#[tokio::test]
async fn an_analysis_can_be_cancelled_and_ends_with_its_connection() {
    let s = setup().await.expect("these tests need a non-loopback IPv4 adapter");
    let auth = pair(&s.service, &chrome()).await;
    let o = slow_and_quick(&s.adapter, Duration::from_secs(30)).await;
    let (mut host, task) = open(&s).await;
    say(&mut host, env("a1", Some(auth.clone()), read_of(&o, "/slow.m3u8"))).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    say(&mut host, env("c1", Some(auth.clone()), Request::MediaCancel(MediaCancel { request_id: "a1".into() }))).await;
    let r = hear(&mut host).await;
    assert!(r.id == "a1" && matches!(&r.body, Response::Error(e) if e.code == ErrorCode::Cancelled), "{r:?}");
    let r = hear(&mut host).await;
    assert_eq!((r.id.as_str(), &r.body), ("c1", &Response::MediaCancelled));
    // Cancelling what is not running is answered too, and does nothing.
    say(&mut host, env("c2", Some(auth.clone()), Request::MediaCancel(MediaCancel { request_id: "a1".into() }))).await;
    assert_eq!(hear(&mut host).await.id, "c2");

    // The browser goes away in the middle of one: the handler ends at once.
    say(&mut host, env("a2", Some(auth), read_of(&o, "/slow.m3u8"))).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(host);
    tokio::time::timeout(Duration::from_secs(3), task).await.expect("the connection ends with the browser").unwrap().ok();
}

#[tokio::test]
async fn analyses_held_by_one_connection_are_bounded() {
    let s = setup().await.expect("these tests need a non-loopback IPv4 adapter");
    let auth = pair(&s.service, &chrome()).await;
    let o = slow_and_quick(&s.adapter, Duration::from_secs(30)).await;
    let (mut host, _task) = open(&s).await;
    for i in 0..17 {
        say(&mut host, env(&format!("a{i}"), Some(auth.clone()), read_of(&o, &format!("/slow.m3u8?n={i}")))).await;
    }
    let r = hear(&mut host).await;
    assert!(r.id == "a16" && matches!(&r.body, Response::Error(e) if e.code == ErrorCode::Busy), "{r:?}");
}
