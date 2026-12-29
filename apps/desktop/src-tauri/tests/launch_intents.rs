// SPDX-License-Identifier: AGPL-3.0-only
//! Launches from Windows (`--magnet`, `--torrent-file`), through the real
//! router and the real IPC the Torrent window uses, on Tauri's mock runtime.
//!
//! `launch::route` is exactly what the single-instance callback calls with a
//! second launch's arguments, so "a second launch" here is that call; the
//! plugin's own window message is Windows' and is covered by the real QA.

use serde_json::{json, Value};
use tauri::test::{mock_builder, mock_context, noop_assets, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use voltget_desktop::{bridge, launch, protocol, windows};

type Rt = tauri::test::MockRuntime;

const HASH: &str = "4d479660992273955aa9d4dd047eb04f80164d9a";
const EXE: &str = r"C:\Program Files\VoltGet\VoltGet.exe";

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("voltget-launch-ipc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

fn app() -> (tauri::App<Rt>, WebviewWindow<Rt>) {
    let app = mock_builder()
        .manage(launch::Intents::default())
        .invoke_handler(bridge::handler())
        .build(mock_context(noop_assets()))
        .unwrap();
    let main = WebviewWindowBuilder::new(&app, windows::MAIN, WebviewUrl::default()).build().unwrap();
    (app, main)
}

fn invoke(webview: &WebviewWindow<Rt>, cmd: &str, args: Value) -> Value {
    let request = InvokeRequest {
        cmd: cmd.into(),
        callback: tauri::ipc::CallbackFn(0),
        error: tauri::ipc::CallbackFn(1),
        url: "http://tauri.localhost".parse().unwrap(),
        body: args.into(),
        headers: Default::default(),
        invoke_key: INVOKE_KEY.to_string(),
    };
    tauri::test::get_ipc_response(webview, request)
        .map(|b| b.deserialize::<Value>().unwrap())
        .unwrap_or_else(|e| panic!("{cmd} failed over IPC: {e}"))
}

fn argv(flag: &str, value: &str) -> Vec<String> {
    vec![EXE.to_string(), flag.to_string(), value.to_string()]
}

fn torrent_windows(app: &tauri::App<Rt>) -> usize {
    app.webview_windows().keys().filter(|l| l.as_str() == windows::TORRENT).count()
}

/// A launch Windows delivers while VoltGet is still starting waits for the
/// app, and is not lost.
#[test]
fn a_launch_before_the_app_is_ready_is_shown_once_it_is() {
    let (app, main) = app();
    let magnet = format!("magnet:?xt=urn:btih:{HASH}&dn=Early");
    launch::route(app.handle(), &argv(protocol::MAGNET_FLAG, &magnet));
    assert_eq!(torrent_windows(&app), 0, "no window before setup has finished");
    launch::ready(app.handle());
    assert_eq!(torrent_windows(&app), 1);
    let next = invoke(&main, "launch_next_intent", json!({}));
    assert_eq!(next["magnet"], magnet);
    assert_eq!(next["waiting"], 0);
    assert_eq!(invoke(&main, "launch_next_intent", json!({})), Value::Null);
}

/// Several arriving together — five `.torrent` files opened at once from
/// Explorer, a magnet clicked meanwhile — are kept in order in one window.
#[test]
fn several_launches_share_one_window_and_keep_their_order() {
    let (app, main) = app();
    launch::ready(app.handle());
    let dir = scratch("order");
    let mut expected = Vec::new();
    for name in ["a (1).torrent", "b & c.torrent", "ملف.torrent"] {
        let p = dir.0.join(name);
        std::fs::write(&p, b"d4:infod4:name1:aee").unwrap();
        let p = p.to_string_lossy().into_owned();
        launch::route(app.handle(), &argv(protocol::TORRENT_FLAG, &p));
        expected.push(json!({ "magnet": null, "path": p }));
    }
    let magnet = format!("magnet:?xt=urn:btih:{HASH}");
    launch::route(app.handle(), &argv(protocol::MAGNET_FLAG, &magnet));
    expected.push(json!({ "magnet": magnet, "path": null }));

    assert_eq!(torrent_windows(&app), 1, "one Torrent window, however many launches");
    assert_eq!(app.webview_windows().len(), 2, "main and Torrent, nothing else");
    assert_eq!(invoke(&main, "launch_waiting", json!({})), 4);
    for (i, want) in expected.iter().enumerate() {
        let next = invoke(&main, "launch_next_intent", json!({}));
        assert_eq!(next["magnet"], want["magnet"]);
        assert_eq!(next["path"], want["path"]);
        assert_eq!(next["waiting"], expected.len() - i - 1);
    }
}

/// Found live: a torrent that arrived while the Torrent window was closing
/// went down with it. Now it waits, and the window comes back for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_that_arrives_while_the_window_closes_brings_it_back() {
    let (app, main) = app();
    launch::ready(app.handle());
    let magnet = format!("magnet:?xt=urn:btih:{HASH}&dn=Late");
    launch::route(app.handle(), &argv(protocol::MAGNET_FLAG, &magnet));
    assert_eq!(torrent_windows(&app), 1);
    // The window takes it, the user cancels, and it closes; meanwhile the
    // next arrives and is only queued (the closing window no longer takes).
    assert_eq!(invoke(&main, "launch_next_intent", json!({}))["magnet"], magnet);
    let late = format!("magnet:?xt=urn:btih:{HASH}&dn=Later");
    launch::route(app.handle(), &argv(protocol::MAGNET_FLAG, &late));
    // (The mock runtime keeps a destroyed window listed, so what is checked
    // here is the queue and that a window is there for it; the real
    // destruction is exercised on the desktop.)
    app.get_webview_window(windows::TORRENT).unwrap().destroy().unwrap();
    launch::torrent_window_closed(app.handle()).await;
    assert_eq!(torrent_windows(&app), 1, "a Torrent window for the torrent still waiting");
    assert_eq!(invoke(&main, "launch_next_intent", json!({}))["magnet"], late, "not lost with the window");

    // Closed with nothing waiting: nothing to come back for, and no wait.
    let started = std::time::Instant::now();
    launch::torrent_window_closed(app.handle()).await;
    assert!(started.elapsed() < std::time::Duration::from_millis(20));
    assert_eq!(invoke(&main, "launch_waiting", json!({})), 0);
}

/// A refused launch opens nothing and queues nothing.
#[test]
fn a_refused_launch_opens_nothing() {
    let (app, main) = app();
    launch::ready(app.handle());
    for args in [
        argv(protocol::MAGNET_FLAG, "calc.exe"),
        argv(protocol::MAGNET_FLAG, &format!("magnet:?xt=urn:btih:{HASH}\" --startup \"")),
        argv(protocol::TORRENT_FLAG, r"C:\nowhere\missing.torrent"),
        vec![EXE.into(), protocol::MAGNET_FLAG.into()],
    ] {
        launch::route(app.handle(), &args);
    }
    assert_eq!(app.webview_windows().len(), 1, "only main");
    assert_eq!(invoke(&main, "launch_waiting", json!({})), 0);
}

/// The Options page's commands answer over IPC. What they write is tested
/// against a scratch key in `protocol`; here only that they are wired and
/// that a development build refuses to register.
#[test]
fn the_windows_integration_commands_are_wired() {
    let (_app, main) = app();
    let status = invoke(&main, "windows_integration_get", json!({}));
    for a in ["magnet", "torrent"] {
        assert!(status[a]["state"].is_string(), "{status}");
        assert!(status[a]["default"].is_boolean(), "{status}");
    }
    if cfg!(debug_assertions) && std::env::var_os("VOLTGET_DEV_SHELL_REGISTER").is_none() {
        assert_eq!(status["available"], false);
        assert_eq!(status["refusal"], "development_build");
    }
}
