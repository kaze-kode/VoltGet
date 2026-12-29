// SPDX-License-Identifier: AGPL-3.0-only
//! Turning the local API off ends the connections already open, at once:
//! no request sent after `set_local_api_enabled(false)` has returned is
//! answered. Its own test binary: the pipe is one per user, so nothing else
//! may serve it meanwhile.
//!
//! Found by the MP3 final gate (`local_api.rs` failed 1 in 20 there): stopping
//! the listener only asked its task, and its connections, to be cancelled,
//! so a connection could still answer a request for a moment after "off".
//! Measured without the fix: 6 of 10 runs failed (1 to 4 of their 3,200
//! requests answered after "off"; 16 connections asking at once, 200 rounds).
//! With the fix
//! no request after "off" can be answered, whatever the timing.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use voltget_app_api::{CoreConfig, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_local_api::Client;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(982),
        ipv6_if_index: 982,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_request_is_answered_once_the_local_api_is_turned_off() {
    let dir = std::env::temp_dir().join(format!("voltget-local-api-off-{}", std::process::id()));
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
    let rounds = 200;
    let mut answered_after_off = 0;
    for round in 0..rounds {
        if round > 0 {
            core.set_local_api_enabled(true).await.unwrap();
        }
        let mut clients = Vec::new();
        for _ in 0..16 {
            let mut c = Client::connect(&state).await.unwrap();
            assert_eq!(c.call("version", Value::Null).await.unwrap()["protocol"], 1);
            clients.push(c);
        }
        core.set_local_api_enabled(false).await.unwrap();
        // Every connection asks at once, the moment "off" has returned.
        let asks: Vec<_> = clients.into_iter().map(|mut c| tokio::spawn(async move { c.call("version", Value::Null).await.is_ok() })).collect();
        for a in asks {
            if a.await.unwrap() {
                answered_after_off += 1;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(answered_after_off, 0, "{answered_after_off} of {} requests sent after the local API was turned off were answered", rounds * 16);
}
