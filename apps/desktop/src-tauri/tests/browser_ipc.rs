// SPDX-License-Identifier: AGPL-3.0-only
//! Browser-integration commands through the real Tauri IPC path.
//!
//! The extension side is simulated by calling the bridge service with real
//! protocol messages; the desktop side goes through `get_ipc_response`, the
//! same dispatch the webview uses.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tauri::test::{mock_builder, mock_context, noop_assets, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{Listener, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadHold, InterfaceSource, VoltGetCore};
use voltget_browser::origin::{CallerOrigin, CHROMIUM_EXTENSION_ID};
use voltget_browser::protocol::{
    BrowserKind, ClientInfo, PairPoll, PairRequest, Request, RequestEnvelope, Response,
};
use voltget_browser_bridge::BridgeService;
use voltget_desktop::{bridge, browser, AppCore};

type Rt = tauri::test::MockRuntime;

/// The directory a harness ran in, removed when the harness goes.
///
/// It is the harness's last field on purpose: fields are dropped in
/// declaration order, so the Tauri app and the Core it manages are gone —
/// and their state file closed — before this removes the directory. A
/// `Drop` on the harness itself runs *before* its fields and would always
/// lose that race on Windows.
struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Harness {
    webview: WebviewWindow<Rt>,
    service: Arc<BridgeService>,
    core: Arc<VoltGetCore>,
    downloads: std::path::PathBuf,
    _app: tauri::App<Rt>,
    _scratch: Scratch,
}

impl Drop for Harness {
    /// Stop the Core before anything else goes: its background save would
    /// otherwise write the state file again *after* the directory was
    /// removed and leave it behind. This runs before the harness's own
    /// fields, so the scratch directory is removed after the Core is done.
    fn drop(&mut self) {
        let core = self.core.clone();
        tokio::task::block_in_place(|| {
            let _ = tokio::runtime::Handle::current().block_on(core.shutdown());
        });
    }
}

impl Harness {
    async fn start() -> Self {
        // A counter, not the clock: parallel tests can read the same instant.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-browser-ipc-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        tokio::fs::create_dir_all(dir.join("downloads")).await.unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![]);
        let core = Arc::new(VoltGetCore::start(cfg).await.unwrap());
        let service = Arc::new(BridgeService::new(core.clone(), &dir.join("browser"), "test").unwrap());

        let app = mock_builder()
            .invoke_handler(bridge::handler())
            .build(mock_context(noop_assets()))
            .unwrap();
        browser::forward_events(app.handle().clone(), service.clone());
        app.manage(AppCore(core.clone()));
        app.manage(browser::AppBrowser(service.clone()));
        let webview = WebviewWindowBuilder::new(&app, "main", WebviewUrl::default()).build().unwrap();
        Self {
            webview,
            service,
            core,
            downloads: dir.join("downloads"),
            _app: app,
            _scratch: Scratch(dir),
        }
    }

    fn invoke(&self, cmd: &str, args: Value) -> Result<Value, Value> {
        let request = InvokeRequest {
            cmd: cmd.into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: "http://tauri.localhost".parse().unwrap(),
            body: args.into(),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.to_string(),
        };
        tauri::test::get_ipc_response(&self.webview, request).map(|b| b.deserialize::<Value>().unwrap())
    }

    fn ok(&self, cmd: &str, args: Value) -> Value {
        self.invoke(cmd, args).unwrap_or_else(|e| panic!("{cmd}: {e}"))
    }
}

const INSTALL: &str = "a1b2c3d4-e5f6-4a7b-8c9d-0e1f2a3b4c5d";

fn origin() -> CallerOrigin {
    CallerOrigin::Chromium(CHROMIUM_EXTENSION_ID.into())
}

fn client() -> ClientInfo {
    ClientInfo {
        browser: BrowserKind::Edge,
        browser_version: "153".into(),
        extension_version: "3.0.0".into(),
        install_id: INSTALL.into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pairing_request_reaches_the_ui_and_is_approved_over_ipc() {
    let h = Harness::start().await;
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let sink = seen.clone();
    h.webview.listen_any(browser::EV_PAIRING_REQUESTED, move |ev| {
        sink.lock().unwrap().push(serde_json::from_str(ev.payload()).unwrap());
    });

    let r = h
        .service
        .handle(
            &origin(),
            RequestEnvelope {
                v: 1,
                id: "p".into(),
                auth: None,
                launch: false,
                body: Request::PairRequest(PairRequest { client: client() }),
            },
        )
        .await;
    let Response::PairPending(pending) = r.body else { panic!("{:?}", r.body) };

    // The event carries what the approval prompt shows.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while seen.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "no pairing event reached the webview");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ev = seen.lock().unwrap()[0].clone();
    assert_eq!(ev["data"]["code"], pending.code);
    assert_eq!(ev["data"]["browser"], "edge");

    let listed = h.ok("browser_pending_pairings", json!({}));
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(
        h.ok("browser_resolve_pairing", json!({ "pairingId": pending.pairing_id, "approve": true })),
        json!(true)
    );

    let r = h
        .service
        .handle(
            &origin(),
            RequestEnvelope {
                v: 1,
                id: "q".into(),
                auth: None,
                launch: false,
                body: Request::PairPoll(PairPoll {
                    install_id: INSTALL.into(),
                    pairing_id: pending.pairing_id.clone(),
                }),
            },
        )
        .await;
    assert!(matches!(r.body, Response::Paired(_)));

    // The client list shows the browser but never the token digest.
    let clients = h.ok("browser_clients", json!({}));
    let c = &clients.as_array().unwrap()[0];
    assert_eq!(c["browser"], "Microsoft Edge");
    assert_eq!(c["install_id"], INSTALL);
    assert!(c.get("token_sha256").is_none());

    assert_eq!(h.ok("browser_revoke_client", json!({ "installId": INSTALL })), json!(true));
    assert!(h.ok("browser_clients", json!({})).as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_ids_and_unknown_browsers_are_refused_at_the_rust_boundary() {
    let h = Harness::start().await;
    for bad in ["", "../../x", "ABCDEF0123456789ABCDEF0123456789", "zz"] {
        assert!(
            h.invoke("browser_resolve_pairing", json!({ "pairingId": bad, "approve": true })).is_err(),
            "{bad}"
        );
    }
    assert!(h.invoke("browser_revoke_client", json!({ "installId": "not-a-uuid" })).is_err());
    assert!(h.invoke("browser_register", json!({ "browsers": ["netscape"] })).is_err());
    assert!(h.invoke("browser_register", json!({ "browsers": "chrome" })).is_err());
    // Policy is a closed shape.
    assert!(h.invoke("browser_set_policy", json!({ "policy": { "allow_private": "yes" } })).is_err());
    assert!(h.invoke("browser_set_policy", json!({ "policy": { "allow_private": true, "refused_browsers": ["netscape"] } })).is_err());
    // A policy from before per-browser switches still reads, with none refused.
    h.ok("browser_set_policy", json!({ "policy": { "allow_private": false } }));
    assert_eq!(h.ok("browser_policy", json!({})), json!({ "allow_private": false, "refused_browsers": [] }));
    h.ok("browser_set_policy", json!({ "policy": { "allow_private": false, "refused_browsers": ["firefox"] } }));
    assert_eq!(h.ok("browser_policy", json!({})), json!({ "allow_private": false, "refused_browsers": ["firefox"] }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_needs_the_shipped_host_and_reports_every_browser() {
    let h = Harness::start().await;
    let status = h.ok("browser_integration_status", json!({}));
    let names: Vec<_> = status
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["browser"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["chrome", "edge", "brave", "firefox", "opera", "vivaldi"]);
    // The test binary has no host beside it, so registering must refuse
    // rather than point browsers at a path that does not exist.
    let err = h.invoke("browser_register", json!({ "browsers": ["chrome"] })).unwrap_err();
    assert!(err.to_string().contains("not installed"), "{err}");
    // Each row also says whether the browser is on this PC and how its
    // registration looks; repairing needs the shipped host just the same.
    for s in status.as_array().unwrap() {
        assert!(s["browser_installed"].is_boolean(), "{s}");
        let health = s["health"].as_str().unwrap();
        assert!(["absent", "ready", "host_missing", "other_host", "allowlist_changed", "broken"].contains(&health), "{s}");
    }
    let err = h.invoke("browser_repair", json!({})).unwrap_err();
    assert!(err.to_string().contains("not installed"), "{err}");
}

impl Harness {
    /// A browser download held for "Connection isn't secure". Nothing is
    /// fetched while held, so the URL never needs to answer.
    async fn held(&self, url: &str) -> u64 {
        let mut req = CreateDownloadRequest::new(url, self.downloads.to_string_lossy());
        req.hold = Some(DownloadHold::InsecureConnection);
        self.core.create_download(req).await.unwrap().0
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_insecure_download_prompt_is_answered_over_ipc_once() {
    let h = Harness::start().await;
    let resolved = Arc::new(std::sync::Mutex::new(0usize));
    let sink = resolved.clone();
    h.webview.listen_any(browser::EV_INSECURE_RESOLVED, move |_| *sink.lock().unwrap() += 1);

    let id = h.held("http://nas.example/files/report.pdf?sig=secret-query-value").await;
    let listed = h.ok("browser_held_downloads", json!({}));
    let item = &listed.as_array().unwrap()[0];
    assert_eq!(item["download_id"], id);
    assert_eq!(item["host"], "nas.example");
    // The prompt carries the host, never the path or query.
    let shown = listed.to_string();
    assert!(!shown.contains("secret-query-value") && !shown.contains("/files/"), "{shown}");

    // Closed shapes: anything but download/cancel is refused before Rust runs.
    for bad in [
        json!({ "action": "allow" }),
        json!({ "action": "download" }),
        json!({ "action": "download", "trust_site": "yes" }),
        json!("download"),
    ] {
        assert!(h.invoke("browser_decide_insecure", json!({ "downloadId": id, "decision": bad })).is_err(), "{bad}");
    }
    assert!(h.invoke("browser_decide_insecure", json!({ "downloadId": -1, "decision": { "action": "cancel" } })).is_err());
    assert_eq!(h.core.get_download(voltget_app_api::DownloadId(id)).await.unwrap().summary.hold, Some(DownloadHold::InsecureConnection));

    h.ok("browser_decide_insecure", json!({ "downloadId": id, "decision": { "action": "cancel" } }));
    assert!(h.core.get_download(voltget_app_api::DownloadId(id)).await.is_none(), "Cancel removes the download");
    assert!(h.ok("browser_held_downloads", json!({})).as_array().unwrap().is_empty());
    // A decision applies once, and only to a download that is waiting for one.
    assert!(h.invoke("browser_decide_insecure", json!({ "downloadId": id, "decision": { "action": "cancel" } })).is_err());
    let mut plain = CreateDownloadRequest::new("http://nas.example/other.bin", h.downloads.to_string_lossy());
    plain.start_immediately = false;
    let not_held = h.core.create_download(plain).await.unwrap().0;
    let err = h
        .invoke("browser_decide_insecure", json!({ "downloadId": not_held, "decision": { "action": "download", "trust_site": true } }))
        .unwrap_err();
    assert!(err.to_string().contains("not waiting"), "{err}");
    assert!(h.ok("browser_trusted_http_sites", json!({})).as_array().unwrap().is_empty(), "a refused decision trusts nothing");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while *resolved.lock().unwrap() == 0 {
        assert!(std::time::Instant::now() < deadline, "the resolved event never reached the webview");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trusting_a_site_releases_its_waiting_downloads_and_it_can_be_forgotten() {
    let h = Harness::start().await;
    let a = h.held("http://NAS.example./a.bin").await;
    let b = h.held("http://nas.example/b.bin").await;
    let other = h.held("http://printer.example/c.bin").await;

    h.ok("browser_decide_insecure", json!({ "downloadId": a, "decision": { "action": "download", "trust_site": true } }));
    assert_eq!(h.ok("browser_trusted_http_sites", json!({})), json!(["nas.example"]));
    // The other download from the same site is no longer waiting; the
    // unrelated site still is.
    let left: Vec<u64> = h
        .ok("browser_held_downloads", json!({}))
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["download_id"].as_u64().unwrap())
        .collect();
    assert_eq!(left, vec![other]);
    for id in [a, b] {
        assert_eq!(h.core.get_download(voltget_app_api::DownloadId(id)).await.unwrap().summary.hold, None);
    }

    // Forgetting is exact and never fails on a value it does not know.
    assert_eq!(h.ok("browser_forget_http_site", json!({ "host": "printer.example" })), json!(false));
    assert_eq!(h.ok("browser_forget_http_site", json!({ "host": "../../etc" })), json!(false));
    assert!(h.invoke("browser_forget_http_site", json!({ "host": 7 })).is_err());
    assert_eq!(h.ok("browser_forget_http_site", json!({ "host": "NAS.example" })), json!(true));
    assert!(h.ok("browser_trusted_http_sites", json!({})).as_array().unwrap().is_empty());
    assert!(h.service.trusted_http_sites().is_empty());
}

// ── packaging ──────────────────────────────────────────────────────────────

/// The layout the installer produces must be the one the app looks for.
///
/// `shipped_host` resolves the Native Messaging host as "`voltget-nm-host.exe`
/// beside my own executable", and a release build serves no browser without
/// it. Tauri puts an `externalBin` sidecar exactly there — so these two facts
/// have to keep agreeing, and this checks the real resolution against a real
/// directory rather than asserting a string.
#[test]
fn the_host_is_found_where_the_installer_puts_it() {
    let dir = std::env::temp_dir().join(format!("voltget-layout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // An install directory without the sidecar: nothing to serve browsers with.
    std::fs::write(dir.join("VoltGet.exe"), b"app").unwrap();
    assert_eq!(voltget_desktop::browser::host_in(&dir), None, "a host was found that is not there");

    // The layout Tauri produces: the sidecar next to the application.
    let host = dir.join("voltget-nm-host.exe");
    std::fs::write(&host, b"host").unwrap();
    assert_eq!(voltget_desktop::browser::host_in(&dir), Some(host));

    let _ = std::fs::remove_dir_all(&dir);
}

/// The bundle really declares the pieces browser integration needs.
///
/// Deleting `externalBin` or the extension resource from the Tauri config
/// produces an installer that runs fine and cannot talk to any browser, which
/// is precisely the failure this phase existed to fix.
#[test]
fn the_bundle_ships_the_host_and_the_extension() {
    let conf: serde_json::Value =
        serde_json::from_str(include_str!("../tauri.conf.json")).expect("tauri.conf.json parses");
    let bundle = &conf["bundle"];

    let sidecars = bundle["externalBin"].as_array().expect("externalBin is declared");
    assert!(
        sidecars.iter().any(|b| b.as_str().is_some_and(|p| p.ends_with("voltget-nm-host"))),
        "the native messaging host is not packaged: {sidecars:?}"
    );

    // Resolve the declared resource rather than matching its spelling. After a
    // move, a stale relative path is exactly how the extension stops being
    // packaged, and comparing strings would not notice.
    let resources = bundle["resources"].as_object().expect("resources are declared");
    let extension = resources
        .iter()
        .find(|(_, dest)| dest.as_str() == Some("extension/"))
        .map(|(src, _)| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(src))
        .unwrap_or_else(|| panic!("the browser extension is not packaged: {resources:?}"));
    assert!(
        extension.join("manifest.json").is_file(),
        "the packaged extension path does not resolve: {}",
        extension.display()
    );

    // Installed per machine (Program Files); the browser registration it
    // enables is still made per user, at run time, by each user's VoltGet.
    assert_eq!(bundle["windows"]["nsis"]["installMode"], "perMachine");
    // And uninstall has to take the registrations away again.
    assert_eq!(bundle["windows"]["nsis"]["installerHooks"], "installer/hooks.nsh");
    let hooks = include_str!("../installer/hooks.nsh");
    for key in [
        r"Software\Google\Chrome\NativeMessagingHosts\com.voltget.native",
        r"Software\Microsoft\Edge\NativeMessagingHosts\com.voltget.native",
        r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.voltget.native",
        r"Software\Mozilla\NativeMessagingHosts\com.voltget.native",
    ] {
        assert!(hooks.contains(key), "uninstall does not clean {key}");
    }

}
