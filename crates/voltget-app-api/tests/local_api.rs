// SPDX-License-Identifier: AGPL-3.0-only
//! The local API (B10) over its real pipe: the calls the command line
//! makes, the token, the bounds, and turning it off. One test: the pipe is
//! one per user, so its checks run in sequence.
//!
//! On Linux the "pipe" is the Unix socket in `$XDG_RUNTIME_DIR/voltget`.
#![cfg(any(windows, target_os = "linux"))]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use voltget_app_api::{CoreConfig, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_local_api::{Client, ClientError, ErrorCode};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(981),
        ipv6_if_index: 981,
        name: "Ethernet".into(),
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

async fn raw(line: &[u8]) -> Vec<String> {
    let name = voltget_local_api::pipe_name().unwrap();
    let pipe = voltget_browser::pipe::connect(&name, Duration::from_secs(2)).await.unwrap();
    let (r, mut w) = tokio::io::split(pipe);
    w.write_all(line).await.unwrap();
    w.flush().await.unwrap();
    let mut lines = tokio::io::BufReader::new(r).lines();
    let mut out = Vec::new();
    while let Ok(Ok(Some(l))) = tokio::time::timeout(Duration::from_secs(2), lines.next_line()).await {
        out.push(l);
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_command_lines_calls_work_over_the_pipe_and_nothing_else_does() {
    let dir = std::env::temp_dir().join(format!("voltget-local-api-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    let state: PathBuf = dir.join("state");
    let mut cfg = CoreConfig::new(&state, dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.local_api = true;
    let core = VoltGetCore::start(cfg).await.unwrap();
    if !core.local_api_listening() {
        eprintln!("skipped: another VoltGet already serves this user's local API");
        core.shutdown().await.unwrap();
        return;
    }
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(128 * 1024))).await.unwrap();

    let mut c = Client::connect(&state).await.unwrap();
    assert_eq!(c.call("version", Value::Null).await.unwrap()["protocol"], 1);
    let added = c.call("add", json!({ "url": origin.file_url(), "tags": ["cli"] })).await.unwrap();
    let id = added["id"].as_u64().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let info = c.call("info", json!({ "id": id })).await.unwrap();
        if info["summary"]["state"] == "completed" {
            assert_eq!(info["summary"]["tags"], json!(["cli"]));
            break;
        }
        assert!(Instant::now() < deadline, "never completed: {info}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let listed = c.call("list", json!({ "states": ["completed"] })).await.unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);

    // An address that is itself a signed link: the API says which file it
    // is, never the signature that makes it usable.
    let signed = format!("{}?X-Amz-Signature=s3cr3t-value&token=t0ken-value&name=file.bin", origin.file_url());
    let held = c.call("add", json!({ "url": signed, "start": false })).await.unwrap()["id"].as_u64().unwrap();
    let shown = c.call("info", json!({ "id": held })).await.unwrap().to_string();
    let all = c.call("list", Value::Null).await.unwrap().to_string();
    for text in [&shown, &all] {
        assert!(!text.contains("s3cr3t-value") && !text.contains("t0ken-value"), "a signature left through the API: {text}");
        assert!(text.contains("X-Amz-Signature=REDACTED") && text.contains("name=file.bin"), "{text}");
    }
    c.call("remove", json!({ "id": held })).await.unwrap();
    let queues = c.call("queues", Value::Null).await.unwrap();
    let main = queues[0]["name"].as_str().unwrap().to_string();
    c.call("queue.stop", json!({ "queue": main })).await.unwrap();
    c.call("queue.start", json!({ "queue": main })).await.unwrap();
    assert!(c.call("rules.test", json!({ "url": "https://example.invalid/a.iso" })).await.unwrap()["trace"].is_array());
    assert!(c.call("providers", Value::Null).await.unwrap().as_array().unwrap().iter().any(|p| p["id"] == "real_debrid"));
    assert_eq!(c.call("stats", json!({ "days": 1 })).await.unwrap()["completed"], 1);
    assert!(!c.call("journal", json!({ "id": id })).await.unwrap().as_array().unwrap().is_empty());

    // Refusals, with their codes.
    let err = |r: Result<Value, ClientError>| match r {
        Err(ClientError::Api(e)) => e.code,
        other => panic!("expected an API error, got {other:?}"),
    };
    assert_eq!(err(c.call("info", json!({ "id": 999_999 })).await), ErrorCode::NotFound);
    assert_eq!(err(c.call("no.such.method", Value::Null).await), ErrorCode::UnknownMethod);
    assert_eq!(err(c.call("add", json!({ "url": "javascript:alert(1)" })).await), ErrorCode::Invalid);

    // A wrong token is answered once and the connection closed.
    let answer = raw(b"{\"v\":1,\"token\":\"0000\",\"id\":7,\"method\":\"list\"}\n{\"v\":1,\"token\":\"0000\",\"id\":8,\"method\":\"list\"}\n").await;
    assert_eq!(answer.len(), 1, "{answer:?}");
    assert!(answer[0].contains("unauthorized"));
    // A line over the limit ends the connection.
    let mut long = vec![b'x'; voltget_local_api::MAX_MESSAGE + 10];
    long.push(b'\n');
    let answer = raw(&long).await;
    assert!(answer.len() <= 1 && answer.first().is_none_or(|a| a.contains("bad_request")), "{answer:?}");

    // Turned off, nothing listens, and a connection already open ends too
    // (found by the B19 review); turned on, it serves again.
    assert_eq!(c.call("version", Value::Null).await.unwrap()["protocol"], 1);
    core.set_local_api_enabled(false).await.unwrap();
    assert!(c.call("version", Value::Null).await.is_err(), "a connection open before it was turned off still works");
    drop(c);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(matches!(Client::connect(&state).await, Err(ClientError::NotRunning(_))), "still serving after being turned off");
    core.set_local_api_enabled(true).await.unwrap();
    let mut c = Client::connect(&state).await.unwrap();
    assert_eq!(c.call("version", Value::Null).await.unwrap()["protocol"], 1);

    // Removed with its file, which is another one by now: it stays, and the
    // answer says so (F01).
    let at = c.call("info", json!({ "id": id })).await.unwrap()["summary"]["destination"].as_str().unwrap().to_string();
    std::fs::remove_file(&at).unwrap();
    std::fs::write(&at, vec![7u8; 128 * 1024]).unwrap();
    // Scripts delete files once the user has allowed it.
    assert_eq!(err(c.call("remove", json!({ "id": id, "delete_file": true })).await), ErrorCode::Invalid);
    core.set_automation(voltget_app_api::automation::AutomationSettings { scripts_delete_files: true, ..Default::default() }).await.unwrap();
    let kept = c.call("remove", json!({ "id": id, "delete_file": true })).await.unwrap()["files_kept"].clone();
    assert_eq!((&kept["deleted"], &kept["kept_total"], &kept["kept"][0]["reason"]), (&json!(0), &json!(1), &json!("replaced")), "{kept}");
    assert_eq!(std::fs::read(&at).unwrap(), vec![7u8; 128 * 1024]);
    drop(c);
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
