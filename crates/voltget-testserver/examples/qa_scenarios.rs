// SPDX-License-Identifier: AGPL-3.0-only
//! Every HTTP, FTP, proxy and MMS behaviour the full-application QA drives
//! through the running desktop app, on one LAN address.
//!
//!   cargo run -p voltget-testserver --example qa_scenarios -- --host <lan ip> [--asf <file>]
//!
//! The running app cannot reach loopback (it binds every socket to a real
//! adapter), so everything listens on `--host`. Prints one JSON line per
//! scenario — `{"name", "url", "size", "sha256"}` — then `{"ready": true}`.
//! The 5 GiB scenario's hash follows later on its own line, when computed.
//!
//! Commands on stdin, one per line, each answered with one JSON line:
//!
//!   stats <name>          what the server saw
//!   outage <name> on|off  reset every response after 0 bytes, or stop
//!   status <name> <code>  answer every request with <code> (0: stop)
//!
//! Development only.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use sha2::{Digest, Sha256};
use voltget_testserver::ftp::{FtpBehaviour, TestFtp};
use voltget_testserver::mmsh::TestMmsh;
use voltget_testserver::{Behaviour, BoundLinks, LoginScheme, TestLogin, TestOrigin, TestProxy, TestProxyKind};

const MIB: usize = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn line(name: &str, url: &str, size: Option<u64>, sha256: Option<String>, extra: serde_json::Value) {
    let mut v = serde_json::json!({ "name": name, "url": url, "size": size, "sha256": sha256 });
    if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    println!("{v}");
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let host: IpAddr = arg("--host").expect("--host <lan ip>").parse().expect("an IP address");
    let base_port: u16 = arg("--port").map(|p| p.parse().unwrap()).unwrap_or(47400);

    let mut origins: BTreeMap<&'static str, TestOrigin> = BTreeMap::new();
    let mut port = base_port;
    let mut start = |b: Behaviour| {
        port += 1;
        let at = std::net::SocketAddr::new(host, port);
        async move { TestOrigin::start_on(at, b).await }
    };

    // Known length, ranges, a steady 4 MiB/s: segmented and resumable.
    let body = Behaviour::pseudo_random(32 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(4 * MIB as u64);
    let o = start(b).await?;
    line("known", &o.file_url(), Some(body.len() as u64), Some(sha(&body)), serde_json::json!({}));
    origins.insert("known", o);

    // No Content-Length, no ranges: one stream to the end.
    let body = Behaviour::pseudo_random(12 * MIB + 12345);
    let mut b = Behaviour::serving(body.clone());
    b.send_length = false;
    b.support_ranges = false;
    b.advertise_accept_ranges = false;
    b.throttle_bps = Some(3 * MIB as u64);
    let o = start(b).await?;
    line("unknown", &o.file_url(), None, Some(sha(&body)), serde_json::json!({}));
    origins.insert("unknown", o);

    // Length known, ranges refused: one connection; a pause restarts it.
    let body = Behaviour::pseudo_random(16 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.support_ranges = false;
    b.advertise_accept_ranges = false;
    b.throttle_bps = Some(2 * MIB as u64);
    let o = start(b).await?;
    line("noranges", &o.file_url(), Some(body.len() as u64), Some(sha(&body)), serde_json::json!({}));
    origins.insert("noranges", o);

    // Slow and ranged: long enough to pause, quit, restart and resume.
    let body = Behaviour::pseudo_random(48 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(MIB as u64);
    let o = start(b).await?;
    line("resume", &o.file_url(), Some(body.len() as u64), Some(sha(&body)), serde_json::json!({}));
    origins.insert("resume", o);

    // Outage: the driver turns resets on mid-download, then off again.
    let body = Behaviour::pseudo_random(24 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(2 * MIB as u64);
    let o = start(b).await?;
    line("outage", &o.file_url(), Some(body.len() as u64), Some(sha(&body)), serde_json::json!({}));
    origins.insert("outage", o);

    // 429 and 503 with Retry-After, cleared by the driver.
    for (name, code, after) in [("s429", 429u16, 2u64), ("s503", 503, 3)] {
        let body = Behaviour::pseudo_random(4 * MIB);
        let mut b = Behaviour::serving(body.clone());
        b.force_status = Some(code);
        b.retry_after_secs = Some(after);
        let o = start(b).await?;
        line(name, &o.file_url(), Some(body.len() as u64), Some(sha(&body)), serde_json::json!({ "retry_after": after }));
        origins.insert(name, o);
    }

    // Logins the origin demands: Basic, and Digest (SHA-256).
    for (name, scheme) in [("basic", LoginScheme::Basic), ("digest", LoginScheme::DigestSha256)] {
        let body = Behaviour::pseudo_random(6 * MIB);
        let mut b = Behaviour::serving(body.clone());
        b.require_login = Some(TestLogin::new("qa-user", "qa-pass-7", scheme));
        b.throttle_bps = Some(4 * MIB as u64);
        let o = start(b).await?;
        line(name, &o.file_url(), Some(body.len() as u64), Some(sha(&body)), serde_json::json!({ "user": "qa-user", "pass": "qa-pass-7" }));
        origins.insert(name, o);
    }

    // A cookie every ranged request must carry.
    let body = Behaviour::pseudo_random(8 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.require_cookie = Some("qa_session=c00k1e".into());
    b.throttle_bps = Some(4 * MIB as u64);
    let o = start(b).await?;
    line("cookie", &o.file_url(), Some(body.len() as u64), Some(sha(&body)), serde_json::json!({ "cookie": "qa_session=c00k1e" }));
    origins.insert("cookie", o);

    // A redirect to another origin that serves the file.
    let body = Behaviour::pseudo_random(8 * MIB);
    let target = start(Behaviour::serving(body.clone())).await?;
    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.redirect_to = Some((302, target.file_url()));
    let o = start(b).await?;
    line("redirect", &o.url("/redirect-to"), Some(body.len() as u64), Some(sha(&body)), serde_json::json!({ "target": target.file_url() }));
    origins.insert("redirect", o);
    origins.insert("redirect-target", target);

    // Offsets past 4 GiB: a 5 GiB resource generated on the fly.
    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.virtual_len = Some(5 * GIB);
    let o = start(b).await?;
    line("large", &o.file_url(), Some(5 * GIB), None, serde_json::json!({}));
    origins.insert("large", o);

    // Multi-WAN: `--sources <ip,ip,…>` names this PC's adapters, each capped
    // at its own rate (8, 6, 3, 2 MiB/s), so a transfer over them shows real
    // and different contributions. 3 GiB, generated on the fly.
    let sources: Vec<IpAddr> = arg("--sources").map(|v| v.split(',').filter_map(|x| x.parse().ok()).collect()).unwrap_or_default();
    let caps = |scale: u64| sources.iter().zip([8u64, 6, 3, 2]).map(|(ip, c)| (*ip, c * MIB as u64 / scale)).collect::<Vec<_>>();
    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.virtual_len = Some(3 * GIB);
    b.link_capacity_by_source = caps(1);
    let o = start(b).await?;
    line("multi", &o.file_url(), Some(3 * GIB), None, serde_json::json!({}));
    origins.insert("multi", o);

    // Links issued per network (a file host's shape, generically):
    // `/get/<key>` sends each address to a link of its own, which serves no
    // other. `expire bound <ip>` expires that address's link, so its next
    // request is turned away and the engine gets it a new one — the
    // Progress window's "Refreshing source…".
    let body = Behaviour::pseudo_random(160 * MIB);
    let mut b = Behaviour::serving(body.clone());
    b.etag = None;
    b.last_modified = None;
    b.link_capacity_by_source = caps(2);
    b.bound_links = Some(BoundLinks::new("qabound"));
    let o = start(b).await?;
    line("bound", &o.url("/get/qabound"), Some(body.len() as u64), Some(sha(&body)), serde_json::json!({}));
    origins.insert("bound", o);

    // Through a proxy, HTTP and SOCKS5, each with a login.
    let http = TestProxy::start_on(host, TestProxyKind::Http, Some(("proxy-user", "proxy-pass"))).await?;
    let socks = TestProxy::start_on(host, TestProxyKind::Socks5, Some(("proxy-user", "proxy-pass"))).await?;
    println!(
        "{}",
        serde_json::json!({ "name": "proxy", "http": format!("{host}:{}", http.port()), "socks5": format!("{host}:{}", socks.port()), "user": "proxy-user", "pass": "proxy-pass" })
    );

    // FTP with resume (the first data connection drops), anonymous.
    let body = Behaviour::pseudo_random(10 * MIB);
    let mut fb = FtpBehaviour::serving("/pub/qa-ftp.bin", body.clone());
    fb.throttle_bps = Some(2 * MIB as u64);
    fb.drop_first_after = Some(3 * MIB as u64);
    let ftp = TestFtp::start_on(host, fb).await?;
    let ftp_url = format!("ftp://{host}:{}/pub/qa-ftp.bin", ftp.port);
    line("ftp", &ftp_url, Some(body.len() as u64), Some(sha(&body)), serde_json::json!({}));

    // MMS, when the driver made an ASF file with the approved FFmpeg.
    let mms = match arg("--asf") {
        Some(p) => {
            let asf = std::fs::read(p)?;
            let m = TestMmsh::start_on(host, &asf).await?;
            line("mms", &m.url("mms", "/live/qa-talk.wmv"), None, None, serde_json::json!({}));
            Some(m)
        }
        None => None,
    };

    println!("{}", serde_json::json!({ "ready": true }));

    // The 5 GiB hash, off the async threads.
    std::thread::spawn(|| {
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 4 * MIB];
        let mut at = 0u64;
        while at < 5 * GIB {
            for (i, x) in buf.iter_mut().enumerate() {
                *x = voltget_testserver::virtual_byte(at + i as u64);
            }
            h.update(&buf);
            at += buf.len() as u64;
        }
        println!("{}", serde_json::json!({ "name": "large", "sha256": hex::encode(h.finalize()) }));
    });

    // Commands.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let mut l = String::new();
        while std::io::stdin().read_line(&mut l).map(|n| n > 0).unwrap_or(false) {
            let _ = tx.send(l.trim().to_string());
            l.clear();
        }
    });
    while let Some(cmd) = rx.recv().await {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        let reply = match parts.as_slice() {
            ["stats", "proxy"] => serde_json::json!({
                "http_clients": http.stats.clients().values().sum::<u64>(),
                "socks5_clients": socks.stats.clients().values().sum::<u64>(),
            }),
            ["stats", "ftp"] => serde_json::json!({
                "rest": ftp.stats.rest_offsets.lock().unwrap().clone(),
                "commands": ftp.stats.commands.lock().unwrap().len(),
            }),
            ["stats", "mms"] => match &mms {
                Some(m) => serde_json::json!({ "requests": m.stats.requests.load(Ordering::Relaxed), "plays": m.stats.plays.load(Ordering::Relaxed) }),
                None => serde_json::json!({ "error": "no --asf" }),
            },
            ["stats", name] => match origins.get(name) {
                Some(o) => {
                    let s = o.stats();
                    let lives = s.lives();
                    serde_json::json!({
                        "requests": s.total_requests.load(Ordering::Relaxed),
                        "ranged": s.ranged_requests.load(Ordering::Relaxed),
                        // What the responses promised, and what they actually
                        // handed to the socket (finished responses only).
                        "bytes": s.bytes_served.load(Ordering::Relaxed),
                        "sent": lives.iter().map(|l| l.sent).sum::<u64>(),
                        "abandoned": lives.iter().filter(|l| l.abandoned()).count(),
                        "peak": s.peak_concurrency(),
                        "cookie": s.header_seen("cookie").is_some(),
                        "auth_challenges": s.login.challenges.load(Ordering::Relaxed),
                    })
                }
                None => serde_json::json!({ "error": "no such scenario" }),
            },
            ["outage", name, on] => match origins.get(name) {
                Some(o) => {
                    let on = *on == "on";
                    o.set(|b| b.fail_after_bytes = on.then_some(0));
                    serde_json::json!({ "outage": on })
                }
                None => serde_json::json!({ "error": "no such scenario" }),
            },
            // Hold every new response this long (0: stop), so a step that is
            // normally over in a moment — a network getting a new link — can
            // be seen. Responses already streaming carry on.
            ["delay", name, ms] => match origins.get(name) {
                Some(o) => {
                    let ms: u64 = ms.parse().unwrap_or(0);
                    o.set(|b| b.response_delay = (ms > 0).then(|| Duration::from_millis(ms)));
                    serde_json::json!({ "delay_ms": ms })
                }
                None => serde_json::json!({ "error": "no such scenario" }),
            },
            ["expire", name, ip] => match (origins.get(name), ip.parse::<IpAddr>()) {
                (Some(o), Ok(ip)) => {
                    o.set(|b| {
                        if let Some(l) = b.bound_links.as_mut() {
                            l.expire(ip)
                        }
                    });
                    serde_json::json!({ "expired": ip.to_string() })
                }
                _ => serde_json::json!({ "error": "no such scenario or address" }),
            },
            // Turn one address away with `code` (a redirect or a refusal, as a
            // file host does to an address its link was not issued to); 0
            // lets it back in.
            ["refuse", name, ip, code] => match (origins.get(name), ip.parse::<IpAddr>()) {
                (Some(o), Ok(ip)) => {
                    let code: u16 = code.parse().unwrap_or(0);
                    o.set(|b| {
                        b.refuse_sources.retain(|(a, _)| *a != ip);
                        if code != 0 {
                            b.refuse_sources.push((ip, code));
                        }
                    });
                    serde_json::json!({ "refused": ip.to_string(), "code": code })
                }
                _ => serde_json::json!({ "error": "no such scenario or address" }),
            },
            ["status", name, code] => match origins.get(name) {
                Some(o) => {
                    let code: u16 = code.parse().unwrap_or(0);
                    o.set(|b| b.force_status = (code != 0).then_some(code));
                    serde_json::json!({ "status": code })
                }
                None => serde_json::json!({ "error": "no such scenario" }),
            },
            _ => serde_json::json!({ "error": "unknown command" }),
        };
        println!("{reply}");
    }
    tokio::time::sleep(Duration::from_millis(1)).await;
    Ok(())
}
