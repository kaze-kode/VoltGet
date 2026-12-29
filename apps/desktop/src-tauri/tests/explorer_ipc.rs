// SPDX-License-Identifier: AGPL-3.0-only
//! The Cloud File Explorer through the **real Tauri IPC path**: command names,
//! argument casing, structured errors, events, and the shell's own rule that
//! no local path to upload ever comes from the page (a drop is uploaded by a
//! single-use token, from the window it was dropped on, only).
//!
//! The account is `voltget_cloud::testing::FakeCloud`'s WebDAV server (in
//! memory, a model of the protocol); the shell, the bridge and the Core are
//! the real ones.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::test::{mock_builder, mock_context, noop_assets, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{Listener, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use voltget_app_api::{CoreConfig, InterfaceSource, VoltGetCore};
use voltget_cloud::testing::{self, FakeCloud};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_desktop::explorer::Drops;
use voltget_desktop::{bridge, AppCore, DialogProbes};

type Rt = tauri::test::MockRuntime;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(931),
        ipv6_if_index: 931,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for explorer IPC tests".into(),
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

struct Harness {
    explorer: WebviewWindow<Rt>,
    main: WebviewWindow<Rt>,
    core: Arc<VoltGetCore>,
    fake: Arc<FakeCloud>,
    dir: PathBuf,
    _app: tauri::App<Rt>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let core = self.core.clone();
        tokio::task::block_in_place(|| {
            let _ = tokio::runtime::Handle::current().block_on(core.shutdown());
        });
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Harness {
    async fn start(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("voltget-explorer-ipc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let fake = Arc::new(FakeCloud::new());
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        cfg.network_probe = Some(Arc::new(|| true));
        cfg.cloud_transport = Some(fake.clone());
        cfg.cloud_endpoints = Some(testing::endpoints());
        let core = Arc::new(VoltGetCore::start(cfg).await.expect("core starts"));
        let app = mock_builder().invoke_handler(bridge::handler()).manage(DialogProbes::default()).manage(Drops::default()).build(mock_context(noop_assets())).expect("mock app");
        bridge::forward_events(app.handle().clone(), core.clone());
        app.manage(AppCore(core.clone()));
        let main = WebviewWindowBuilder::new(&app, "main", WebviewUrl::default()).build().unwrap();
        let explorer = WebviewWindowBuilder::new(&app, "cloud-explorer", WebviewUrl::default()).build().unwrap();
        Self { explorer, main, core, fake, dir, _app: app }
    }

    fn invoke(w: &WebviewWindow<Rt>, cmd: &str, args: Value) -> Result<Value, Value> {
        let request = InvokeRequest {
            cmd: cmd.into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: "http://tauri.localhost".parse().unwrap(),
            body: args.into(),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.to_string(),
        };
        tauri::test::get_ipc_response(w, request).map(|b| b.deserialize::<Value>().expect("JSON"))
    }

    fn ok(&self, cmd: &str, args: Value) -> Value {
        Self::invoke(&self.explorer, cmd, args).unwrap_or_else(|e| panic!("{cmd} failed over IPC: {e}"))
    }

    fn err(&self, cmd: &str, args: Value) -> Value {
        Self::invoke(&self.explorer, cmd, args).expect_err(cmd)
    }

    fn account(&self) -> u64 {
        self.ok(
            "cloud_add_destination",
            json!({ "input": { "label": "NAS", "target": { "provider": "webdav", "endpoint": testing::DAV_ENDPOINT, "folder": "", "private_network": false }, "conflict": "keep_both" }, "secret": { "kind": "webdav_password", "username": testing::DAV_USER, "password": testing::DAV_PASSWORD }, "id": null }),
        )
        .as_u64()
        .expect("an id")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn browsing_and_changes_cross_the_bridge_with_their_names_and_errors() {
    let h = Harness::start("browse").await;
    h.fake.with_ext(|e| {
        e.dav_dirs.insert("dav.fake/dav/Docs/".into());
        e.dav_files.insert("dav.fake/dav/Docs/a – é.txt".into(), b"hello".to_vec());
    });
    let id = h.account();
    let acct = h.ok("cloud_explorer_open", json!({ "destination": id }));
    assert_eq!(acct["capabilities"]["kind"], "webdav");
    assert_eq!(acct["capabilities"]["search"], false);
    let l = h.ok("cloud_explorer_list", json!({ "destination": id, "path": ["Docs"], "op": 1 }));
    assert_eq!(l["items"][0]["name"], "a – é.txt");
    assert_eq!(l["items"][0]["permissions"]["move"], true, "the field is `move` on the wire");
    assert_eq!(h.ok("cloud_explorer_mkdir", json!({ "destination": id, "parent": ["Docs"], "name": "New" })), json!(["Docs", "New"]));
    assert_eq!(h.ok("cloud_explorer_rename", json!({ "destination": id, "path": ["Docs", "New"], "folder": true, "name": "Renamed" })), json!(["Docs", "Renamed"]));
    let moved = h.ok("cloud_explorer_move", json!({ "destination": id, "items": [{ "path": ["Docs", "a – é.txt"], "folder": false }], "into": ["Docs", "Renamed"], "op": 2 }));
    assert_eq!(moved[0]["ok"], true);
    let deleted = h.ok("cloud_explorer_delete", json!({ "destination": id, "items": [{ "path": ["Docs", "Renamed"], "folder": true }], "op": 3 }));
    assert_eq!(deleted[0]["ok"], true);
    // Structured errors: the explorer's codes are the error's kind.
    let e = h.err("cloud_explorer_list", json!({ "destination": id, "path": [".."] }));
    assert_eq!(e["kind"], "invalid_name");
    let e = h.err("cloud_explorer_search", json!({ "destination": id, "under": [], "query": "a" }));
    assert_eq!(e["kind"], "unsupported");
    let e = h.err("cloud_explorer_open", json!({ "destination": 999 }));
    assert_eq!(e["kind"], "not_found");
    assert_eq!(h.ok("cloud_explorer_cancel", json!({ "op": 77 })), json!(false), "nothing to cancel");
    // Downloads need a folder on this computer named in full.
    let e = h.err("cloud_explorer_download", json!({ "destination": id, "items": [], "localDir": "relative", "op": null }));
    assert_eq!(e["kind"], "invalid_name");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_command_takes_a_local_path_to_upload_and_a_drop_is_single_use_and_its_windows_own() {
    let h = Harness::start("drop").await;
    let id = h.account();
    // There is no command that uploads paths the page names.
    let e = h.err("cloud_explorer_upload", json!({ "destination": id, "folder": [], "local": ["C:\\Windows\\win.ini"], "conflict": "keep_both" }));
    assert!(e.to_string().to_lowercase().contains("not found") || e.to_string().contains("cloud_explorer_upload"), "{e}");
    // A file Windows dropped on the explorer window.
    let local = h.dir.join("dropped – é.bin");
    std::fs::write(&local, vec![7u8; 4096]).unwrap();
    let token = h.explorer.state::<Drops>().hold("cloud-explorer", vec![local.clone()]);
    // Another window cannot use it.
    let e = Harness::invoke(&h.main, "cloud_explorer_upload_dropped", json!({ "token": token, "destination": id, "folder": [], "conflict": "keep_both" })).expect_err("another window");
    assert_eq!(e["kind"], "invalid_request");
    // That refusal used it up: a drop is good for one try, from its window.
    let token = h.explorer.state::<Drops>().hold("cloud-explorer", vec![local.clone()]);
    let events = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let sink = events.clone();
    h.explorer.listen_any("voltget://cloud_transfer", move |ev| {
        if let Ok(v) = serde_json::from_str::<Value>(ev.payload()) {
            sink.lock().unwrap().push(v);
        }
    });
    let q = h.ok("cloud_explorer_upload_dropped", json!({ "token": token, "destination": id, "folder": [], "conflict": "keep_both" }));
    assert_eq!(q["queued"].as_array().map(Vec::len), Some(1));
    let e = h.err("cloud_explorer_upload_dropped", json!({ "token": token, "destination": id, "folder": [], "conflict": "keep_both" }));
    assert_eq!(e["kind"], "invalid_request", "single use");
    // It uploads, and the window hears it as it goes.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let t = h.ok("cloud_explorer_transfers", json!({}));
        if t[0]["state"] == "completed" {
            assert_eq!(t[0]["sent"], 4096);
            break;
        }
        assert!(Instant::now() < deadline, "upload did not finish: {t}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h.fake.dav_file("dav.fake/dav/dropped – é.bin").map(|b| b.len()), Some(4096));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let seen = events.lock().unwrap().clone();
    assert!(seen.iter().any(|e| e["event"] == "cloud_transfer" && e["state"] == "completed"), "{seen:?}");
    assert_eq!(h.ok("cloud_explorer_clear_transfers", json!({ "destination": id })), json!(1));
}
