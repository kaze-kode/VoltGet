// SPDX-License-Identifier: AGPL-3.0-only
//! A URL-resolver provider for tests only (built with `test-support`): it
//! behaves as the address it is asked about says, so every way a provider
//! can go wrong can be shown to fail one resolution and nothing else.
//!
//! The asked address's query picks the behaviour: `?to=<address>` answers
//! with that address; `?mode=hang`, `crash`, `garbage`, `huge`, `refuse`,
//! `login` and `file` misbehave as named.

use std::io::{BufRead, Write};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("--voltget-provider") {
        eprintln!("run by VoltGet only");
        std::process::exit(2);
    }
    // A provider gets a cleared environment: say so if it did not.
    if std::env::var_os("PATH").is_some() || std::env::var_os("USERPROFILE").is_some() {
        println!(r#"{{"error":"the environment was not cleared"}}"#);
        return;
    }
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).unwrap();
    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
    let asked = req["url"].as_str().unwrap_or_default().to_string();
    let query = asked.split_once('?').map(|(_, q)| q.to_string()).unwrap_or_default();
    let get = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(&format!("{k}="))).map(|v| urlencoding::decode(v).map(|s| s.into_owned()).unwrap_or_default());
    let out = std::io::stdout();
    let mut out = out.lock();
    match get("mode").as_deref() {
        Some("hang") => std::thread::sleep(std::time::Duration::from_secs(120)),
        Some("crash") => std::process::exit(3),
        Some("garbage") => {
            writeln!(out, "this is not JSON").unwrap();
        }
        Some("huge") => {
            let big = "x".repeat(200 * 1024);
            writeln!(out, r#"{{"url":"https://example.invalid/{big}"}}"#).unwrap();
        }
        Some("refuse") => {
            writeln!(out, r#"{{"error":"this host is not supported"}}"#).unwrap();
        }
        Some("login") => {
            writeln!(out, r#"{{"url":"https://user:pw@example.invalid/f"}}"#).unwrap();
        }
        Some("file") => {
            writeln!(out, r#"{{"url":"file:///C:/Windows/win.ini"}}"#).unwrap();
        }
        _ => {
            let to = get("to").unwrap_or_default();
            writeln!(out, "{}", serde_json::json!({ "url": to, "file_name": "resolved/../name.bin" })).unwrap();
        }
    }
}
