// SPDX-License-Identifier: AGPL-3.0-only
//! A spare Progress window's whole life, through the real IPC path on
//! Tauri's mock runtime: made hidden, its page says it is ready, the next
//! download's window is that spare (shown, under the spare's label), the
//! download is sent to that window and to no other, a page that starts again
//! is given its download back, and a window that goes leaves room for the
//! next spare.
//!
//! What the page then draws is the renderer's (`fidelityPass.test.tsx`).
//! The real app is checked by the MP3 lifecycle run (debug and release).

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tauri::test::{mock_builder, mock_context, noop_assets, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{Listener, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use voltget_desktop::windows::{self, ProgressPool, WindowKind, EV_PROGRESS_TARGET};
use voltget_desktop::bridge;

type Rt = tauri::test::MockRuntime;

fn app() -> (tauri::App<Rt>, WebviewWindow<Rt>) {
    let app = mock_builder().invoke_handler(bridge::handler()).build(mock_context(noop_assets())).unwrap();
    app.manage(ProgressPool::default());
    let main = WebviewWindowBuilder::new(&app, windows::MAIN, WebviewUrl::default()).build().unwrap();
    (app, main)
}

/// A command sent by the page in `from`, as the renderer sends it.
fn invoke(from: &WebviewWindow<Rt>, cmd: &str, args: Value) -> Value {
    let request = InvokeRequest {
        cmd: cmd.into(),
        callback: tauri::ipc::CallbackFn(0),
        error: tauri::ipc::CallbackFn(1),
        url: "http://tauri.localhost".parse().unwrap(),
        body: args.into(),
        headers: Default::default(),
        invoke_key: INVOKE_KEY.to_string(),
    };
    tauri::test::get_ipc_response(from, request)
        .map(|b| b.deserialize::<Value>().unwrap())
        .unwrap_or_else(|e| panic!("{cmd} failed over IPC: {e}"))
}

/// The downloads a window has been sent, by an event addressed to it.
fn targets_of(w: &WebviewWindow<Rt>) -> Arc<Mutex<Vec<u64>>> {
    let got: Arc<Mutex<Vec<u64>>> = Arc::default();
    let sink = got.clone();
    w.listen(EV_PROGRESS_TARGET, move |e| {
        let v: Value = serde_json::from_str(e.payload()).unwrap();
        sink.lock().unwrap().push(v["download"].as_u64().unwrap());
    });
    got
}

fn pool_download(app: &tauri::App<Rt>, label: &str) -> Option<u64> {
    windows::window_download(app.handle(), label)
}

#[test]
fn a_spare_is_made_readied_adopted_shown_addressed_alone_and_recycled() {
    let (app, _main) = app();
    let h = app.handle();

    // Made, hidden, and not yet anyone's.
    let first = windows::spare_now(h).expect("a spare is made");
    let spare = app.get_webview_window(&first).unwrap();
    assert!(first.starts_with("progress-s"), "{first}");
    assert_eq!(pool_download(&app, &first), None);
    let first_got = targets_of(&spare);

    // Not ready yet: the next download's window is made the ordinary way.
    windows::open(h, WindowKind::Progress, Some(1), "one.bin", None, true).unwrap();
    assert!(app.get_webview_window("progress-1").is_some(), "no spare was ready: an ordinary window");
    assert!(first_got.lock().unwrap().is_empty(), "the spare was given nothing");

    // Its page says it is ready, over IPC, as `main.tsx` does.
    assert_eq!(invoke(&spare, "progress_spare_ready", json!({})), Value::Null, "a fresh spare has no download");

    // The next download takes it: no window of its own label, the spare's
    // label shows it, and the download is sent to that window.
    windows::open(h, WindowKind::Progress, Some(2), "two.bin", None, true).unwrap();
    assert!(app.get_webview_window("progress-2").is_none(), "the spare was used, not a new window");
    assert_eq!(windows::progress_window(h, 2).map(|w| w.label().to_string()), Some(first.clone()));
    assert_eq!(pool_download(&app, &first), Some(2));
    assert!(spare.is_visible().unwrap_or(true), "the adopted spare is shown");
    assert_eq!(*first_got.lock().unwrap(), vec![2], "the spare was told its download, once");

    // Opening download 2's window again brings this one forward; nothing new.
    windows::open(h, WindowKind::Progress, Some(2), "two.bin", None, true).unwrap();
    assert_eq!(*first_got.lock().unwrap(), vec![2]);

    // A second spare, taken by download 3: the first former spare hears
    // nothing of it (the historical bug: every former spare took it).
    let second = windows::spare_now(h).expect("the next spare");
    assert_ne!(second, first);
    let second_w = app.get_webview_window(&second).unwrap();
    let second_got = targets_of(&second_w);
    invoke(&second_w, "progress_spare_ready", json!({}));
    windows::open(h, WindowKind::Progress, Some(3), "three.bin", None, true).unwrap();
    assert_eq!(*second_got.lock().unwrap(), vec![3]);
    assert_eq!(*first_got.lock().unwrap(), vec![2], "a former spare never hears another's download");
    assert_eq!(pool_download(&app, &first), Some(2));
    assert_eq!(pool_download(&app, &second), Some(3));

    // The first one's page starts again: it is given its download back.
    assert_eq!(invoke(&spare, "progress_spare_ready", json!({})), json!(2));

    // It goes (closed, or its download removed): the pool forgets it, and a
    // new spare can be made and taken.
    spare.destroy().unwrap();
    windows::window_gone(h, &first);
    assert_eq!(windows::progress_window(h, 2).map(|w| w.label().to_string()), None);
    let third = windows::spare_now(h).expect("room for a new spare");
    let third_w = app.get_webview_window(&third).unwrap();
    invoke(&third_w, "progress_spare_ready", json!({}));
    windows::open(h, WindowKind::Progress, Some(4), "four.bin", None, true).unwrap();
    assert_eq!(windows::progress_window(h, 4).map(|w| w.label().to_string()), Some(third));
}

/// A spare is a whole renderer: only a transfer with no window of its own
/// reserves one. A download whose Add window became its Progress window
/// (GUI-018), or that has its window, asks for nothing.
#[test]
fn only_a_download_without_its_own_window_reserves_a_spare() {
    let (app, _main) = app();
    let h = app.handle();
    let spare = |app: &tauri::App<Rt>| app.state::<ProgressPool>().0.lock().unwrap().spare().map(str::to_string);
    windows::open(h, WindowKind::Progress, Some(5), "five.bin", None, true).unwrap();
    windows::want_spare(h, 5);
    assert_eq!(spare(&app), None, "download 5 shows in its own window");
    windows::want_spare(h, 6);
    assert!(spare(&app).is_some(), "download 6 has no window: a spare is reserved for it");
}

#[test]
fn a_window_that_must_not_take_the_keyboard_never_uses_a_spare() {
    let (app, _main) = app();
    let h = app.handle();
    let label = windows::spare_now(h).unwrap();
    let w = app.get_webview_window(&label).unwrap();
    invoke(&w, "progress_spare_ready", json!({}));
    // A completion window opening quietly behind a burst: made the ordinary
    // way, the spare kept for the next one that may take focus.
    windows::open(h, WindowKind::Progress, Some(7), "seven.bin", None, false).unwrap();
    assert!(app.get_webview_window("progress-7").is_some());
    assert_eq!(pool_download(&app, &label), None, "the spare is still free");
}
