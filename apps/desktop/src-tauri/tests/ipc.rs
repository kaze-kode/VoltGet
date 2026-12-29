// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end tests through the **real Tauri IPC path**.
//!
//! These exist because a passing Core test proves the Core works, not that the
//! bridge does. Everything here goes through `get_ipc_response`, which is the
//! same dispatch, deserialisation and serialisation the webview uses: command
//! name lookup, argument decoding from JSON, managed-state resolution, and the
//! response encoding React receives. A typo in a command name or a mismatched
//! argument casing fails here and would not fail a Core test.
//!
//! The origin is the in-process misbehaving test server and the adapter list
//! is pinned, so results do not depend on this machine's network.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use tauri::test::{mock_builder, mock_context, noop_assets, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{Listener, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use voltget_app_api::{CoreConfig, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

use voltget_desktop::windows::{self, ProgressPool};
use voltget_desktop::{bridge, AppCore, DialogProbes};

type Rt = tauri::test::MockRuntime;

/// A synthetic adapter sourcing from loopback. Real socket binding, but it
/// says nothing about physical links and nothing here claims otherwise.
fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(901),
        ipv6_if_index: 901,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for Tauri IPC tests".into(),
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
    webview: WebviewWindow<Rt>,
    core: Arc<VoltGetCore>,
    dir: PathBuf,
    // Kept so the app outlives the webview.
    _app: tauri::App<Rt>,
    /// Set only for the harness that owns the directory; a relaunch harness
    /// sharing another one's state leaves it to the first.
    ///
    /// Last field on purpose: fields are dropped in declaration order, so
    /// the app and the Core it manages are gone — and their state file
    /// closed — before this removes the directory. A `Drop` on the harness
    /// itself runs *before* its fields and would always lose that race on
    /// Windows.
    _scratch: Option<Scratch>,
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

struct Scratch(PathBuf);

/// A name no other test in this process has. The clock alone was not one:
/// Windows' ticks every 100 ns, two tests starting together could share a
/// folder, and one test's cleanup then pulled the other's state and
/// downloads out from under it (seen as "state store: Access is denied" and
/// "The system cannot find the path specified" in full-suite runs).
fn unique() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Harness {
    async fn start() -> Self {
        let dir = std::env::temp_dir().join(format!("voltget-ipc-test-{}", unique()));
        Self::start_in(dir, true).await
    }

    /// Start against a specific directory, so a relaunch against existing
    /// state can be exercised.
    async fn start_in(dir: PathBuf, own_dir: bool) -> Self {
        let downloads = dir.join("downloads");
        tokio::fs::create_dir_all(&downloads).await.unwrap();

        let mut cfg = CoreConfig::new(dir.join("state"), downloads);
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.session.checkpoint_interval = Duration::from_millis(100);

        let core = Arc::new(VoltGetCore::start(cfg).await.expect("core starts"));

        let app = mock_builder()
            .invoke_handler(bridge::handler())
            .manage(DialogProbes::default())
            .build(mock_context(noop_assets()))
            .expect("mock app builds");

        // Start the same event pump `run()` starts. Without it the command
        // path would be under test and the event path would not, which is
        // exactly the half-coverage these tests exist to avoid.
        bridge::forward_events(app.handle().clone(), core.clone());
        app.manage(AppCore(core.clone()));

        let webview = WebviewWindowBuilder::new(&app, "main", WebviewUrl::default())
            .build()
            .expect("webview builds");

        Self {
            _scratch: own_dir.then(|| Scratch(dir.clone())),
            webview,
            core,
            dir,
            _app: app,
        }
    }

    /// Collect every payload emitted on `event` from now on.
    fn collect_events(&self, event: &str) -> Arc<std::sync::Mutex<Vec<Value>>> {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        self.webview.listen_any(event, move |ev| {
            if let Ok(v) = serde_json::from_str::<Value>(ev.payload()) {
                sink.lock().expect("event sink lock").push(v);
            }
        });
        seen
    }

    /// Invoke a command exactly the way the webview does.
    fn invoke(&self, cmd: &str, args: Value) -> Result<Value, Value> {
        Self::invoke_from(&self.webview, cmd, args)
    }

    /// As [`Self::invoke`], from another window.
    fn invoke_from(webview: &WebviewWindow<Rt>, cmd: &str, args: Value) -> Result<Value, Value> {
        let request = InvokeRequest {
            cmd: cmd.into(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: "http://tauri.localhost".parse().unwrap(),
            body: args.into(),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.to_string(),
        };
        match tauri::test::get_ipc_response(webview, request) {
            Ok(body) => Ok(body.deserialize::<Value>().expect("response is JSON")),
            Err(e) => Err(e),
        }
    }

    fn ok(&self, cmd: &str, args: Value) -> Value {
        self.invoke(cmd, args)
            .unwrap_or_else(|e| panic!("{cmd} failed over IPC: {e}"))
    }

    fn downloads(&self) -> Vec<Value> {
        self.ok("get_snapshot", json!({}))["downloads"]
            .as_array()
            .expect("snapshot.downloads is an array")
            .clone()
    }

    fn find(&self, id: u64) -> Value {
        self.downloads()
            .into_iter()
            .find(|d| d["id"].as_u64() == Some(id))
            .unwrap_or_else(|| panic!("download {id} is missing from the snapshot"))
    }

    /// Poll the snapshot **over IPC** until `pred` holds.
    async fn wait(&self, id: u64, within: Duration, what: &str, pred: impl Fn(&Value) -> bool) {
        let deadline = Instant::now() + within;
        loop {
            let d = self.find(id);
            if pred(&d) {
                return;
            }
            assert!(
                Instant::now() <= deadline,
                "{what} not reached within {within:?}; state {}, {} bytes, error {}",
                d["state"],
                d["downloaded_bytes"],
                d["error"]
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn download_dir(&self) -> PathBuf {
        self.dir.join("downloads")
    }
}

fn sha256_of(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

async fn sha256_file(p: &Path) -> String {
    sha256_of(&tokio::fs::read(p).await.expect("read the downloaded file"))
}

/// A request body in the shape the frontend actually sends.
fn create_request(url: &str, file_name: &str) -> Value {
    json!({
        "request": {
            "url": url,
            "destination_dir": "",
            "file_name": file_name,
            "expected_sha256": null,
            "cookie": null,
            "referer": null,
            "policy": {
                "limit_bps": null,
                "interfaces": { "allowed": [], "exclude_metered": false },
                "strict_resume": null
            },
            "start_immediately": true
        }
    })
}

// Every test here runs on a multi-threaded runtime on purpose.
// `get_ipc_response` is synchronous: it blocks the calling thread until the
// command's future resolves. On the default current-thread runtime that block
// also stops the Core's download tasks and the test origin from making any
// progress, so every transfer "times out" while nothing was ever wrong with it.

// ── the vertical slice ─────────────────────────────────────────────────────

/// Create → probe → native ranged download → completion → SHA-256, driven
/// entirely through Tauri IPC.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_real_download_runs_end_to_end_through_tauri_ipc() {
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone()))
        .await
        .unwrap();
    let h = Harness::start().await;

    // The contract the frontend was built against. The literal is deliberate:
    // `EXPECTED_CONTRACT_VERSION` in the renderer's bridge.ts must be this
    // number, and comparing against the constant alone would let both sides
    // move together without anyone noticing the frontend was not updated.
    assert_eq!(h.ok("contract_version", json!({})), json!(3));
    assert_eq!(voltget_app_api::CONTRACT_VERSION, 3, "bump bridge.ts EXPECTED_CONTRACT_VERSION with this");

    let id = h
        .ok("create_download", create_request(&origin.file_url(), "slice.bin"))
        .as_u64()
        .expect("create_download returns a numeric id");

    h.wait(id, Duration::from_secs(60), "completion", |d| {
        d["state"] == "completed"
    })
    .await;

    // Details come back over IPC too, not from a Rust-side shortcut.
    let details = h.ok("get_download", json!({ "id": id }));
    assert_eq!(details["summary"]["downloaded_bytes"], body.len() as u64);
    assert_eq!(details["summary"]["total_bytes"], body.len() as u64);
    assert_eq!(details["range_capable"], true);

    let path = PathBuf::from(details["summary"]["destination"].as_str().unwrap());
    assert_eq!(path, h.download_dir().join("slice.bin"));
    assert_eq!(
        sha256_file(&path).await,
        sha256_of(&body),
        "bytes delivered through the Tauri path differ from what the origin served"
    );

    // An adapter is credited, and the total reconciles.
    let per = details["per_interface"].as_array().unwrap();
    assert!(!per.is_empty(), "no adapter credited for a completed download");
    let credited: u64 = per.iter().map(|c| c["bytes"].as_u64().unwrap()).sum();
    assert_eq!(credited, body.len() as u64);
}

/// Pause, resume and cancel, through the bridge rather than the Core directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lifecycle_controls_work_through_tauri_ipc() {
    let body = Behaviour::pseudo_random(3 * 1024 * 1024);
    let mut behaviour = Behaviour::serving(body.clone());
    behaviour.throttle_bps = Some(600 * 1024);
    let origin = TestOrigin::start(behaviour).await.unwrap();
    let h = Harness::start().await;

    let id = h
        .ok(
            "create_download",
            create_request(&origin.file_url(), "lifecycle.bin"),
        )
        .as_u64()
        .unwrap();

    h.wait(id, Duration::from_secs(30), "some bytes on disk", |d| {
        d["downloaded_bytes"].as_u64().unwrap_or(0) > 256 * 1024
    })
    .await;

    h.ok("pause_download", json!({ "id": id }));
    h.wait(id, Duration::from_secs(15), "paused", |d| d["state"] == "paused")
        .await;
    let paused = h.find(id);
    assert!(paused["downloaded_bytes"].as_u64().unwrap() > 0, "pause lost progress");
    assert_eq!(paused["speed_bps"], 0, "a paused download reports no speed");

    origin.set(|b| b.throttle_bps = None);
    h.ok("resume_download", json!({ "id": id }));
    h.wait(id, Duration::from_secs(60), "completion after resume", |d| {
        d["state"] == "completed"
    })
    .await;

    let details = h.ok("get_download", json!({ "id": id }));
    assert!(
        details["resumed_bytes"].as_u64().unwrap() > 0,
        "resume restarted from zero instead of using the checkpoint"
    );
    assert_eq!(
        sha256_file(Path::new(details["summary"]["destination"].as_str().unwrap())).await,
        sha256_of(&body),
        "resumed file does not match the origin"
    );

    // And cancel, on a second download.
    let id2 = h
        .ok(
            "create_download",
            create_request(&origin.file_url(), "cancelled.bin"),
        )
        .as_u64()
        .unwrap();
    h.ok("cancel_download", json!({ "id": id2 }));
    h.wait(id2, Duration::from_secs(20), "cancelled", |d| {
        d["state"] == "cancelled"
    })
    .await;

    h.ok("remove_download", json!({ "id": id2, "deleteFile": true }));
    assert!(
        h.downloads().iter().all(|d| d["id"].as_u64() != Some(id2)),
        "a removed download is still listed"
    );
}

/// Core events must actually reach the webview, not just the forwarder.
///
/// Polling `get_snapshot` proves the command path; it says nothing about the
/// event path, which is what the UI relies on to animate progress.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn core_events_reach_the_webview() {
    let body = Behaviour::pseudo_random(3 * 1024 * 1024);
    let mut behaviour = Behaviour::serving(body.clone());
    // Slow enough that several progress intervals elapse.
    behaviour.throttle_bps = Some(1024 * 1024);
    let origin = TestOrigin::start(behaviour).await.unwrap();
    let h = Harness::start().await;

    let created = h.collect_events("voltget://download_created");
    let progress = h.collect_events("voltget://download_progress");
    let state = h.collect_events("voltget://download_state_changed");
    let completed = h.collect_events("voltget://download_completed");

    let id = h
        .ok("create_download", create_request(&origin.file_url(), "events.bin"))
        .as_u64()
        .unwrap();

    h.wait(id, Duration::from_secs(60), "completion", |d| {
        d["state"] == "completed"
    })
    .await;

    // The completion event is emitted from the session task; give the event
    // loop a moment to deliver the last of them.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let created = created.lock().unwrap().clone();
    let progress = progress.lock().unwrap().clone();
    let state = state.lock().unwrap().clone();
    let completed = completed.lock().unwrap().clone();

    assert!(!created.is_empty(), "no download_created reached the webview");
    assert!(!state.is_empty(), "no download_state_changed reached the webview");
    assert!(!completed.is_empty(), "no download_completed reached the webview");

    // Progress must arrive on a cadence, not per chunk: a 3 MiB file at
    // 1 MiB/s with a 50 ms interval is a handful of events, not thousands.
    assert!(
        progress.len() >= 2,
        "expected several progress events, saw {}",
        progress.len()
    );
    assert!(
        progress.len() < 500,
        "progress looks per-chunk rather than aggregated: {} events",
        progress.len()
    );

    // Events carry the tagged contract shape, and progress advances.
    assert_eq!(created[0]["event"], "download_created");
    assert_eq!(progress[0]["event"], "download_progress");
    let first = progress.first().unwrap()["downloaded_bytes"].as_u64().unwrap();
    let last = progress.last().unwrap()["downloaded_bytes"].as_u64().unwrap();
    assert!(last >= first, "progress went backwards: {first} then {last}");

    assert_eq!(
        completed.last().unwrap()["id"].as_u64(),
        Some(id),
        "completion event names the wrong download"
    );
}

/// A relaunch rebuilds from the Core's store, not from anything the shell kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn state_survives_a_shell_restart() {
    let body = Behaviour::pseudo_random(1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body)).await.unwrap();

    let dir = std::env::temp_dir().join(format!("voltget-ipc-restart-{}", unique()));

    let id;
    let queued_id;
    {
        let h = Harness::start_in(dir.clone(), false).await;
        id = h
            .ok(
                "create_download",
                create_request(&origin.file_url(), "kept.bin"),
            )
            .as_u64()
            .unwrap();
        h.wait(id, Duration::from_secs(30), "completion", |d| {
            d["state"] == "completed"
        })
        .await;

        let mut queued = create_request(&origin.file_url(), "waiting.bin");
        queued["request"]["start_immediately"] = json!(false);
        queued_id = h.ok("create_download", queued).as_u64().unwrap();

        h.ok("set_global_limit", json!({ "bytesPerSec": 1_500_000u64 }));
        // Dropping the harness ends this "process".
    }

    // A second shell over the same state directory.
    let h2 = Harness::start_in(dir, true).await;
    let snap = h2.ok("get_snapshot", json!({}));
    assert_eq!(snap["downloads"].as_array().unwrap().len(), 2);
    assert_eq!(snap["settings"]["global_limit_bps"], 1_500_000u64);

    assert_eq!(h2.find(id)["state"], "completed");
    assert_eq!(h2.find(id)["file_name"], "kept.bin");
    assert_eq!(h2.find(queued_id)["state"], "queued");

    // Ids are not reused after a restart.
    let fresh = h2
        .ok("create_download", create_request(&origin.file_url(), "new.bin"))
        .as_u64()
        .unwrap();
    assert!(fresh > queued_id, "{fresh} should follow {queued_id}");
}

// ── the boundary, exercised from the webview side ──────────────────────────

/// Preflight, reuse only: the Add window's probe keeps its connection for the
/// download it may start. Typing another address calls it off, and closing
/// the window, however it closes, lets go of everything it probed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_add_windows_probes_are_let_go_when_called_off_or_closed() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let h = Harness::start().await;
    let url = origin.file_url();

    h.ok("probe_url", json!({ "url": url }));
    assert_eq!(h.core.probes_kept(), 1, "kept for the download");
    h.ok("release_probe", json!({ "url": url }));
    assert_eq!(h.core.probes_kept(), 0, "called off when the address changed");

    let add = WebviewWindowBuilder::new(&h._app, "add", WebviewUrl::default()).build().expect("add window builds");
    Harness::invoke_from(&add, "probe_url", json!({ "url": url })).expect("probed from the Add window");
    assert_eq!(h.core.probes_kept(), 1);
    // The mock runtime sends no window events, so the hook is called as
    // `run()` calls it for every destroyed window.
    voltget_desktop::release_closed_window_probes(&add.as_ref().window());
    assert_eq!(h.core.probes_kept(), 0, "let go with the window");
    // Another window's probes are its own.
    h.ok("probe_url", json!({ "url": url }));
    voltget_desktop::release_closed_window_probes(&add.as_ref().window());
    assert_eq!(h.core.probes_kept(), 1, "the main window's probe is not the Add window's to let go");
}

/// GUI-018: Download Now turns the Add window into its download's Progress
/// window. What its probe kept (the warm connection, the prefetched first
/// bytes) is the download's from then on: the window's own release (its
/// address effect cleaning up as the Add form goes) and its closing let go of
/// none of it; the download takes it when it starts, and nothing is left kept
/// once it is past its start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_add_window_that_becomes_its_downloads_progress_window_hands_its_probe_to_the_download() {
    let body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let h = Harness::start().await;
    h._app.manage(ProgressPool::default());
    let url = origin.file_url();
    let label = "add-91";
    let add = WebviewWindowBuilder::new(&h._app, label, WebviewUrl::default()).build().expect("add window builds");
    Harness::invoke_from(&add, "probe_url", json!({ "url": url })).expect("probed from the Add window");
    assert_eq!(h.core.probes_kept(), 1, "kept for the download");

    // Created but not started yet, so nothing can take the probe before the
    // role change: what the change does to it is all there is to see.
    let mut req = create_request(&url, "unified.bin");
    req["request"]["start_immediately"] = json!(false);
    let id = Harness::invoke_from(&add, "create_download", req).expect("created").as_u64().unwrap();

    let became = Harness::invoke_from(&add, "add_becomes_progress", json!({ "id": id })).expect("role change answers");
    assert_eq!(became, json!(true));
    assert!(windows::is_progress(label), "the Add window is a Progress window now");
    assert!(!windows::is_add(label));
    assert_eq!(windows::window_download(h._app.handle(), label), Some(id), "it shows its download");
    assert_eq!(windows::progress_label(h._app.handle(), id), label, "the download's window is this one");
    assert_ne!(windows::add_label(|l| h._app.get_webview_window(l).is_some()), label, "the next Add Download is another window");
    // A second role change is refused: it is not the Add window any more.
    assert_eq!(Harness::invoke_from(&add, "add_becomes_progress", json!({ "id": id })).unwrap(), json!(false));
    assert_eq!(h.core.probes_kept(), 1, "the role change kept the probe for the download");

    // The Add form's own clean-up as it goes, and the window closing: neither
    // is the window's to let go of now.
    Harness::invoke_from(&add, "release_probe", json!({ "url": url })).expect("release answers");
    voltget_desktop::release_closed_window_probes(&add.as_ref().window());
    assert_eq!(h.core.probes_kept(), 1, "handed to the download, not let go with the window's role");

    h.ok("start_download", json!({ "id": id }));
    h.wait(id, Duration::from_secs(60), "completion", |d| d["state"] == "completed").await;
    let details = h.ok("get_download", json!({ "id": id }));
    let path = PathBuf::from(details["summary"]["destination"].as_str().unwrap());
    assert_eq!(sha256_file(&path).await, sha256_of(&body), "the file is exact");
    assert_eq!(h.core.probes_kept(), 0, "taken by the download, nothing left kept");
    windows::window_gone(h._app.handle(), label);
    assert!(!windows::is_progress(label));
}

/// GUI-018: a download whose Add window became its Progress window and that
/// goes before it ever starts (removed, here) takes nothing; what the probe
/// kept is let go then, not held until it would have expired.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handed_probe_is_let_go_when_its_download_goes_before_taking_it() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    let h = Harness::start().await;
    h._app.manage(ProgressPool::default());
    let url = origin.file_url();
    let label = "add-92";
    let add = WebviewWindowBuilder::new(&h._app, label, WebviewUrl::default()).build().expect("add window builds");
    Harness::invoke_from(&add, "probe_url", json!({ "url": url })).expect("probed");
    let mut req = create_request(&url, "gone.bin");
    req["request"]["start_immediately"] = json!(false);
    let id = Harness::invoke_from(&add, "create_download", req).expect("created").as_u64().unwrap();
    assert_eq!(Harness::invoke_from(&add, "add_becomes_progress", json!({ "id": id })).unwrap(), json!(true));
    assert_eq!(h.core.probes_kept(), 1);

    h.ok("remove_download", json!({ "id": id, "deleteFile": true }));
    let until = Instant::now() + Duration::from_secs(10);
    while h.core.probes_kept() != 0 && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(h.core.probes_kept(), 0, "let go when the download went");
    windows::window_gone(h._app.handle(), label);
}

/// GUI-018: only the Add window may become a Progress window, and not for a
/// download that has a window of its own already.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_add_window_becomes_a_progress_window_and_only_once_per_download() {
    let h = Harness::start().await;
    h._app.manage(ProgressPool::default());
    // The main window is not Add Download.
    assert_eq!(h.invoke("add_becomes_progress", json!({ "id": 5 })).unwrap(), json!(false));
    assert!(!windows::is_progress(windows::MAIN));
    let a = WebviewWindowBuilder::new(&h._app, "add-93", WebviewUrl::default()).build().unwrap();
    let b = WebviewWindowBuilder::new(&h._app, "add-94", WebviewUrl::default()).build().unwrap();
    assert_eq!(Harness::invoke_from(&a, "add_becomes_progress", json!({ "id": 6 })).unwrap(), json!(true));
    // Download 6 has its window: another Add window does not become a second one.
    assert_eq!(Harness::invoke_from(&b, "add_becomes_progress", json!({ "id": 6 })).unwrap(), json!(false));
    assert!(windows::is_add("add-94"));
    windows::window_gone(h._app.handle(), "add-93");
}

/// The Rust boundary must refuse hostile input arriving over IPC, not just
/// input arriving through a Rust function call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_bridge_refuses_what_the_frontend_should_not_be_able_to_ask_for() {
    let h = Harness::start().await;

    for bad in [
        "file:///C:/Windows/System32/config/SAM",
        "gopher://example.invalid/x",
        "sftp://example.invalid/x",
        "javascript:alert(1)",
        "data:text/plain,hello",
        "",
        "not a url at all",
    ] {
        let err = h
            .invoke("create_download", create_request(bad, "x.bin"))
            .expect_err(&format!("{bad:?} should have been refused"));
        assert_eq!(
            err["kind"], "invalid_request",
            "{bad:?} gave {err}, expected invalid_request"
        );
    }

    // A command that does not exist is rejected by the dispatcher, which is
    // what keeps the surface to the allow-list rather than "whatever is
    // reachable".
    assert!(
        h.invoke("read_file", json!({ "path": "C:/Windows/win.ini" })).is_err(),
        "an unregistered command must not be dispatchable"
    );
    assert!(h.invoke("shell_execute", json!({ "cmd": "calc" })).is_err());

    assert!(h.downloads().is_empty(), "nothing hostile was registered");
}

/// Errors cross the IPC boundary as structured values the UI can branch on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn errors_cross_the_boundary_as_structured_values() {
    let body = Behaviour::pseudo_random(64 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body)).await.unwrap();
    let h = Harness::start().await;

    let id = h
        .ok("create_download", create_request(&origin.file_url(), "t.bin"))
        .as_u64()
        .unwrap();
    h.wait(id, Duration::from_secs(30), "completion", |d| {
        d["state"] == "completed"
    })
    .await;

    let err = h
        .invoke("pause_download", json!({ "id": id }))
        .expect_err("pausing a completed download is not allowed");
    assert_eq!(err["kind"], "invalid_transition");
    assert!(err["message"].as_str().unwrap().contains("Completed"));

    let missing = h
        .invoke("get_download", json!({ "id": 999_999 }))
        .expect("an unknown id is not an error, it is an absent value");
    assert!(missing.is_null());

    let err = h
        .invoke("cancel_download", json!({ "id": 999_999 }))
        .expect_err("cancelling an unknown id is an error");
    assert_eq!(err["kind"], "unknown_download");
}

/// Settings round-trip through the bridge and land in the Core's snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_round_trip_through_the_bridge() {
    let h = Harness::start().await;

    h.ok("set_global_limit", json!({ "bytesPerSec": 2_000_000u64 }));
    h.ok("set_global_upload_limit", json!({ "bytesPerSec": 500_000u64 }));
    // Automatic stays the default; include, exclude and pin are the Advanced
    // controls (closure program, Multi-WAN maturity), so the policy is part
    // of the surface again and round-trips.
    h.ok("set_interface_policy", json!({ "policy": { "allowed": [901], "exclude_metered": true } }));

    let snap = h.ok("get_snapshot", json!({}));
    assert_eq!(snap["contract_version"], 3);
    assert_eq!(snap["settings"]["global_limit_bps"], 2_000_000u64);
    assert_eq!(snap["settings"]["global_upload_limit_bps"], 500_000u64);
    assert_eq!(snap["settings"]["default_interfaces"]["allowed"], json!([901]));

    // The pinned adapter is offered to the UI with its reachability explained.
    let ifaces = h.ok("list_interfaces", json!({}));
    let ifaces = ifaces.as_array().unwrap();
    assert_eq!(ifaces.len(), 1);
    assert_eq!(ifaces[0]["name"], "TestLink");
    assert_eq!(ifaces[0]["usable"], true);
    assert!(ifaces[0]["unusable_reason"].is_null());

    // Unlimited is expressed as null, not as zero.
    h.ok("set_global_limit", json!({ "bytesPerSec": Value::Null }));
    let snap = h.ok("get_snapshot", json!({}));
    assert!(snap["settings"]["global_limit_bps"].is_null());
}


/// Acceleration and the metered policy cross the IPC boundary in both
/// directions: the defaults land in the snapshot as automatic / ask, a
/// per-download choice is accepted for a download that exists and refused for
/// one that does not, and a value outside the contract is rejected at the Rust
/// boundary rather than coerced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acceleration_and_metered_policy_round_trip_through_the_bridge() {
    let h = Harness::start().await;

    let snap = h.ok("get_snapshot", json!({}));
    assert_eq!(snap["settings"]["acceleration"], "automatic", "automatic is the default");
    assert_eq!(snap["settings"]["metered_networks"], "ask", "metered networks are asked about");
    assert!(snap["settings"].get("volt_boost_default").is_none(), "the contract-2 name is gone");

    h.ok("set_acceleration", json!({ "mode": "single_connection" }));
    let snap = h.ok("get_snapshot", json!({}));
    assert_eq!(snap["settings"]["acceleration"], "single_connection");
    // A contract-2 value is still understood on the way in.
    h.ok("set_acceleration", json!({ "mode": "auto" }));
    assert_eq!(h.ok("get_snapshot", json!({}))["settings"]["acceleration"], "automatic");

    // Only the modes the contract defines.
    assert!(
        h.invoke("set_acceleration", json!({ "mode": "turbo" })).is_err(),
        "an unknown mode must be refused, not coerced"
    );
    assert!(h.invoke("set_acceleration", json!({ "mode": 64 })).is_err());

    h.ok("set_metered_networks", json!({ "policy": "never" }));
    assert_eq!(h.ok("get_snapshot", json!({}))["settings"]["metered_networks"], "never");
    assert!(h.invoke("set_metered_networks", json!({ "policy": "sometimes" })).is_err());

    let id = h.ok("create_download", create_request("http://127.0.0.1:9/x.bin", "x.bin"));
    let id = id.as_u64().expect("id");
    h.ok("set_download_acceleration", json!({ "id": id, "mode": "automatic" }));
    h.ok("set_download_metered", json!({ "id": id, "allow": true }));
    let err = h
        .invoke("set_download_acceleration", json!({ "id": 9_999_999u64, "mode": "automatic" }))
        .expect_err("unknown download");
    assert!(err.is_object(), "errors cross as structured values: {err}");
    assert!(h.invoke("set_download_metered", json!({ "id": 9_999_999u64, "allow": true })).is_err());
}

// ── power features ─────────────────────────────────────────────────────────
//
// Every test here goes through the same dispatcher the webview uses: JSON in,
// managed state resolved, app-api called, JSON (or a structured error) out.
// A Core-level test would prove none of that.

/// Queues, end to end over IPC: created, renamed, resized, reordered, stopped,
/// started and deleted, with the snapshot and a real download following along.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_commands_round_trip_through_the_bridge() {
    let origin = TestOrigin::start(Behaviour::serving(vec![7u8; 64 * 1024])).await.unwrap();
    let h = Harness::start().await;

    let night = h.ok("create_queue", json!({"name": "Night", "maxActive": 2}));
    let night = night.as_u64().expect("create_queue returns the new id");
    assert_ne!(night, 1, "the main queue already exists");

    // It is in the snapshot, with what was asked for.
    let queues = h.ok("get_snapshot", json!({}))["queues"].clone();
    let listed = queues.as_array().unwrap().iter().find(|q| q["id"] == night).cloned().unwrap();
    assert_eq!(listed["name"], "Night");
    assert_eq!(listed["max_active"], 2);
    assert_eq!(listed["running"], true);

    h.ok("rename_queue", json!({"id": night, "name": "Overnight"}));
    h.ok("set_queue_max_active", json!({"id": night, "maxActive": 1}));
    h.ok("set_queue_limit", json!({"id": night, "bytesPerSec": 512 * 1024}));
    let listed = h.ok("get_snapshot", json!({}))["queues"]
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["id"] == night)
        .cloned()
        .unwrap();
    assert_eq!(listed["name"], "Overnight");
    assert_eq!(listed["max_active"], 1);
    assert_eq!(listed["limit_bps"], 512 * 1024);

    // A download can be put in it and moved within it.
    let mut req = create_request(&origin.file_url(), "queued.bin");
    req["request"]["start_immediately"] = json!(false);
    let id = h.ok("create_download", req).as_u64().unwrap();
    h.ok("set_download_queue", json!({"id": id, "queue": night}));
    assert_eq!(h.find(id)["queue_id"], night, "the summary reports the queue");
    h.ok("move_download", json!({"id": id, "index": 0}));

    // Stopping the queue is visible, and the download says why it is waiting.
    h.ok("stop_queue", json!({"id": night}));
    h.ok("start_download", json!({"id": id}));
    h.wait(id, Duration::from_secs(5), "waits for its stopped queue", |d| {
        d["waiting"] == "queue_stopped"
    })
    .await;
    assert_eq!(h.find(id)["state"], "queued");

    // Starting it lets the download run to completion.
    h.ok("start_queue", json!({"id": night}));
    h.wait(id, Duration::from_secs(30), "completes once its queue runs", |d| d["state"] == "completed").await;

    // Deleting it moves the download back to the main queue.
    h.ok("delete_queue", json!({"id": night}));
    assert_eq!(h.find(id)["queue_id"], 1);
    assert!(h.ok("get_snapshot", json!({}))["queues"]
        .as_array()
        .unwrap()
        .iter()
        .all(|q| q["id"] != night));
}

/// Schedule rules over IPC, including the next-run time the UI shows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn schedule_commands_round_trip_through_the_bridge() {
    let h = Harness::start().await;
    let queue = h.ok("create_queue", json!({"name": "Night", "maxActive": 1})).as_u64().unwrap();

    let rule = json!({
        "queue": queue, "action": "start_queue",
        "days": [true, true, true, true, true, true, true],
        "minute": 90, "enabled": true
    });
    let rule_id = h.ok("add_schedule_rule", json!({"rule": rule})).as_u64().unwrap();

    let listed = h.ok("get_snapshot", json!({}))["schedule"].clone();
    let listed = listed.as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], rule_id);
    assert_eq!(listed[0]["minute"], 90);
    assert_eq!(listed[0]["action"], "start_queue");
    assert!(listed[0]["next_run_unix"].is_i64(), "an enabled rule reports when it next runs");

    let disabled = json!({
        "queue": queue, "action": "stop_queue",
        "days": [true, false, false, false, false, false, false],
        "minute": 120, "enabled": false
    });
    h.ok("update_schedule_rule", json!({"id": rule_id, "rule": disabled}));
    let listed = h.ok("get_snapshot", json!({}))["schedule"].clone();
    assert_eq!(listed[0]["action"], "stop_queue");
    assert!(listed[0]["next_run_unix"].is_null(), "a disabled rule has no next run");

    h.ok("remove_schedule_rule", json!({"id": rule_id}));
    assert!(h.ok("get_snapshot", json!({}))["schedule"].as_array().unwrap().is_empty());
}

/// Categories over IPC, and the folder setting that uses them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn category_commands_round_trip_through_the_bridge() {
    let origin = TestOrigin::start(Behaviour::serving(vec![3u8; 8 * 1024])).await.unwrap();
    let h = Harness::start().await;

    let id = h
        .ok("add_category", json!({"category": {"name": "Books", "extensions": ["epub", "mobi"], "folder": "Library/Books"}}))
        .as_str()
        .expect("add_category returns the new id")
        .to_string();
    let listed = h.ok("get_snapshot", json!({}))["categories"].clone();
    let books = listed.as_array().unwrap().iter().find(|c| c["id"] == id.as_str()).cloned().unwrap();
    assert_eq!(books["name"], "Books");
    assert_eq!(books["extensions"], json!(["epub", "mobi"]));

    h.ok("update_category", json!({"id": id, "category": {"name": "E-books", "extensions": ["epub"], "folder": "Library"}}));
    let listed = h.ok("get_snapshot", json!({}))["categories"].clone();
    let books = listed.as_array().unwrap().iter().find(|c| c["id"] == id.as_str()).cloned().unwrap();
    assert_eq!(books["name"], "E-books");

    // A download can be relabelled, and when a category goes away the Core
    // picks a built-in for the downloads that were in it.
    let dl = h.ok("create_download", create_request(&origin.file_url(), "novel.epub")).as_u64().unwrap();
    h.wait(dl, Duration::from_secs(30), "completes", |d| d["state"] == "completed").await;
    assert_eq!(h.find(dl)["category"], id.as_str());
    h.ok("set_download_category", json!({"id": dl, "category": "video"}));
    assert_eq!(h.find(dl)["category"], "video");
    h.ok("remove_category", json!({"id": id}));
    assert!(h.ok("get_snapshot", json!({}))["categories"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["id"] != id.as_str()));

    h.ok("set_category_folders", json!({"on": true}));
    assert_eq!(h.ok("get_settings", json!({}))["category_folders"], true);

    // "All in subfolders" is one command; it says what it changed (GUI-079).
    h.ok("update_category", json!({"id": "video", "category": {"name": "Video", "extensions": ["mkv"], "folder": "My Films"}}));
    h.ok("set_category_folders", json!({"on": false}));
    let applied = h.ok("put_categories_in_subfolders", json!({}));
    assert_eq!(applied["category_folders_were_on"], false);
    let video = applied["changed"].as_array().unwrap().iter().find(|c| c["id"] == "video").cloned().unwrap();
    assert_eq!((video["before"].clone(), video["after"].clone()), (json!("My Films"), json!("Video")));
    assert_eq!(h.ok("get_settings", json!({}))["category_folders"], true);
}

/// A batch: the outcomes come back per line, and only the good lines exist.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_creation_round_trips_through_the_bridge() {
    let origin = TestOrigin::start(Behaviour::serving(vec![1u8; 4096])).await.unwrap();
    let h = Harness::start().await;
    let base = origin.file_url();
    let text = format!("{base}?a\njavascript:alert(1)\n{base}?a\nhttp://user:pw@example.com/x\n");

    let result = h.ok(
        "create_batch",
        json!({"request": {"text": text, "destination_dir": "", "queue": null, "category": null, "start": false}}),
    );
    let items = result["items"].as_array().expect("one item per line").clone();
    assert_eq!(items.len(), 4, "{items:#?}");
    assert_eq!(items[0]["outcome"], "added");
    assert!(items[0]["id"].is_number(), "an added line carries its download id: {:?}", items[0]);
    assert_eq!(items[1]["outcome"], "invalid");
    assert_eq!(items[1]["reason"], "unsupported_scheme");
    assert_eq!(items[2]["outcome"], "duplicate_line");
    // A login in the URL is accepted as a single Add accepts it: lifted into
    // the sealed login store, and never reported back.
    assert_eq!(items[3]["outcome"], "added");
    assert_eq!(items[3]["url"], "http://example.com/x");
    assert_eq!(h.downloads().len(), 2, "the good lines became downloads");

    // A folder that is not absolute is refused at the Core boundary, as a
    // structured error rather than a panic or a silent success.
    let err = h
        .invoke(
            "create_batch",
            json!({"request": {"text": "https://example.invalid/x", "destination_dir": "relative", "queue": null, "category": null, "start": false}}),
        )
        .expect_err("a relative folder must be refused");
    assert_eq!(err["kind"], "invalid_request");
}

/// The settings commands, and what each one does to the snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn power_settings_round_trip_through_the_bridge() {
    let h = Harness::start().await;
    let dir = h.download_dir().join("elsewhere");

    h.ok("set_download_dir", json!({"dir": dir.to_string_lossy()}));
    assert_eq!(
        h.ok("get_snapshot", json!({}))["default_download_dir"].as_str().map(PathBuf::from),
        Some(dir.clone())
    );
    assert!(dir.is_dir(), "the folder is created so a download does not fail later");

    h.ok("set_connection_ceiling", json!({"ceiling": 8}));
    assert_eq!(h.ok("get_settings", json!({}))["max_connections_per_download"], 8);
    h.ok("set_connection_ceiling", json!({"ceiling": Value::Null}));
    assert!(h.ok("get_settings", json!({}))["max_connections_per_download"].is_null());

    // Refusals arrive as structured errors, not as accepted nonsense.
    for bad in [json!({"ceiling": 0}), json!({"ceiling": 65})] {
        let err = h.invoke("set_connection_ceiling", bad.clone()).expect_err("out of range");
        assert_eq!(err["kind"], "invalid_request", "{bad} was accepted");
    }

    // Sites with a connection cap of their own (IDM-REA feature 5): kept as
    // typed, folded; absent from the settings when there are none.
    h.ok("set_server_limits", json!({"limits": [{"site": "*.Example.COM", "max_connections": 2}]}));
    assert_eq!(h.ok("get_settings", json!({}))["server_limits"], json!([{"site": "example.com", "max_connections": 2}]));
    for bad in [
        json!({"limits": [{"site": "example.com", "max_connections": 0}]}),
        json!({"limits": [{"site": "https://x.com/", "max_connections": 2}]}),
        json!({"limits": [{"site": "a.org", "max_connections": 2}, {"site": "A.org.", "max_connections": 3}]}),
    ] {
        let err = h.invoke("set_server_limits", bad.clone()).expect_err("refused");
        assert_eq!(err["kind"], "invalid_request", "{bad} was accepted");
    }
    h.ok("set_server_limits", json!({"limits": []}));
    assert!(h.ok("get_settings", json!({})).get("server_limits").is_none());
    let err = h.invoke("set_download_dir", json!({"dir": "relative/folder"})).expect_err("relative");
    assert_eq!(err["kind"], "invalid_request");
    let err = h.invoke("set_queue_limit", json!({"id": 999, "bytesPerSec": Value::Null})).expect_err("unknown queue");
    assert_eq!(err["kind"], "invalid_request");
}

/// The proxy password goes in over IPC and never comes back out of anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_proxy_password_never_leaves_the_bridge() {
    const SECRET: &str = "correct-horse-battery-staple";
    let h = Harness::start().await;
    let events = h.collect_events(voltget_desktop::bridge::EV_CONFIG);

    h.ok(
        "set_proxy",
        json!({"proxy": {"kind": "http", "host": "proxy.example", "port": 3128, "username": "alice", "password": SECRET}}),
    );

    // What the UI may see: enough to show the proxy, never the password.
    let settings = h.ok("get_settings", json!({}));
    let proxy = settings["proxy"].clone();
    assert_eq!(proxy["kind"], "http");
    assert_eq!(proxy["host"], "proxy.example");
    assert_eq!(proxy["port"], 3128);
    assert_eq!(proxy["username"], "alice");
    assert_eq!(proxy["has_password"], true);
    assert!(proxy.get("password").is_none(), "the password is part of the public shape");

    // Nothing that crosses the boundary contains it.
    for surface in [
        serde_json::to_string(&settings).unwrap(),
        serde_json::to_string(&h.ok("get_snapshot", json!({}))).unwrap(),
        serde_json::to_string(&h.ok("list_downloads", json!({}))).unwrap(),
        serde_json::to_string(&*events.lock().unwrap()).unwrap(),
    ] {
        assert!(!surface.contains(SECRET), "the proxy password crossed the boundary");
    }

    // An invalid proxy is refused, and clearing it works.
    let err = h
        .invoke("set_proxy", json!({"proxy": {"kind": "http", "host": "http://proxy.example", "port": 3128}}))
        .expect_err("a host with a scheme must be refused");
    assert_eq!(err["kind"], "invalid_request");
    // The bypass list and the other proxy kinds cross the boundary too.
    h.ok("set_proxy_bypass", json!({"entries": ["*.intranet.example", "<local>"]}));
    assert_eq!(h.ok("get_settings", json!({}))["proxy"]["bypass"], json!(["*.intranet.example", "<local>"]));
    let err = h.invoke("set_proxy_bypass", json!({"entries": ["no spaces allowed"]})).expect_err("a bad entry");
    assert_eq!(err["kind"], "invalid_request");
    h.ok("set_proxy", json!({"proxy": {"kind": "socks4", "host": "proxy.example", "port": 1080}}));
    h.ok("set_proxy", json!({"proxy": {"kind": "system", "host": "", "port": 0}}));
    let proxy = h.ok("get_settings", json!({}))["proxy"].clone();
    assert_eq!((proxy["kind"].clone(), proxy["bypass"][1].clone()), (json!("system"), json!("<local>")));
    let imported = h.ok("windows_proxy", json!({}));
    assert!(imported["auto_detect"].is_boolean() && imported["bypass"].is_array(), "{imported}");
    let err = h.invoke("test_proxy", json!({"target": "gopher://h/"})).expect_err("not a testable address");
    assert_eq!(err["kind"], "invalid_request");
    // The window's unsaved proxy is tested as Save would check it, and
    // nothing of it is saved (GUI-091).
    let before = h.ok("get_settings", json!({}))["proxy"].clone();
    let err = h
        .invoke("test_proxy_draft", json!({"draft": {"kind": "http", "host": "", "port": 8080, "password": "typed-secret"}, "bypass": null, "target": null}))
        .expect_err("a draft Save would refuse");
    assert_eq!(err["kind"], "invalid_request");
    assert!(!err.to_string().contains("typed-secret"), "{err}");
    let err = h.invoke("test_proxy_draft", json!({"draft": null, "bypass": null, "target": "gopher://h/"})).expect_err("not a testable address");
    assert_eq!(err["kind"], "invalid_request");
    assert_eq!(h.ok("get_settings", json!({}))["proxy"], before, "a test changed the saved proxy");

    h.ok("set_proxy", json!({"proxy": Value::Null}));
    assert!(h.ok("get_settings", json!({}))["proxy"].is_null());

    // Volt Boost's memory is a count, and forgetting it works.
    assert_eq!(h.ok("volt_boost_memory", json!({})), json!({"remembered": 0}));
    h.ok("forget_volt_boost_memory", json!({}));

    // Adapter policy: a global exclusion is kept; a global pin, or one for a
    // download that does not exist, is refused.
    h.ok("set_interface_policy", json!({"policy": {"allowed": [], "exclude_metered": false, "excluded": [7]}}));
    assert_eq!(h.ok("get_settings", json!({}))["default_interfaces"]["excluded"], json!([7]));
    let err = h
        .invoke("set_interface_policy", json!({"policy": {"allowed": [], "exclude_metered": false, "pinned": 7}}))
        .expect_err("a default cannot pin");
    assert_eq!(err["kind"], "invalid_request");
    assert!(h
        .invoke("set_download_interfaces", json!({"id": 999_999, "policy": {"allowed": [], "exclude_metered": false}}))
        .is_err());
}

/// A settings change reaches the webview as `configuration_changed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn configuration_changes_reach_the_webview() {
    let h = Harness::start().await;
    let seen = h.collect_events(voltget_desktop::bridge::EV_CONFIG);

    h.ok("create_queue", json!({"name": "Night", "maxActive": 2}));
    h.ok("set_category_folders", json!({"on": true}));
    h.ok("set_global_limit", json!({"bytesPerSec": 1_500_000u64}));

    // The pump is a task, so give it a moment to deliver.
    let deadline = Instant::now() + Duration::from_secs(5);
    while seen.lock().unwrap().len() < 3 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let payloads = seen.lock().unwrap().clone();
    assert!(
        payloads.len() >= 3,
        "each configuration change should reach the webview once: {payloads:?}"
    );
    // The Core sends no payload with it; the frontend re-reads the snapshot.
    for p in &payloads {
        assert_eq!(p, &json!({"event": "configuration_changed"}), "unexpected payload: {p}");
    }

    // And the snapshot the renderer then asks for really carries the change,
    // which is the whole reason the event needs no payload of its own.
    let snap = h.ok("get_snapshot", json!({}));
    assert!(
        snap["queues"].as_array().unwrap().iter().any(|q| q["name"] == "Night"),
        "the queue created above is missing from the snapshot the event told the UI to read"
    );
    assert_eq!(snap["settings"]["category_folders"], true);
    assert_eq!(snap["settings"]["global_limit_bps"], 1_500_000u64);
}
