// SPDX-License-Identifier: AGPL-3.0-only
//! `voltget-cli mcp` as an AI client runs it: the real program, its standard
//! input and output, against a running Core.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use voltget_app_api::automation::AutomationSettings;
use voltget_app_api::{CoreConfig, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};

struct Agent {
    child: Child,
    to: Option<ChildStdin>,
    from: Receiver<Value>,
    next: u64,
}

impl Agent {
    fn start(data: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_voltget-cli")).args(["mcp", "--data"]).arg(data).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let (tx, from) = channel();
        let out = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in out.lines() {
                let Ok(line) = line else { break };
                // Nothing but messages is ever written there.
                let v = serde_json::from_str(&line).unwrap_or_else(|_| json!({ "not_a_message": line }));
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        Self { to: child.stdin.take(), child, from, next: 0 }
    }

    fn send(&mut self, line: &str) {
        let to = self.to.as_mut().unwrap();
        to.write_all(line.as_bytes()).unwrap();
        to.write_all(b"\n").unwrap();
        to.flush().unwrap();
    }

    fn read(&self, within: Duration) -> Option<Value> {
        self.from.recv_timeout(within).ok()
    }

    /// Ask without waiting: the request's id.
    fn ask(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let line = json!({ "jsonrpc": "2.0", "id": self.next, "method": method, "params": params }).to_string();
        self.send(&line);
        self.next
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.ask(method, params);
        loop {
            let v = self.read(Duration::from_secs(40)).expect("an answer");
            if v["id"] == id {
                return v;
            }
        }
    }

    /// Whether it went well, and what it said.
    fn tool(&mut self, name: &str, args: Value) -> (bool, Value) {
        let v = self.rpc("tools/call", json!({ "name": name, "arguments": args }));
        let r = &v["result"];
        let text = r["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{v}"));
        (r["isError"] == false, serde_json::from_str(text).unwrap_or_else(|_| json!(text)))
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(993),
        ipv6_if_index: 993,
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
async fn an_ai_client_works_with_voltget_over_standard_input_and_output() {
    let data = std::env::temp_dir().join(format!("voltget-cli-mcp-{}", std::process::id()));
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
    let all = AutomationSettings { mcp_enabled: true, see_all: true, manage: true, limits: true, ..Default::default() };

    // Agents off: the server talks, and says what to do. The command line's
    // own token lies beside it and is not used.
    assert!(data.join("state").join("local-api.token").exists());
    let d = data.clone();
    tokio::task::spawn_blocking(move || {
        let mut a = Agent::start(&d);
        assert_eq!(a.rpc("tools/list", json!({}))["result"]["tools"].as_array().unwrap().len(), 16);
        let (good, why) = a.tool("list_downloads", json!({}));
        assert!(!good && why.as_str().unwrap().contains("MCP & CLI"), "{why}");
    })
    .await
    .unwrap();

    core.set_automation(all.clone()).await.unwrap();
    let d = data.clone();
    let mut a = tokio::task::spawn_blocking(move || {
        let mut a = Agent::start(&d);
        // An older client.
        let hello = a.rpc("initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } }));
        assert_eq!((&hello["result"]["protocolVersion"], &hello["result"]["serverInfo"]["version"]), (&json!("2025-06-18"), &json!(env!("CARGO_PKG_VERSION"))));
        a.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        // Damage does not end it.
        a.send("{ not json");
        assert_eq!(a.read(Duration::from_secs(10)).unwrap()["error"]["code"], -32700);
        a.send(r#"[1,2]"#);
        assert_eq!(a.read(Duration::from_secs(10)).unwrap()["error"]["code"], -32600);
        // A newer one, on the same process.
        let meta = json!({ "io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {} });
        assert_eq!(a.rpc("server/discover", json!({ "_meta": meta }))["result"]["supportedVersions"], json!(["2026-07-28"]));
        let r = a.rpc("tools/call", json!({ "name": "get_network_status", "_meta": meta }));
        assert_eq!((&r["result"]["resultType"], &r["result"]["isError"]), (&json!("complete"), &json!(false)), "{r}");

        // Every tool.
        let (_, r) = a.tool("add_downloads", json!({ "downloads": [{ "url": "https://files.example/a.bin" }, { "url": "http://127.0.0.1/x" }], "start": false }));
        let id = r["results"][0]["id"].as_u64().unwrap();
        assert!(r["results"][1]["error"].is_string(), "{r}");
        let (good, m) = a.tool("add_magnet", json!({ "magnet": "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88b&dn=t", "start": false }));
        assert!(good, "{m}");
        assert_eq!(a.tool("list_downloads", json!({ "text": "a.bin" })).1["downloads"][0]["id"], id);
        assert_eq!(a.tool("get_download", json!({ "id": id })).1["state"], "queued");
        let t = Instant::now();
        let (_, w) = a.tool("wait_for_download", json!({ "id": id, "timeout_seconds": 2 }));
        assert_eq!(w["finished"], false, "{w}");
        assert!((2..6).contains(&t.elapsed().as_secs()), "{:?}", t.elapsed());
        let (good, why) = a.tool("set_download_limit", json!({ "id": id, "bytes_per_second": 65536 }));
        assert!(good, "{why}");
        assert_eq!(a.tool("get_download", json!({ "id": id })).1["limit_bps"], 65536);
        assert!(a.tool("set_download_limit", json!({ "id": id, "bytes_per_second": null })).0);
        std::thread::sleep(Duration::from_millis(1100));
        // Its part would be lost, so it is not taken off the list.
        let r = a.tool("remove_from_list", json!({ "ids": [id, 99_999] })).1;
        assert!(r["results"].as_array().unwrap().iter().all(|r| r["error"].is_string()), "{r}");
        assert!(!a.tool("remove_from_list", json!({ "ids": [id], "delete_file": true })).0);
        for t in ["pause_downloads", "resume_downloads"] {
            assert_eq!(a.tool(t, json!({ "ids": [99_999] })).1["results"][0]["id"], 99_999);
        }
        assert!(a.tool("stop_queue", json!({ "queue": 1 })).0);
        assert!(!a.tool("list_queues", json!({})).1.as_array().unwrap().is_empty());
        assert!(a.tool("start_queue", json!({ "queue": 1 })).0);
        assert_eq!(a.tool("get_statistics", json!({ "days": 1 })).1["completed"], 0);
        for (tool, args) in [
            ("get_video_formats", json!({ "page_url": "http://127.0.0.1/watch" })),
            ("get_video_formats", json!({ "page_url": "file:///C:/x" })),
            ("download_video", json!({ "analysis_id": "none", "option_id": "v1" })),
        ] {
            assert!(!a.tool(tool, args.clone()).0, "{tool} {args}");
        }
        std::thread::sleep(Duration::from_millis(1100));

        // Side by side: ten long waits do not hold up a short question, and
        // a cancelled one is never answered.
        let waits: Vec<u64> = (0..10).map(|_| a.ask("tools/call", json!({ "name": "wait_for_download", "arguments": { "id": id, "timeout_seconds": 30 } }))).collect();
        std::thread::sleep(Duration::from_millis(1500));
        let t = Instant::now();
        assert!(a.tool("get_network_status", json!({})).0);
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        for w in &waits {
            a.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": w } }).to_string());
        }
        assert!(a.read(Duration::from_secs(3)).is_none(), "a cancelled call was answered");
        a.ask("tools/call", json!({ "name": "wait_for_download", "arguments": { "id": id, "timeout_seconds": 30 } }));
        std::thread::sleep(Duration::from_millis(300));
        a
    })
    .await
    .unwrap();

    // Turned off while one waits: it ends at once, with nothing learnt.
    core.set_automation(AutomationSettings { mcp_enabled: false, ..all }).await.unwrap();
    tokio::task::spawn_blocking(move || {
        let v = a.read(Duration::from_secs(8)).expect("the wait ended");
        assert_eq!(v["result"]["isError"], true, "{v}");
        // Its input closed, it goes by itself.
        a.to = None;
        let until = Instant::now() + Duration::from_secs(10);
        while a.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < until, "still running after its input was closed");
            std::thread::sleep(Duration::from_millis(50));
        }
    })
    .await
    .unwrap();
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&data);
}
