// SPDX-License-Identifier: AGPL-3.0-only
//! The door the app uses, driven as the app drives it: JSON in, JSON out,
//! against a real server on this machine.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use voltget::bridge::{Bridge, StartConfig};
use voltget_app_api::InterfaceSource;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, Route, TestOrigin};

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(901),
        ipv6_if_index: 901,
        name: "TestLink".into(),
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

struct App {
    bridge: Bridge,
    events: Arc<Mutex<Vec<Value>>>,
    dir: PathBuf,
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vg-android-bridge-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    d
}

async fn open(dir: &Path, resume: bool) -> App {
    let config: StartConfig =
        serde_json::from_value(json!({ "stateDir": dir.join("state"), "downloadDir": dir.join("downloads"), "resumeInterrupted": resume })).unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut config = Bridge::core_config(&config);
    config.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    let bridge = Bridge::open(
        config,
        Arc::new(move |s: String| {
            let Value::Array(batch) = serde_json::from_str(&s).unwrap() else { panic!("events come as an array") };
            sink.lock().unwrap().extend(batch);
        }),
    )
    .await
    .unwrap();
    App { bridge, events, dir: dir.to_path_buf() }
}

impl App {
    async fn call(&self, method: &str, args: Value) -> Value {
        self.bridge.call(method, &args.to_string()).await.unwrap_or_else(|e| panic!("{method}: {e:?}"))
    }

    async fn wait(&self, id: u64, state: &str) -> Value {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let d = self.call("get", json!({ "id": id })).await;
            if d["summary"]["state"] == state {
                return d;
            }
            assert!(Instant::now() < end, "download {id} never became {state}: {}", d["summary"]);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
}

fn request(url: &str, name: &str) -> Value {
    json!({ "url": url, "destination_dir": "", "file_name": name, "policy": { "limit_bps": null, "interfaces": { "allowed": [], "exclude_metered": false }, "strict_resume": null }, "start_immediately": true })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_made_paused_resumed_and_finished_by_json() {
    let body = Behaviour::pseudo_random(6 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(2 * 1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let app = open(&scratch("flow"), false).await;
    let id = app.call("create", json!({ "request": request(&origin.file_url(), "a.bin"), "byUser": true })).await.as_u64().unwrap();
    app.wait(id, "downloading").await;
    app.call("pause", json!({ "id": id })).await;
    app.wait(id, "paused").await;
    app.call("resume", json!({ "id": id })).await;
    app.wait(id, "completed").await;
    assert_eq!(std::fs::read(app.dir.join("downloads").join("a.bin")).unwrap(), body.to_vec(), "every byte");

    tokio::time::sleep(Duration::from_millis(500)).await;
    {
        let events = app.events.lock().unwrap();
        let of = |name: &str| events.iter().filter(|e| e["event"] == name).count();
        assert!(of("download_created") >= 1 && of("download_completed") == 1, "{events:#?}");
        // Progress after the end would put a finished download back to
        // downloading in the list.
        let end = events.iter().position(|e| e["event"] == "download_completed").unwrap();
        assert!(events[end..].iter().all(|e| e["event"] != "download_progress" || e["state"] == "completed" || e["state"] == "verifying"), "{events:#?}");
    }
    app.bridge.shutdown().await.unwrap();
}

/// What the app reads to offer "Stop and keep" (`recording` in Model.kt), in the download and in its progress, and the
/// call behind it: a stream without an end becomes the file of what was kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_recording_says_it_is_one_and_is_stopped_and_kept_by_json() {
    let mut windows = Vec::new();
    for first in 0..200u64 {
        let mut text = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
        for n in first..first + 3 {
            text.push_str(&format!("#EXTINF:1.0,\ns{n}.ts\n"));
        }
        windows.push(text.into());
    }
    let mut b = Behaviour::serving(String::new());
    b.routes.push(Route::sequence("/live/index.m3u8", "application/vnd.apple.mpegurl", windows));
    for n in 0..203u64 {
        // Three packets of a transport stream.
        let mut packet = vec![0x47];
        packet.extend_from_slice(&n.to_be_bytes());
        packet.resize(188, n as u8);
        b.routes.push(Route::new(format!("/live/s{n}.ts"), "video/mp2t", packet.repeat(3)));
    }
    let origin = TestOrigin::start(b).await.unwrap();
    let app = open(&scratch("live"), false).await;
    let mut r = request(&origin.url("/live/index.m3u8"), "");
    r.as_object_mut().unwrap().remove("file_name");
    r["media"] = json!({ "kind": "stream", "quality": "best" });
    let id = app.call("create", json!({ "request": r, "byUser": true })).await.as_u64().unwrap();

    let records = |d: &Value| d["state"] == "downloading" && d["capture"]["segments"].as_u64() > Some(0) && d["capture"]["end"].is_null();
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        let d = app.call("get", json!({ "id": id })).await;
        let told = app.events.lock().unwrap().iter().any(|e| e["event"] == "download_progress" && records(e));
        if told && records(&d["summary"]) {
            break;
        }
        assert!(Instant::now() < end, "no recording under way (told: {told}): {}", d["summary"]);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    app.call("stop_capture", json!({ "id": id })).await;
    let d = app.wait(id, "completed").await;
    let s = &d["summary"];
    assert_eq!(s["capture"]["end"], "stopped");
    let kept = std::fs::read(s["destination"].as_str().unwrap()).unwrap();
    assert_eq!(kept.len() as u64, s["capture"]["segments"].as_u64().unwrap() * 564, "the file is what was kept");
    let again = app.bridge.call("stop_capture", &json!({ "id": id }).to_string()).await.unwrap_err();
    assert_eq!(again.code, "invalid_request", "nothing records any more");
    app.bridge.shutdown().await.unwrap();
}

/// Found on a device: the core wants to be told what is a torrent, and nothing told it.
#[tokio::test(flavor = "multi_thread")]
async fn a_magnet_link_becomes_a_torrent() {
    let app = open(&scratch("magnet"), false).await;
    for (i, scheme) in ["magnet", "MAGNET"].into_iter().enumerate() {
        let mut r = request(&format!("{scheme}:?xt=urn:btih:{:040x}&dn=Thing", i + 1), "");
        r.as_object_mut().unwrap().remove("file_name");
        r["start_immediately"] = json!(false);
        let id = app.call("create", json!({ "request": r, "byUser": true })).await.as_u64().unwrap();
        let d = app.call("get", json!({ "id": id })).await;
        assert!(!d["torrent"].is_null() || !d["summary"]["torrent"].is_null(), "{d}");
    }
    app.bridge.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_wrong_is_said_and_never_repeats_a_secret() {
    let app = open(&scratch("errors"), false).await;
    let code = |r: Result<Value, voltget::bridge::CallError>| r.unwrap_err();
    assert_eq!(code(app.bridge.call("no_such", "{}").await).code, "unknown_method");
    assert_eq!(code(app.bridge.call("pause", "not json").await).code, "invalid_request");
    assert_eq!(code(app.bridge.call("pause", "{}").await).message, "id is missing");
    assert_eq!(code(app.bridge.call("pause", r#"{"id":99}"#).await).code, "unknown_download");
    let e = code(app.bridge.call("set_proxy", r#"{"proxy":{"kind":"http","host":"h","port":"hunter2","password":"hunter2"}}"#).await);
    assert!(!e.message.contains("hunter2"), "{}", e.message);
    app.bridge.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_the_system_ended_goes_on_at_the_next_start() {
    let body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(1024 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let dir = scratch("killed");
    let app = open(&dir, true).await;
    let id = app.call("create", json!({ "request": request(&origin.file_url(), "k.bin") })).await.as_u64().unwrap();
    app.wait(id, "downloading").await;
    // The store as a killed process leaves it.
    let store = dir.join("state").join("voltget-jobs.json");
    let left = std::fs::read_to_string(&store).unwrap();
    assert!(left.contains("\"downloading\"") || left.contains("\"probing\""), "a running download is on disk as running");
    app.bridge.shutdown().await.unwrap();
    std::fs::write(&store, left).unwrap();

    let app = open(&dir, true).await;
    app.wait(id, "completed").await;
    assert_eq!(std::fs::read(dir.join("downloads").join("k.bin")).unwrap(), body.to_vec());
    app.bridge.shutdown().await.unwrap();
}

/// Queues, the schedule and the data allowance, as the app sends them.
#[tokio::test(flavor = "multi_thread")]
async fn queues_a_schedule_and_a_data_allowance_are_set_by_json() {
    let app = open(&scratch("plans"), false).await;
    let queue = app.call("create_queue", json!({ "name": "Night", "maxActive": 2 })).await;
    app.call("set_queue_limit", json!({ "queue": queue, "bps": 500_000 })).await;
    let mut rule = json!({ "queue": queue, "action": "start_queue", "days": [true, true, true, true, true, false, false], "minute": 90, "enabled": true });
    let id = app.call("add_schedule_rule", json!({ "rule": rule })).await;
    let next = app.call("next_wake", json!({})).await.as_i64().expect("something is planned");
    assert!(next > std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64);
    let seen = app.call("snapshot", json!({})).await;
    assert_eq!((&seen["schedule"][0]["id"], &seen["schedule"][0]["minute"]), (&id, &json!(90)));
    assert_eq!(seen["queues"][1]["limit_bps"], 500_000);
    rule["enabled"] = json!(false);
    app.call("update_schedule_rule", json!({ "rule_id": id, "rule": rule })).await;
    assert!(app.call("next_wake", json!({})).await.is_null());
    app.call("remove_schedule_rule", json!({ "rule_id": id })).await;

    let quota = app
        .call("add_quota", json!({ "quota": { "scope": { "kind": "metered" }, "period": { "kind": "monthly", "reset_day": 5 }, "limit_bytes": 5_000_000_000u64, "enabled": true, "warn_percent": 80 } }))
        .await;
    let all = app.call("quotas", json!({})).await;
    assert_eq!((&all[0]["quota"]["id"], &all[0]["used_bytes"], &all[0]["quota"]["period"]["reset_day"]), (&quota, &json!(0), &json!(5)));
    app.call("remove_quota", json!({ "quota_id": quota })).await;

    let p = app.call("preview_batch", json!({ "text": "http://e.example/[1-3].zip\nnonsense", "patterns": true })).await;
    assert_eq!((&p["new"], &p["invalid"]), (&json!(3), &json!(1)));
    app.bridge.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_are_followed_by_json_and_never_in_a_stores_copy() {
    let app = open(&scratch("store"), false).await;
    assert_eq!(app.call("update_status", json!({})).await, Value::Null, "a store updates this copy");
    assert_eq!(app.bridge.call("update_check", "{}").await.unwrap_err().code, "invalid_request");
    app.bridge.shutdown().await.unwrap();

    let dir = scratch("updates");
    let config: StartConfig =
        serde_json::from_value(json!({ "stateDir": dir.join("state"), "downloadDir": dir.join("downloads"), "versionCode": 8, "unattended": true })).unwrap();
    let mut config = Bridge::core_config(&config);
    let u = config.updater.clone().unwrap();
    assert_eq!((u.current_build, u.unattended_install, u.target.platform), (Some(8), true, "android"));
    config.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    let events = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sink = events.clone();
    let bridge = Bridge::open(config, Arc::new(move |s: String| sink.lock().unwrap().extend(serde_json::from_str::<Vec<Value>>(&s).unwrap()))).await.unwrap();
    let now: Value = bridge.call("update_status", "{}").await.unwrap();
    assert_eq!((&now["mode"], &now["waiting_for_idle"]), (&json!("notify"), &json!(false)), "{now}");
    let set = bridge.call("update_mode", r#"{"mode":"manual"}"#).await.unwrap();
    assert_eq!(set["mode"], "manual");
    assert!(bridge.call("update_mode", r#"{"mode":"always"}"#).await.is_err());
    // Nothing is ready, so nothing is handed over.
    assert_eq!(bridge.call("update_prepare", "{}").await.unwrap_err().code, "update");
    assert_eq!(bridge.call("active_work", "{}").await.unwrap()["downloads"], 0);
    let until = Instant::now() + Duration::from_secs(5);
    while !events.lock().unwrap().iter().any(|e| e["event"] == "update" && e["status"]["mode"] == "manual") {
        assert!(Instant::now() < until, "the app is told");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    bridge.shutdown().await.unwrap();
}
