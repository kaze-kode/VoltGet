// SPDX-License-Identifier: AGPL-3.0-only
//! Download lifecycle windows and Cancel All, through the real Tauri IPC path
//! and the real event pump, on Tauri's mock runtime.
//!
//! What is under test is the shell's part: which window exists for which
//! download, and that a window's life never changes the download's. What a
//! window then draws is the renderer's, tested there.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::test::{mock_builder, mock_context, noop_assets, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use voltget_app_api::{CoreConfig, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

use voltget_desktop::{bridge, lifecycle, prefs, AppCore};

type Rt = tauri::test::MockRuntime;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(905),
        ipv6_if_index: 905,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for lifecycle window tests".into(),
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
    app: tauri::App<Rt>,
    core: Arc<VoltGetCore>,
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
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-lifecycle-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        let core = Arc::new(VoltGetCore::start(cfg).await.unwrap());

        let app = mock_builder()
            .invoke_handler(bridge::handler())
            .build(mock_context(noop_assets()))
            .unwrap();
        bridge::forward_events(app.handle().clone(), core.clone());
        app.manage(AppCore(core.clone()));
        app.manage(prefs::AppPrefs(prefs::Prefs::load(&dir)));
        app.manage(lifecycle::AppLifecycle::default());
        let webview = WebviewWindowBuilder::new(&app, "main", WebviewUrl::default()).build().unwrap();
        Self { webview, app, core, _scratch: Scratch(dir) }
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
        self.invoke(cmd, args).unwrap_or_else(|e| panic!("{cmd} failed over IPC: {e}"))
    }

    fn set_pref(&self, patch: Value) {
        self.ok("ui_prefs_set", json!({ "patch": patch }));
    }

    fn create(&self, url: &str, start: bool) -> u64 {
        self.ok(
            "create_download",
            json!({ "request": {
                "url": url, "destination_dir": "", "file_name": "",
                "expected_sha256": null, "cookie": null, "referer": null,
                "policy": { "limit_bps": null, "interfaces": { "allowed": [], "exclude_metered": false }, "strict_resume": null },
                "start_immediately": start
            }}),
        )
        .as_u64()
        .unwrap()
    }

    fn state(&self, id: u64) -> String {
        self.ok("get_download", json!({ "id": id }))["summary"]["state"].as_str().unwrap().to_string()
    }

    async fn wait_state(&self, id: u64, want: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.state(id) != want {
            assert!(Instant::now() < deadline, "download {id} never became {want}; is {}", self.state(id));
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn window(&self, id: u64) -> Option<WebviewWindow<Rt>> {
        self.app.get_webview_window(&format!("progress-{id}"))
    }

    fn progress_windows(&self) -> usize {
        self.app.webview_windows().keys().filter(|l| l.starts_with("progress-")).count()
    }

    async fn wait_window(&self, id: u64) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.window(id).is_none() {
            assert!(Instant::now() < deadline, "no window opened for download {id}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// What the title bar's X does to a window that does not intercept it.
    /// Tauri's mock runtime does not unregister a destroyed window, so what
    /// this proves is that destroying the view reaches nothing in the Core;
    /// the window actually disappearing is checked in the running app.
    fn close(&self, id: u64) {
        self.window(id).expect("the window is open").destroy().unwrap();
    }

    fn open_progress(&self, id: u64) {
        self.ok("open_window", json!({ "request": { "kind": "progress", "download": id, "title": "x" } }));
    }
}

fn slow(size: usize, bps: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size));
    b.throttle_bps = Some(bps);
    b
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_progress_window_per_download_and_closing_it_leaves_the_download_running() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(8 * 1024 * 1024, 256 * 1024)).await.unwrap();
    let id = h.create(&origin.file_url(), true);
    h.ok("lifecycle_watch", json!({ "id": id }));
    h.wait_window(id).await;

    // Asking again, from anywhere, focuses the same window.
    h.open_progress(id);
    h.ok("lifecycle_watch", json!({ "id": id }));
    h.open_progress(id);
    assert_eq!(h.progress_windows(), 1);

    // X closes the view only.
    let before = h.ok("get_download", json!({ "id": id }))["summary"]["downloaded_bytes"].as_u64().unwrap();
    h.close(id);
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(h.state(id), "downloading", "closing the window neither pauses nor cancels");
    let after = h.ok("get_download", json!({ "id": id }))["summary"]["downloaded_bytes"].as_u64().unwrap();
    assert!(after > before, "still transferring: {before} → {after}");
    h.ok("pause_download", json!({ "id": id }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_progress_window_is_kept_through_completion() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(512 * 1024, 512 * 1024)).await.unwrap();
    let id = h.create(&origin.file_url(), true);
    h.ok("lifecycle_watch", json!({ "id": id }));
    h.wait_window(id).await;
    let first = h.window(id).unwrap();
    h.wait_state(id, "completed").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The same window, not a second one: it turns into the completion view.
    assert_eq!(h.progress_windows(), 1);
    assert_eq!(h.window(id).unwrap().label(), first.label());
}

/// A download with no window open when it finishes — its Progress window
/// closed, or never opened because a queue started it — gets a completion
/// window when that setting is on, and none when it is off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_finishing_with_no_window_open_gets_a_completion_window_if_wanted() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(1024 * 1024, 512 * 1024)).await.unwrap();

    let id = h.create(&origin.url("/a.bin"), true);
    h.wait_state(id, "downloading").await;
    assert!(h.window(id).is_none(), "not watched: no Progress window");
    h.wait_state(id, "completed").await;
    h.wait_window(id).await;
    assert_eq!(h.progress_windows(), 1);

    h.set_pref(json!({ "showCompletionWindow": false }));
    let quiet = h.create(&origin.url("/b.bin"), true);
    h.wait_state(quiet, "completed").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(h.window(quiet).is_none(), "completion windows are off");
    assert_eq!(h.progress_windows(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_progress_setting_off_opens_no_window() {
    let h = Harness::start().await;
    h.set_pref(json!({ "showProgressWindow": false }));
    let origin = TestOrigin::start(slow(4 * 1024 * 1024, 256 * 1024)).await.unwrap();
    let id = h.create(&origin.file_url(), true);
    h.ok("lifecycle_watch", json!({ "id": id }));
    h.wait_state(id, "downloading").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.progress_windows(), 0);
    // Asked for explicitly, it still opens.
    h.open_progress(id);
    assert_eq!(h.progress_windows(), 1);
    h.ok("pause_download", json!({ "id": id }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_waiting_to_start_gets_its_window_only_when_it_transfers() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(4 * 1024 * 1024, 256 * 1024)).await.unwrap();
    // Download Later: nothing, and no window.
    let later = h.create(&origin.url("/later.bin"), false);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.progress_windows(), 0);

    // Started by hand while its queue is stopped: wanted, still waiting, no
    // window yet.
    h.ok("stop_queue", json!({ "id": 1 }));
    h.ok("start_download", json!({ "id": later }));
    h.ok("lifecycle_watch", json!({ "id": later }));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(h.state(later), "queued");
    assert!(h.window(later).is_none(), "no window before it transfers");

    // The queue starts: it transfers, and its window opens.
    h.ok("start_queue", json!({ "id": 1 }));
    h.wait_window(later).await;
    h.ok("pause_download", json!({ "id": later }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_all_is_decided_by_the_core_and_keeps_the_windows_it_affects() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(8 * 1024 * 1024, 256 * 1024)).await.unwrap();
    let a = h.create(&origin.url("/a.bin"), true);
    let b = h.create(&origin.url("/b.bin"), true);
    let later = h.create(&origin.url("/later.bin"), false);
    for id in [a, b] {
        h.ok("lifecycle_watch", json!({ "id": id }));
        h.wait_window(id).await;
    }
    let mut candidates: Vec<u64> = serde_json::from_value(h.ok("cancel_all_candidates", json!({}))).unwrap();
    candidates.sort();
    assert_eq!(candidates, vec![a, b]);

    let n = h.ok("cancel_all", json!({ "ids": [a, b, later] }));
    assert_eq!(n, json!(2));
    h.wait_state(a, "cancelled").await;
    h.wait_state(b, "cancelled").await;
    assert_eq!(h.state(later), "queued", "Download Later is not active");
    // The windows are still there, showing the Core's Cancelled state; the
    // renderer closes them itself after saying so.
    assert_eq!(h.progress_windows(), 2);
    // A bad argument is refused by the bridge, not guessed at.
    assert!(h.invoke("cancel_all", json!({ "ids": "all" })).is_err());
}

/// How many downloads the native question was told were running, for the
/// tests below; `stop_without_page` takes a plain function.
static ASKED_RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn answer_exit(running: usize) -> bool {
    ASKED_RUNNING.store(running, std::sync::atomic::Ordering::SeqCst);
    true
}

fn answer_stay(running: usize) -> bool {
    ASKED_RUNNING.store(running, std::sync::atomic::Ordering::SeqCst);
    false
}

/// GUI-049: a tray Exit the main page never answers. The shell asks once,
/// with the number running, then stops the Core within what is left of the
/// 3 s budget after the page's turn; the Core's state survives, and the
/// download comes back paused with the bytes it had.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_exit_the_page_does_not_answer_keeps_the_cores_state() {
    use voltget_desktop::tray::{stop_without_page, EXIT_ANSWER, EXIT_BUDGET};
    use voltget_app_api::{DownloadId, DownloadState};

    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(8 * 1024 * 1024, 256 * 1024)).await.unwrap();
    let id = h.create(&origin.file_url(), true);
    h.wait_state(id, "downloading").await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.ok("get_download", json!({ "id": id }))["summary"]["downloaded_bytes"].as_u64().unwrap() == 0 {
        assert!(Instant::now() < deadline, "no progress to keep");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let started = Instant::now();
    assert!(stop_without_page(h.app.handle(), answer_exit).await, "Yes exits");
    let took = started.elapsed();
    assert_eq!(ASKED_RUNNING.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(took < EXIT_BUDGET - EXIT_ANSWER, "the shell's exit took {took:?}, more than what the page's turn leaves");
    let kept = h.core.get_download(DownloadId(id)).await.unwrap().summary.downloaded_bytes;
    assert!(kept > 0);

    let dir = h._scratch.0.clone();
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    let reopened = VoltGetCore::start(cfg).await.unwrap();
    let back = reopened.get_download(DownloadId(id)).await.expect("the download survives the exit").summary;
    assert_eq!(back.state, DownloadState::Paused, "a running download comes back paused, to resume");
    assert_eq!(back.downloaded_bytes, kept, "with the bytes it had");
    reopened.shutdown().await.unwrap();
}

/// No on the native question: VoltGet stays, and nothing was stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn staying_after_the_native_question_changes_nothing() {
    use voltget_desktop::tray::stop_without_page;

    let h = Harness::start().await;
    let origin = TestOrigin::start(slow(8 * 1024 * 1024, 256 * 1024)).await.unwrap();
    let id = h.create(&origin.file_url(), true);
    h.wait_state(id, "downloading").await;
    assert!(!stop_without_page(h.app.handle(), answer_stay).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.state(id), "downloading");
    h.ok("pause_download", json!({ "id": id }));
}
