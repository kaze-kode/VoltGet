// SPDX-License-Identifier: AGPL-3.0-only
//! The command line against a running Core (B11): the real binary, the real
//! pipe, every exit code.

use std::process::Command;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(991),
        ipv6_if_index: 991,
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

/// Run `voltget` with `args` against the data folder `data`: exit code, stdout.
fn voltget(data: &std::path::Path, args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_voltget-cli")).args(args).arg("--data").arg(data).output().unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_command_line_drives_the_running_core_with_stable_exit_codes() {
    let data = std::env::temp_dir().join(format!("voltget-cli-control-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(data.join("downloads")).unwrap();
    let mut cfg = CoreConfig::new(data.join("state"), data.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.local_api = true;
    let core = VoltGetCore::start(cfg).await.unwrap();
    if !core.local_api_listening() {
        eprintln!("skipped: another VoltGet already serves this user's local API");
        core.shutdown().await.unwrap();
        return;
    }
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let url = origin.file_url();
    let d = data.clone();
    let (code, out) = tokio::task::spawn_blocking(move || voltget(&d, &["add", &url, "--tag", "cli", "--json"])).await.unwrap();
    assert_eq!(code, 0, "{out}");
    let id = serde_json::from_str::<serde_json::Value>(&out).unwrap()["id"].as_u64().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (d, i) = (data.clone(), id.clone());
        let (code, out) = tokio::task::spawn_blocking(move || voltget(&d, &["info", &i])).await.unwrap();
        assert_eq!(code, 0);
        if out.contains("(completed)") {
            assert!(out.contains("tags      cli"), "{out}");
            break;
        }
        assert!(Instant::now() < deadline, "{out}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // A Metalink file on this computer (MP3 Phase F): a download for each
    // file it names. Being on this computer says nothing about where the
    // document came from: its addresses are a document's and may not reach
    // this computer, so this one (the test origin, on loopback) is refused.
    let meta4 = data.join("tool.meta4");
    std::fs::write(
        &meta4,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="from-disk.bin"><size>65536</size><url priority="1">{}</url></file></metalink>"#,
            origin.file_url()
        ),
    )
    .unwrap();
    let (d, m) = (data.clone(), meta4.to_string_lossy().into_owned());
    let (code, out) = tokio::task::spawn_blocking(move || voltget(&d, &["add", &m, "--json"])).await.unwrap();
    assert_eq!(code, 0, "{out}");
    let ids = serde_json::from_str::<serde_json::Value>(&out).unwrap()["ids"].as_array().cloned().unwrap_or_default();
    assert_eq!(ids.len(), 1, "one download per file the document names: {out}");
    let from_disk = ids[0].as_u64().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (d, i) = (data.clone(), from_disk.clone());
        let (_, out) = tokio::task::spawn_blocking(move || voltget(&d, &["info", &i, "--json"])).await.unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_default();
        if v["summary"]["state"] == "failed" {
            assert_eq!(v["summary"]["error"]["code"], "blocked_destination", "{out}");
            break;
        }
        assert!(v["summary"]["state"] != "completed", "a document's address reached this computer: {out}");
        assert!(Instant::now() < deadline, "{out}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (d, i) = (data.clone(), id.clone());
    let checks = tokio::task::spawn_blocking(move || {
        vec![
            ("limit", voltget(&d, &["limit", &i, "500000"])),
            ("unlimit", voltget(&d, &["limit", &i, "off"])),
            ("cloud", voltget(&d, &["cloud", "list"])),
            ("no destination", voltget(&d, &["export", &i, "7"])),
            ("list", voltget(&d, &["list", "--state", "completed"])),
            ("stats", voltget(&d, &["stats", "--days", "1", "--json"])),
            ("missing", voltget(&d, &["info", "999999"])),
            ("usage", voltget(&d, &["pause", "seven"])),
            ("refused", voltget(&d, &["add", "javascript:alert(1)"])),
            ("queues", voltget(&d, &["queue", "list"])),
            ("wait", voltget(&d, &["wait", &i])),
            ("no delete", voltget(&d, &["remove", &i, "--delete-file"])),
            ("network", voltget(&d, &["network"])),
            ("formats", voltget(&d, &["formats", "file:///C:/x"])),
        ]
    })
    .await
    .unwrap();
    for (what, (code, out)) in &checks {
        match *what {
            "list" => assert!(*code == 0 && out.contains("completed"), "{out}"),
            "stats" => assert_eq!(serde_json::from_str::<serde_json::Value>(out).unwrap()["completed"], 1),
            "missing" => assert_eq!(*code, 4),
            "usage" => assert_eq!(*code, 2),
            "refused" => assert_eq!(*code, 5),
            "queues" | "wait" => assert_eq!(*code, 0, "{what}: {out}"),
            "no delete" | "formats" => assert_eq!(*code, 5, "{what}: {out}"),
            "network" => assert!(*code == 0 && out.contains("Ethernet"), "{out}"),
            "limit" | "unlimit" => assert_eq!(*code, 0, "{what}: {out}"),
            "cloud" => assert!(*code == 0 && out.contains("no destinations"), "{out}"),
            "no destination" => assert_eq!(*code, 5, "{out}"),
            _ => {}
        }
    }
    // A token that is not VoltGet's.
    let token_file = data.join("state").join("local-api.token");
    let real = std::fs::read_to_string(&token_file).unwrap();
    std::fs::write(&token_file, "0".repeat(64)).unwrap();
    let d = data.clone();
    assert_eq!(tokio::task::spawn_blocking(move || voltget(&d, &["list"])).await.unwrap().0, 6);
    std::fs::write(&token_file, real).unwrap();
    core.shutdown().await.unwrap();
    // Not running.
    let d = data.clone();
    assert_eq!(tokio::task::spawn_blocking(move || voltget(&d, &["list"])).await.unwrap().0, 3);
    let _ = std::fs::remove_dir_all(&data);
}

/// Program 07: `--version` answers on its own, with no VoltGet running, and
/// exits 0; an unknown option is a usage error (2).
#[test]
fn the_version_is_answered_without_the_app() {
    for flag in ["--version", "-V"] {
        let out = Command::new(env!("CARGO_BIN_EXE_voltget-cli")).arg(flag).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{flag}");
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(text.trim(), format!("voltget-cli {}", env!("CARGO_PKG_VERSION")), "{flag}");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_voltget-cli")).arg("--versions").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}
