// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's own Open, gated by the malware scan, through the real IPC path
//! on Tauri's mock runtime, with a scripted scanner.
//!
//! Nothing here opens a file: every allowed case is a file that has been
//! removed after its scan, so an Open that got past the gate ends at
//! "missing_file" instead of launching anything.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::test::{mock_builder, mock_context, noop_assets, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use voltget_app_api::{CoreConfig, DownloadId, InterfaceSource, ScanState, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_desktop::{bridge, AppCore};
use voltget_scan::testing::{FakeScanner, Step};
use voltget_scan::{Fault, Verdict};

type Rt = tauri::test::MockRuntime;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(934),
        ipv6_if_index: 934,
        name: "TestLink".into(),
        description: "synthetic adapter".into(),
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

struct Scratch(std::path::PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

struct Harness {
    webview: WebviewWindow<Rt>,
    _app: tauri::App<Rt>,
    core: Arc<VoltGetCore>,
    dir: Scratch,
}

impl Harness {
    async fn start(tag: &str, scanner: FakeScanner) -> Self {
        let dir = std::env::temp_dir().join(format!("voltget-scan-gate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        cfg.schedule_ticks = false;
        cfg.scanner = Some(Arc::new(scanner));
        let core = Arc::new(VoltGetCore::start(cfg).await.unwrap());
        let app = mock_builder().invoke_handler(bridge::handler()).build(mock_context(noop_assets())).unwrap();
        app.manage(AppCore(core.clone()));
        let webview = WebviewWindowBuilder::new(&app, "main", WebviewUrl::default()).build().unwrap();
        Self { webview, _app: app, core, dir: Scratch(dir) }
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

    async fn finished(&self, name: &str) -> (DownloadId, std::path::PathBuf) {
        let path = self.dir.0.join("downloads").join(name);
        std::fs::write(&path, b"harmless").unwrap();
        (self.core.complete_for_test(&path).await, path)
    }

    async fn until(&self, id: DownloadId, want: ScanState) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.core.get_download(id).await.unwrap().summary.scan.map(|s| s.state) != Some(want) {
            assert!(Instant::now() < deadline, "never reached {want:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn open(&self, id: DownloadId, confirmed: Option<bool>) -> String {
        match self.invoke("open_download", json!({ "id": id.0, "confirmed": confirmed })) {
            Ok(_) => "opened".into(),
            Err(e) => e["kind"].as_str().unwrap_or("?").to_string(),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn open_waits_for_the_scan() {
    let scanner = FakeScanner::default();
    scanner.otherwise(Step::after(Verdict::Clean, Duration::from_millis(400)));
    let h = Harness::start("scanning", scanner).await;
    let (id, path) = h.finished("setup.exe").await;
    h.until(id, ScanState::Scanning).await;
    assert_eq!(h.open(id, None), "scan_pending");
    assert_eq!(h.open(id, Some(true)), "scan_pending", "no way round a scan in progress");
    h.until(id, ScanState::Clean).await;
    std::fs::remove_file(&path).unwrap();
    // Past the gate (the file was removed so nothing is launched). A file
    // gone since its clean scan has changed: the user decides.
    assert_eq!(h.open(id, None), "scan_decision");
    h.core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_threat_is_never_opened_by_voltget() {
    let h = Harness::start("threat", FakeScanner::always(Verdict::Threat { name: None, removed: false })).await;
    let (id, _) = h.finished("bad.exe").await;
    h.until(id, ScanState::Threat).await;
    assert_eq!(h.open(id, None), "threat_detected");
    assert_eq!(h.open(id, Some(true)), "threat_detected", "no Run anyway");
    h.core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn no_verdict_needs_the_users_decision() {
    let h = Harness::start("failed", FakeScanner::always(Verdict::Failed(Fault::Timeout))).await;
    let (id, path) = h.finished("big.iso").await;
    h.until(id, ScanState::Failed).await;
    assert_eq!(h.open(id, None), "scan_decision");
    std::fs::remove_file(&path).unwrap();
    assert_eq!(h.open(id, Some(true)), "missing_file", "the user's decision gets past the gate");
    h.core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn scan_commands_are_wired() {
    let h = Harness::start("commands", FakeScanner::always(Verdict::Failed(Fault::AccessDenied))).await;
    let (id, _) = h.finished("f.bin").await;
    h.until(id, ScanState::Failed).await;
    h.invoke("rescan_download", json!({ "id": id.0 })).unwrap();
    h.until(id, ScanState::Failed).await;
    let snap = h.invoke("get_snapshot", json!({})).unwrap();
    assert_eq!(snap["settings"]["scan"]["enabled"], true);
    assert_eq!(snap["settings"]["scan"]["scanner_available"], true);
    h.invoke("set_scan_settings", json!({ "settings": { "enabled": false, "scan_extracted": true } })).unwrap();
    let snap = h.invoke("get_snapshot", json!({})).unwrap();
    assert_eq!(snap["settings"]["scan"]["enabled"], false);
    h.core.shutdown().await.unwrap();
}
