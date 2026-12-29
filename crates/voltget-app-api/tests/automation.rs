// SPDX-License-Identifier: AGPL-3.0-only
//! What an AI agent can do over the local API, with the token of its own
//! (`docs/MCP.md`): its allow list, its own downloads, folders, addresses,
//! and being turned off. Over the real pipe, one per user, so the tests here
//! take turns, and are skipped while another VoltGet serves it
//! (`VOLTGET_DEV_PIPE_SUFFIX` gives a debug build a pipe of its own).
//!
//! "Another computer" is this machine's private LAN address, as in
//! `local_confinement.rs`.
#![cfg(any(windows, target_os = "linux"))]

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use voltget_app_api::automation::AutomationSettings;
use voltget_app_api::dto::{DownloadHold, ProxyInput, ProxyKind};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadSource, DownloadSourceKind, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_local_api::{Client, ClientError, ErrorCode, AGENT_TOKEN_FILE};
use voltget_testserver::{Behaviour, Route, TestOrigin, TestProxy, TestProxyKind};

static PIPE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn lan_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if v4.is_private() => Some(IpAddr::V4(v4)),
        _ => None,
    }
}

fn adapter(ip: IpAddr) -> NetInterface {
    let (index, v6) = (!ip.is_loopback())
        .then(|| voltget_core::interfaces::enumerate().ok())
        .flatten()
        .and_then(|all| all.into_iter().find(|i| i.ipv4.iter().any(|a| IpAddr::V4(*a) == ip)))
        .map(|r| (r.id.if_index, r.ipv6_if_index))
        .unwrap_or((984, 984));
    NetInterface {
        id: InterfaceId::new(index),
        ipv6_if_index: v6,
        name: "Office adapter".into(),
        description: "test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: match ip {
            IpAddr::V4(v4) => vec![v4],
            IpAddr::V6(_) => vec![],
        },
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

struct Set {
    dir: PathBuf,
    core: VoltGetCore,
}

impl Set {
    async fn start(name: &str, ip: IpAddr) -> Option<Self> {
        let dir = std::env::temp_dir().join(format!("voltget-automation-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter(ip)]);
        cfg.network_probe = Some(std::sync::Arc::new(|| true));
        cfg.local_api = true;
        let core = VoltGetCore::start(cfg).await.unwrap();
        if !core.local_api_listening() {
            eprintln!("skipped: another VoltGet already serves this user's local API");
            core.shutdown().await.unwrap();
            return None;
        }
        Some(Self { dir, core })
    }

    fn state(&self) -> PathBuf {
        self.dir.join("state")
    }

    async fn allow(&self, change: impl FnOnce(&mut AutomationSettings)) {
        let mut a = self.core.automation().await;
        a.mcp_enabled = true;
        change(&mut a);
        self.core.set_automation(a).await.unwrap();
    }

    async fn agent(&self) -> Client {
        Client::connect_agent(&self.state()).await.unwrap()
    }

    async fn end(self) {
        self.core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn refusal(r: Result<Value, ClientError>) -> (ErrorCode, String) {
    match r {
        Err(ClientError::Api(e)) => (e.code, e.message),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn loopback() -> IpAddr {
    "127.0.0.1".parse().unwrap()
}

async fn add(c: &mut Client, item: Value) -> Value {
    c.call("add", json!({ "items": [item], "start": false })).await.unwrap()["results"][0].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_has_no_way_in_until_it_is_let_in_and_none_after() {
    let _turn = PIPE.lock().await;
    let Some(s) = Set::start("door", loopback()).await else { return };
    assert!(matches!(Client::connect_agent(&s.state()).await, Err(ClientError::NotRunning(_))), "off by default");
    assert!(!s.state().join(AGENT_TOKEN_FILE).exists());

    s.allow(|_| ()).await;
    let first = std::fs::read_to_string(s.state().join(AGENT_TOKEN_FILE)).unwrap();
    assert_ne!(first.trim(), voltget_local_api::read_token(&s.state()).unwrap(), "a token of its own");
    let mut agent = s.agent().await;
    let v = agent.call("version", Value::Null).await.unwrap();
    assert_eq!(v["permissions"], json!({ "add": true, "see_all": false, "manage": false, "limits": false }));
    assert!(s.core.automation_status().agents_ready);
    assert_eq!(s.core.automation_status().agent_connections, 1);

    // The command line off: agents go on, scripts do not.
    let mut script = Client::connect(&s.state()).await.unwrap();
    script.call("version", Value::Null).await.unwrap();
    s.core.set_local_api_enabled(false).await.unwrap();
    assert!(script.call("version", Value::Null).await.is_err());
    agent.call("version", Value::Null).await.unwrap();
    s.core.set_local_api_enabled(true).await.unwrap();

    // Off: the open connection answers nothing more, the token is gone and
    // stays refused when agents are turned on again.
    let mut open: Vec<Client> = Vec::new();
    for _ in 0..4 {
        let mut c = s.agent().await;
        c.call("version", Value::Null).await.unwrap();
        open.push(c);
    }
    open.push(agent);
    let mut a = s.core.automation().await;
    a.mcp_enabled = false;
    s.core.set_automation(a).await.unwrap();
    let asked: Vec<_> = open.into_iter().map(|mut c| tokio::spawn(async move { c.call("version", Value::Null).await.is_ok() })).collect();
    for a in asked {
        assert!(!a.await.unwrap(), "answered after agents were turned off");
    }
    assert!(!s.state().join(AGENT_TOKEN_FILE).exists());
    s.allow(|_| ()).await;
    let second = std::fs::read_to_string(s.state().join(AGENT_TOKEN_FILE)).unwrap();
    assert_ne!(first, second, "an old token never comes back");
    std::fs::write(s.state().join(AGENT_TOKEN_FILE), &first).unwrap();
    assert_eq!(refusal(s.agent().await.call("version", Value::Null).await).0, ErrorCode::Unauthorized);
    std::fs::write(s.state().join(AGENT_TOKEN_FILE), &second).unwrap();

    // A few agent connections at most: scripts always find a place.
    let mut held = Vec::new();
    let mut turned_away = 0;
    for _ in 0..12 {
        let mut c = s.agent().await;
        match c.call("version", Value::Null).await {
            Ok(_) => held.push(c),
            Err(ClientError::Api(e)) if e.code == ErrorCode::Busy => turned_away += 1,
            Err(e) => panic!("{e}"),
        }
    }
    assert_eq!((held.len(), turned_away), (8, 4));
    Client::connect(&s.state()).await.unwrap().call("version", Value::Null).await.unwrap();
    s.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_sees_and_does_only_what_it_was_allowed() {
    let _turn = PIPE.lock().await;
    let Some(s) = Set::start("scope", loopback()).await else { return };
    s.allow(|_| ()).await;
    let mut c = s.agent().await;

    // The user's own downloads, one of them from a private window.
    let mut req = CreateDownloadRequest::new("https://user:hunter2@files.example/mine.zip?token=s3cr3t", "");
    req.start_immediately = false;
    let mine = s.core.create_download(req.clone()).await.unwrap().0;
    req.url = "https://files.example/private.zip".into();
    req.source = Some(DownloadSource { kind: DownloadSourceKind::BrowserHandoff, browser: Some("Chrome".into()), private: true });
    let private = s.core.create_download(req).await.unwrap().0;
    let its = add(&mut c, json!({ "url": "https://files.example/its.zip?Signature=s3cr3t&n=1" })).await["id"].as_u64().unwrap();

    let ids = |v: &Value| v["downloads"].as_array().unwrap().iter().map(|d| d["id"].as_u64().unwrap()).collect::<Vec<_>>();
    assert_eq!(ids(&c.call("list", Value::Null).await.unwrap()), [its]);
    for id in [mine, private, 999_999] {
        for m in ["info", "pause", "resume", "remove", "limit"] {
            let (code, why) = refusal(c.call(m, json!({ "id": id, "bps": 1000 })).await);
            // A download it may not see is not there, and does not say why.
            assert!(code == ErrorCode::NotFound || (m == "limit" && code == ErrorCode::Invalid), "{m} {id}: {why}");
        }
    }

    // Under the requests a second an agent has.
    tokio::time::sleep(Duration::from_secs(1)).await;
    // Everything the command line has and an agent does not, and one nobody has.
    for m in ["cancel", "retry", "export", "export.cancel", "export.retry", "cloud.destinations", "cloud.providers", "rules", "rules.test", "providers", "journal", "advice", "search", "settings", "x"] {
        assert_eq!(refusal(c.call(m, json!({ "id": its })).await).0, ErrorCode::UnknownMethod, "{m}");
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    for (m, p) in [("queues", json!({})), ("queue.stop", json!({ "queue": 1 })), ("queue.start", json!({ "queue": 1 })), ("stats", json!({})), ("limit", json!({ "id": its, "bps": 9 }))] {
        let (code, why) = refusal(c.call(m, p).await);
        assert!(code == ErrorCode::Invalid && why.contains("the user has not allowed this"), "{m}: {why}");
    }
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Unfinished: its part would go with it.
    let (_, why) = refusal(c.call("remove", json!({ "id": its, "delete_file": true })).await);
    assert!(why.contains("not finished"), "{why}");
    let net = c.call("network", Value::Null).await.unwrap().to_string();
    assert!(!net.contains("127.0.0.1") && !net.contains("Office"), "{net}");

    // Each permission opens what it names, at the next request.
    s.allow(|a| a.see_all = true).await;
    let all = c.call("list", Value::Null).await.unwrap();
    let mut seen = ids(&all);
    seen.sort_unstable();
    assert_eq!(seen, [mine, its], "never the private one");
    assert!(!all.to_string().contains("s3cr3t") && !all.to_string().contains("hunter2") && !all.to_string().contains("private"), "{all}");
    assert!(c.call("stats", Value::Null).await.unwrap().get("top_domains").is_none());
    assert_eq!(refusal(c.call("pause", json!({ "id": mine })).await).0, ErrorCode::Invalid, "seeing is not steering");
    assert_eq!(refusal(c.call("info", json!({ "id": private })).await).0, ErrorCode::NotFound);
    s.allow(|a| (a.manage, a.limits) = (true, true)).await;
    c.call("limit", json!({ "id": mine, "bps": 65536 })).await.unwrap();
    assert_eq!(c.call("info", json!({ "id": mine })).await.unwrap()["limit_bps"], 65536);
    c.call("queue.stop", json!({ "queue": 1 })).await.unwrap();
    assert!(!c.call("queues", Value::Null).await.unwrap().as_array().unwrap().is_empty());
    assert_eq!(refusal(c.call("info", json!({ "id": private })).await).0, ErrorCode::NotFound, "not even then");
    s.allow(|a| *a = AutomationSettings { mcp_enabled: true, add: false, ..Default::default() }).await;
    assert_eq!(refusal(c.call("add", json!({ "items": [{ "url": "https://files.example/a" }] })).await).0, ErrorCode::Invalid);

    // The journal says what was asked, and nothing about what.
    let log = s.core.journal(voltget_app_api::journal::JournalQuery { kinds: vec![voltget_app_api::journal::EventKind::AgentRequest], ..Default::default() }).await;
    assert!(log.iter().any(|e| e.code.as_deref() == Some("add") && e.detail.as_deref() == Some("done")));
    let text = serde_json::to_string(&log).unwrap();
    assert!(!text.contains("example") && !text.contains("zip"), "{text}");
    s.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_addresses_folders_and_numbers_have_bounds() {
    let _turn = PIPE.lock().await;
    let Some(s) = Set::start("bounds", loopback()).await else { return };
    let (extra, outside) = (s.dir.join("extra"), s.dir.join("outside"));
    std::fs::create_dir_all(&extra).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    s.allow(|a| a.folders = vec![extra.display().to_string()]).await;
    let mut c = s.agent().await;

    for url in [
        "http://127.0.0.1/a", "http://localhost:8080/a", "http://[::1]/a", "http://2130706433/a", "http://169.254.169.254/latest", "http://0.0.0.0/a",
        "https://user:pw@files.example/a", "file:///C:/Windows/win.ini", "javascript:alert(1)", "mms://files.example/a", "magnet:?xt=urn:btih:0", "", "x",
    ] {
        let r = add(&mut c, json!({ "url": url })).await;
        assert!(r["error"].is_string() && r["id"].is_null(), "{url}: {r}");
        tokio::time::sleep(Duration::from_millis(55)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    for f in [outside.display().to_string(), extra.join("..").join("outside").display().to_string(), "relative".into(), r"\\server\share".into(), r"\\?\C:\x".into()] {
        let (code, _) = refusal(c.call("add", json!({ "items": [{ "url": "https://files.example/a" }], "folder": f })).await);
        assert_eq!(code, ErrorCode::Invalid, "{f}");
    }
    for name in ["..\\up.exe", "a/b", "C:x"] {
        assert!(add(&mut c, json!({ "url": "https://files.example/a", "file_name": name })).await["error"].is_string(), "{name}");
    }
    let r = c.call("add", json!({ "items": [{ "url": "https://files.example/a.bin" }], "folder": extra.join("new").display().to_string(), "start": false })).await.unwrap();
    let id = r["results"][0]["id"].as_u64().unwrap();
    let at = c.call("info", json!({ "id": id })).await.unwrap()["saved_to"].as_str().unwrap().to_string();
    assert!(Path::new(&at).ends_with("extra/new/a.bin"), "{at}");

    // Not encrypted: it waits for the user, and an agent cannot say yes for them.
    let held = add(&mut c, json!({ "url": "http://files.example/plain.bin" })).await;
    assert_eq!(held["waiting_for_user"], true);
    assert_eq!(refusal(c.call("resume", json!({ "id": held["id"] })).await).0, ErrorCode::Invalid);

    // A magnet link, and one VoltGet has already.
    let link = "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a&dn=its";
    assert!(c.call("magnet", json!({ "url": link, "start": false })).await.unwrap()["id"].is_u64());
    let mut script = Client::connect(&s.state()).await.unwrap();
    let theirs = "magnet:?xt=urn:btih:d12fe1c06bba254a9dc9f519b335aa7c1367a88a&dn=theirs";
    assert!(script.call("add", json!({ "url": theirs, "start": false })).await.unwrap()["id"].is_u64(), "the command line takes magnet links too");
    assert!(refusal(c.call("magnet", json!({ "url": theirs })).await).1.contains("already"));
    // Nothing in a link is a way to reach this computer or the user's network.
    let sources = "&tr=http%3A%2F%2F127.0.0.1%3A9%2Fannounce&tr=udp%3A%2F%2F192.168.1.1%3A80&tr=udp%3A%2F%2F203.0.113.5%3A6969&tr=file%3A%2F%2F%2Fx\
        &ws=http%3A%2F%2F203.0.113.5%2Ff&ws=https%3A%2F%2F10.0.0.1%2Ff&ws=https%3A%2F%2Flocalhost%2Ff&ws=https%3A%2F%2F203.0.113.5%2Fkept&tr=https%3A%2F%2F203.0.113.5%2Fkept&x.pe=127.0.0.1%3A6881&x.pe=192.168.1.9%3A6881";
    let id = c.call("magnet", json!({ "url": format!("magnet:?xt=urn:btih:e12fe1c06bba254a9dc9f519b335aa7c1367a88a&dn=s{sources}"), "start": false })).await.unwrap()["id"].as_u64().unwrap();
    let link = s.core.get_download(DownloadId(id)).await.unwrap().summary.url;
    assert!(link.contains("203.0.113.5:6969"), "{link}");
    for gone in ["127.0.0.1", "192.168.", "10.0.0.1", "localhost", "file", "=http", "ws=", "kept"] {
        assert!(!link.contains(gone), "{gone}: {link}");
    }
    // An HTTP proxy carries no torrent, so it excuses no address either.
    let proxy = ProxyInput { kind: ProxyKind::Http, host: "203.0.113.9".into(), port: 8080, username: None, password: None, windows_sign_in: false, plain_http_via_get: false };
    s.core.set_proxy(Some(proxy)).await.unwrap();
    let id = c.call("magnet", json!({ "url": format!("magnet:?xt=urn:btih:f12fe1c06bba254a9dc9f519b335aa7c1367a88a&dn=s{sources}"), "start": false })).await.unwrap()["id"].as_u64().unwrap();
    let link = s.core.get_download(DownloadId(id)).await.unwrap().summary.url;
    assert!(link.contains("203.0.113.5:6969") && !link.contains("192.168.") && !link.contains("127.0.0.1"), "{link}");
    s.core.set_proxy(None).await.unwrap();
    // A list of files would come without an agent's bounds.
    let list = add(&mut c, json!({ "url": "https://files.example/many.meta4" })).await;
    assert!(list["error"].as_str().unwrap().contains("Metalink"), "{list}");
    assert_eq!(refusal(c.call("magnet", json!({ "url": "https://files.example/a" })).await).0, ErrorCode::Invalid);

    // Numbers.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let many = |n: usize| json!({ "items": (0..n).map(|i| json!({ "url": format!("https://files.example/m{i}") })).collect::<Vec<_>>(), "start": false });
    assert_eq!(refusal(c.call("add", many(51)).await).0, ErrorCode::Invalid);
    assert_eq!(refusal(c.call("add", many(50)).await).0, ErrorCode::Busy, "over a minute's worth, with those before it");
    let mut busy = 0;
    for _ in 0..40 {
        if matches!(c.call("version", Value::Null).await, Err(ClientError::Api(e)) if e.code == ErrorCode::Busy) {
            busy += 1;
        }
    }
    assert!(busy >= 10, "{busy}");
    script.call("version", Value::Null).await.unwrap();

    // A script deletes no file until it is allowed to.
    for (m, p) in [("add", json!({ "url": "https://files.example/x", "exports": [{ "destination": 1, "delete_local": true }] })), ("remove", json!({ "id": id, "delete_file": true })), ("export", json!({ "id": id, "destination": 1, "delete_local": true }))] {
        assert!(refusal(script.call(m, p).await).1.contains("may not delete files"), "{m}");
    }
    // No drive, share-less path or climb can be opened to agents.
    for f in ["C:\\", "relative", "C:\\a\\..\\b"] {
        let a = AutomationSettings { folders: vec![f.into()], ..s.core.automation().await };
        assert!(s.core.set_automation(a).await.is_err() || cfg!(not(windows)), "{f}");
    }
    s.end().await;
}

/// The whole way, against a server that is not this computer: added by an
/// agent, confirmed by the user, checked, followed, and taken off the list
/// with its file left. And a redirect into this computer goes nowhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_download_completes_is_checked_and_keeps_its_file() {
    let _turn = PIPE.lock().await;
    let ip = lan_ip().expect("this test needs a private LAN address");
    let Some(s) = Set::start("whole", ip).await else { return };
    let proxy = TestProxy::start_on(ip, TestProxyKind::Http, None).await.unwrap();
    s.core
        .set_proxy(Some(ProxyInput { kind: ProxyKind::Http, host: ip.to_string(), port: proxy.addr.port(), username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    s.allow(|_| ()).await;
    let body = Behaviour::pseudo_random(256 * 1024);
    let sha = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(&body))
    };
    let local = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let mut b = Behaviour::serving(body);
    b.routes.push(Route::redirect("/go.bin", local.file_url()));
    let origin = TestOrigin::start_on(SocketAddr::new(ip, 0), b).await.unwrap();
    let mut c = s.agent().await;

    let good = add(&mut c, json!({ "url": origin.file_url(), "file_name": "good.bin", "checksum": { "algorithm": "sha256", "value": sha } })).await["id"].as_u64().unwrap();
    let bad = add(&mut c, json!({ "url": origin.file_url(), "file_name": "bad.bin", "checksum": { "algorithm": "sha256", "value": "0".repeat(64) } })).await["id"].as_u64().unwrap();
    let sly = add(&mut c, json!({ "url": origin.url("/go.bin") })).await["id"].as_u64().unwrap();
    for id in [good, bad, sly] {
        s.core.release_hold(DownloadId(id), DownloadHold::InsecureConnection, true).await.unwrap();
    }
    let end = |id: u64| {
        let state = s.state();
        async move {
            let mut c = Client::connect_agent(&state).await.unwrap();
            let until = Instant::now() + Duration::from_secs(30);
            loop {
                let i = c.call("info", json!({ "id": id })).await.unwrap();
                if ["completed", "failed"].contains(&i["state"].as_str().unwrap()) {
                    return i;
                }
                assert!(Instant::now() < until, "{i}");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    };
    let i = end(good).await;
    assert_eq!((&i["state"], &i["checksum"]["verified"], &i["percent"]), (&json!("completed"), &json!(true), &json!(100.0)), "{i}");
    assert_eq!(end(bad).await["state"], "failed", "a wrong checksum is no success");
    let i = end(sly).await;
    assert_eq!((&i["state"], &i["error"]["code"]), (&json!("failed"), &json!("blocked_destination")), "{i}");
    assert_eq!(local.stats().total_requests.load(Ordering::Relaxed), 0, "this computer was reached");

    let file = PathBuf::from(c.call("info", json!({ "id": good })).await.unwrap()["saved_to"].as_str().unwrap());
    c.call("remove", json!({ "id": good, "delete_file": true })).await.unwrap();
    assert!(file.exists(), "taken off the list, never off the disk");
    assert_eq!(refusal(c.call("info", json!({ "id": good })).await).0, ErrorCode::NotFound);
    s.end().await;
}
