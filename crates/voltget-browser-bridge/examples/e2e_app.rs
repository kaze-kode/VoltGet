// SPDX-License-Identifier: AGPL-3.0-only
//! A stand-in VoltGet for real-browser end-to-end validation.
//!
//! Runs the real Core and the real bridge server on the real per-user pipe,
//! serves test files from this machine's LAN address, and reports what happens
//! as JSON lines on stdout for the browser driver (`test-support/e2e/e2e-browser.mjs`).
//!
//! TEST-ONLY BEHAVIOUR: pairing requests are approved automatically so a
//! browser can be driven without a human, and the "Connection isn't secure"
//! decision the desktop window takes is taken here by JSON commands on stdin
//! from the test driver. This lives only in this example binary; the shipped
//! app always asks the user.
//!
//! Usage: e2e_app --expected-host <path to voltget-nm-host.exe> --dir <work dir>
//!        e2e_app --wire --dir <work dir>
//!
//! With `--wire` it takes no pipe at all, so it can run beside an installed
//! VoltGet: the driver (`test-support/e2e/voltcapture.mjs`) carries each
//! connection's frames over stdin and stdout to the same `handle_connection`.
//! The development pipe the owner rejected (ENG-081) stays rejected: nothing
//! outside the driver's own process can reach this.

use std::path::PathBuf;
use std::sync::Arc;

use voltget_app_api::{CoreConfig, CoreEvent, InterfaceSource, VoltGetCore};
use voltget_browser::origin::Allowlist;
use voltget_browser_bridge::{BridgeEvent, BridgeService, InsecureDecision, ServerConfig};
use voltget_browser::frame::{read_frame, write_frame};
use voltget_browser::origin::CallerOrigin;
use voltget_browser::protocol::HostPreface;
use voltget_testserver::{Behaviour, TestOrigin};
use serde_json::json;

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, bytes))
}

fn emit(v: serde_json::Value) {
    println!("{v}");
}

/// One connection over the driver's stdin and stdout: the native host's
/// preface, then what the driver sends. Dropping the sender closes it.
fn open_wire(service: Arc<BridgeService>, id: String, origin: CallerOrigin) -> tokio::sync::mpsc::UnboundedSender<Vec<u8>> {
    let (ours, theirs) = tokio::io::duplex(256 * 1024);
    tokio::spawn(async move {
        let _ = voltget_browser_bridge::server::handle_connection(theirs, &service, &Allowlist::builtin()).await;
    });
    let (mut rd, mut wr) = tokio::io::split(ours);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let preface = HostPreface { host_v: voltget_browser::PROTOCOL_VERSION, origin };
    let _ = tx.send(serde_json::to_vec(&preface).expect("preface"));
    tokio::spawn(async move {
        let answers = async {
            while let Ok(Some(frame)) = read_frame(&mut rd).await {
                let body: serde_json::Value = serde_json::from_slice(&frame).unwrap_or_default();
                emit(json!({"event": "wire", "id": id, "body": body}));
            }
        };
        let requests = async {
            while let Some(frame) = rx.recv().await {
                if write_frame(&mut wr, &frame).await.is_err() {
                    break;
                }
            }
        };
        // Either side ending drops both halves, as a closed pipe would.
        tokio::select! { _ = answers => {}, _ = requests => {} }
        emit(json!({"event": "wire_closed", "id": id}));
    });
    tx
}

/// As a task on a worker with an 8 MiB stack, as in `voltget-cli`: the
/// core's start overflows a debug build's 1 MiB main thread on Windows.
fn main() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(8 << 20).build().expect("a tokio runtime");
    if rt.block_on(async { tokio::spawn(run()).await }).is_err() {
        std::process::exit(101);
    }
}

async fn run() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let wire = args.iter().any(|a| a == "--wire");
    // Only the real native host may connect (ENG-081): the one named, or the
    // one built beside this example (target/<profile>/voltget-nm-host.exe).
    // Never an unchecked client.
    let expected_host = arg("--expected-host").map(PathBuf::from).unwrap_or_else(|| {
        let exe = std::env::current_exe().expect("this example's own path");
        exe.parent().and_then(|examples| examples.parent()).expect("target/<profile>/examples").join("voltget-nm-host.exe")
    });
    assert!(wire || expected_host.is_file(), "no native host at {}: build it (cargo build -p voltget-nm-host) or name it with --expected-host", expected_host.display());
    let dir = PathBuf::from(arg("--dir").expect("--dir"));
    std::fs::create_dir_all(dir.join("downloads")).unwrap();

    let adapter = voltget_core::interfaces::enumerate()
        .expect("adapters")
        .into_iter()
        .find(|i| i.is_usable() && i.primary_ipv4().is_some_and(|a| !a.is_loopback() && !a.is_link_local()))
        .expect("a non-loopback IPv4 adapter");
    let ip = adapter.primary_ipv4().unwrap();

    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter.clone()]);
    // FFmpeg and yt-dlp from the development cache, when it is named.
    if let Some(cache) = voltget_helpers::resolve::DevCache::from_env() {
        cfg.helpers = Some(Arc::new(voltget_helpers::Helpers::new(Box::new(cache), dir.join("helper-check"))));
    }
    let core = Arc::new(VoltGetCore::start(cfg).await.expect("core"));
    let service = Arc::new(BridgeService::new(core.clone(), &dir.join("browser"), "e2e").expect("bridge"));

    // Origins. Attachment disposition makes the browser download rather than
    // display; throttling keeps the browser's download in progress long enough
    // to observe the handoff. File names use an extension no other download
    // manager claims: IDM's network-level "Advanced Integration" answers
    // browser requests for its own file types (e.g. .bin) with
    // "204 Intercepted by the IDM Advanced Integration", so the browser would
    // never see a download at all.
    let file_body = Behaviour::pseudo_random(4 * 1024 * 1024);
    let mut b = Behaviour::serving(file_body.clone());
    b.content_disposition = Some("attachment; filename=\"voltget-e2e.vgtest\"".into());
    b.throttle_bps = Some(1_500_000);
    let file_origin = TestOrigin::start_on(format!("{ip}:0").parse().unwrap(), b).await.unwrap();

    let cookie_body = Behaviour::pseudo_random(2 * 1024 * 1024);
    let mut b = Behaviour::serving(cookie_body.clone());
    b.content_disposition = Some("attachment; filename=\"voltget-cookie.vgtest\"".into());
    b.require_cookie = Some("vgsession=e2e-cookie-value".into());
    b.throttle_bps = Some(1_000_000);
    let cookie_origin = TestOrigin::start_on(format!("{ip}:0").parse().unwrap(), b).await.unwrap();

    let mut b = Behaviour::serving(Behaviour::pseudo_random(2 * 1024 * 1024));
    b.content_disposition = Some("attachment; filename=\"voltget-private.vgtest\"".into());
    b.require_cookie = Some("vgprivate=only-in-private".into());
    b.throttle_bps = Some(1_000_000);
    let private_origin = TestOrigin::start_on(format!("{ip}:0").parse().unwrap(), b).await.unwrap();

    // Slow origins for the crash-reconciliation scenarios: the browser's own
    // download must still be running while a service worker is stopped.
    let slow = |name: &'static str| {
        let mut b = Behaviour::serving(Behaviour::pseudo_random(3 * 1024 * 1024));
        b.content_disposition = Some(format!("attachment; filename=\"{name}\""));
        b.throttle_bps = Some(150_000);
        b
    };
    let slow_a = TestOrigin::start_on(format!("{ip}:0").parse().unwrap(), slow("voltget-slow-a.vgtest")).await.unwrap();
    let slow_b = TestOrigin::start_on(format!("{ip}:0").parse().unwrap(), slow("voltget-slow-b.vgtest")).await.unwrap();

    // Refuses any request carrying the profile-1 session cookie: a download
    // from another profile must reach it without that cookie.
    let isolated_body = Behaviour::pseudo_random(1024 * 1024);
    let mut b = Behaviour::serving(isolated_body.clone());
    b.content_disposition = Some("attachment; filename=\"voltget-isolated.vgtest\"".into());
    b.forbid_cookie_containing = Some("vgsession=".into());
    b.throttle_bps = Some(500_000);
    let isolated = TestOrigin::start_on(format!("{ip}:0").parse().unwrap(), b).await.unwrap();

    // Pairing: auto-approve (test binary only) and report.
    let mut bridge_events = service.subscribe();
    let svc = service.clone();
    tokio::spawn(async move {
        while let Ok(ev) = bridge_events.recv().await {
            match &ev {
                BridgeEvent::PairingRequested(p) => {
                    emit(json!({"event": "pairing_requested", "code": p.code, "browser": p.browser, "extension_id": p.extension_id}));
                    let ok = svc.resolve_pairing(&p.pairing_id, true);
                    emit(json!({"event": "pairing_approved", "ok": ok}));
                }
                BridgeEvent::InsecureDownloadHeld(h) => {
                    emit(json!({"event": "download_held", "id": h.download_id, "host": h.host, "file_name": h.file_name, "private": h.private, "prompt": serde_json::to_string(h).unwrap_or_default()}));
                }
                // "Download with VoltGet": what the Add Download window would
                // open with. Whether a cookie came, never the cookie.
                BridgeEvent::ReviewRequested(links) => {
                    for l in links {
                        emit(json!({"event": "review_requested", "url": l.url, "referrer": l.referrer, "has_cookie": l.cookie.is_some(), "has_user_agent": l.user_agent.is_some()}));
                    }
                }
                // A media choice (media_v2) waits for the user's confirmation:
                // nothing exists until the driver decides, as the desktop
                // window would ({"cmd":"confirm"} or {"cmd":"dismiss"}).
                BridgeEvent::ConfirmDownload(v) => {
                    let items: Vec<_> = v.items.iter().map(|i| json!({"choice": i.choice, "file_name": i.file_name, "host": i.host, "media": i.media})).collect();
                    emit(json!({"event": "confirm_shown", "confirm_id": v.confirm_id, "items": items, "private": v.private}));
                }
                _ => {}
            }
        }
    });

    // Downloads.
    let mut core_events = core.subscribe_events();
    let c = core.clone();
    tokio::spawn(async move {
        while let Ok(ev) = core_events.recv().await {
            match ev {
                CoreEvent::DownloadCreated(s) => {
                    emit(json!({"event": "download_created", "id": s.id.0, "url": s.url}));
                }
                CoreEvent::DownloadCompleted { id, path, .. } => {
                    let d = c.get_download(id).await;
                    let sha = std::fs::read(&path).map(|b| sha256_hex(&b)).unwrap_or_default();
                    emit(json!({"event": "download_completed", "id": id.0, "path": path, "sha256": sha,
                        "bytes": d.map(|d| d.summary.downloaded_bytes)}));
                }
                CoreEvent::DownloadFailed { id, error } => {
                    emit(json!({"event": "download_failed", "id": id.0, "kind": format!("{:?}", error.kind), "message": error.message}));
                }
                _ => {}
            }
        }
    });

    if !wire {
        let pipe_name = voltget_browser::pipe::pipe_name().unwrap();
        let server_cfg = ServerConfig {
            pipe_name,
            expected_host,
            allowlist: Allowlist::builtin(),
        };
        let svc = service.clone();
        tokio::spawn(async move {
            if let Err(e) = voltget_browser_bridge::server::serve(svc, server_cfg).await {
                emit(json!({"event": "server_error", "message": e.to_string()}));
                std::process::exit(3);
            }
        });
    }

    emit(json!({
        "event": "ready",
        "ip": ip.to_string(),
        "file_url": file_origin.file_url(),
        "file_sha256": sha256_hex(&file_body),
        "cookie_sha256": sha256_hex(&cookie_body),
        "cookie_url": cookie_origin.file_url(),
        "cookie_host": ip.to_string(),
        "private_url": private_origin.file_url(),
        "slow_a_url": slow_a.file_url(),
        "isolated_url": isolated.file_url(),
        "isolated_sha256": sha256_hex(&isolated_body),
        "slow_b_url": slow_b.file_url(),
        "downloads": dir.join("downloads"),
    }));

    // Commands from the driver, one JSON object per line, until stdin closes:
    //   {"cmd":"decide_insecure","id":7,"decision":{"action":"download","trust_site":true}}
    //   {"cmd":"trust_http_site","host":"192.168.0.10"}
    //   {"cmd":"confirm","confirm_id":"…","start":true}    {"cmd":"dismiss","confirm_id":"…"}
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        while stdin.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
            let _ = tx.send(std::mem::take(&mut line));
        }
    });
    let mut wires = std::collections::HashMap::new();
    while let Some(line) = rx.recv().await {
        let Ok(cmd) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        match cmd["cmd"].as_str() {
            Some("decide_insecure") => {
                let id = cmd["id"].as_u64().unwrap_or(0);
                let result = match serde_json::from_value::<InsecureDecision>(cmd["decision"].clone()) {
                    Ok(d) => service.decide_insecure(id, d).await.map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                };
                emit(json!({"event": "insecure_decided", "id": id, "ok": result.is_ok(), "error": result.err()}));
            }
            Some("trust_http_site") => {
                let host = cmd["host"].as_str().unwrap_or("");
                let ok = service.trust_http_site(host).is_ok();
                emit(json!({"event": "http_site_trusted", "host": host, "ok": ok}));
            }
            Some("confirm") => {
                let id = cmd["confirm_id"].as_str().unwrap_or("");
                let start = cmd["start"].as_bool().unwrap_or(true);
                let (ids, error) = match service.confirm_pending(id, None, None, start).await {
                    Ok(ids) => (ids, None),
                    Err(e) => (Vec::new(), Some(e)),
                };
                emit(json!({"event": "confirm_decided", "confirm_id": id, "ok": error.is_none(), "ids": ids, "error": error}));
            }
            // {"cmd":"wire_open","id":"1","args":["chrome-extension://…/"]}: `args` as a browser gives its native host.
            Some("wire_open") if wire => {
                let id = cmd["id"].as_str().unwrap_or("").to_string();
                let from: Vec<String> = serde_json::from_value(cmd["args"].clone()).unwrap_or_default();
                match CallerOrigin::from_host_args(from) {
                    Some(origin) => drop(wires.insert(id.clone(), open_wire(service.clone(), id, origin))),
                    None => emit(json!({"event": "wire_closed", "id": id})),
                }
            }
            Some("wire") => {
                if let Some(tx) = wires.get(cmd["id"].as_str().unwrap_or("")) {
                    let _ = tx.send(cmd["body"].to_string().into_bytes());
                }
            }
            Some("wire_close") => {
                wires.remove(cmd["id"].as_str().unwrap_or(""));
            }
            Some("dismiss") => {
                let id = cmd["confirm_id"].as_str().unwrap_or("");
                service.dismiss_pending(id);
                emit(json!({"event": "confirm_dismissed", "confirm_id": id}));
            }
            _ => {}
        }
    }
    let _ = core.shutdown().await;
}
