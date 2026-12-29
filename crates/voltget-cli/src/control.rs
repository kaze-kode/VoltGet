// SPDX-License-Identifier: AGPL-3.0-only
//! Controlling the running VoltGet (B11): every command here is a call to
//! its local API, the same Core methods the desktop app uses. Nothing here
//! downloads by itself.
//!
//! Exit codes are stable (`docs/CLI.md`):
//!
//! | code | meaning |
//! |---|---|
//! | 0 | done |
//! | 2 | the command line was wrong |
//! | 3 | VoltGet is not running, or its local API is off |
//! | 4 | no such download, queue or rule |
//! | 5 | refused: bad parameters, or not in this state |
//! | 6 | the token was refused |
//! | 7 | anything else |

use std::path::PathBuf;

use serde_json::{json, Value};
use voltget_local_api::{Client, ClientError, ErrorCode};

pub const COMMANDS: &[&str] = &["add", "list", "info", "pause", "resume", "retry", "cancel", "remove", "limit", "export", "cloud", "queue", "rule", "provider", "stats", "journal", "advice", "version", "wait", "formats", "video", "network", "mcp"];

pub const EXIT_USAGE: i32 = 2;
pub const EXIT_NOT_RUNNING: i32 = 3;
pub const EXIT_NOT_FOUND: i32 = 4;
pub const EXIT_REFUSED: i32 = 5;
pub const EXIT_UNAUTHORIZED: i32 = 6;
pub const EXIT_OTHER: i32 = 7;

pub fn usage() -> &'static str {
    r#"CONTROLLING THE RUNNING VOLTGET:
  voltget add <url|magnet> [--folder DIR] [--name NAME] [--no-start] [--queue Q]
                    [--category ID] [--tag T]... [--mirror URL]... [--sha256 HEX]
                    [--export DESTINATION]...       Export it once it completes
  voltget list [--state STATE]...          Downloads (queued, downloading, paused,
                                           completed, failed, cancelled)
  voltget info <id>                        One download, in full
  voltget wait <id> [--timeout SECONDS]    Wait until it completes (exit 0) or
                                           stops for another reason (exit 5)
  voltget formats <page>                   What a page's video can be saved as
  voltget video <analysis> <format> [--output original|mp4|mkv]
                    [--folder DIR] [--name NAME] [--no-start]
                                           Save exactly that one (ids from formats)
  voltget pause|resume|retry|cancel <id>
  voltget remove <id> [--delete-file]      Forget it (and delete its file, once
                                           allowed in Options, MCP & CLI)
  voltget limit <id> <bytes-per-second|off>
  voltget cloud list                       Cloud Export destinations
  voltget export <id> <destination> [--delete-local]
                                           Export a completed download; with
                                           --delete-local the local copy goes
                                           once the upload is verified
  voltget export cancel|retry <id> <export>
  voltget queue list | start <name|id> | stop <name|id>
  voltget rule list | test <url> [--name NAME] [--mime TYPE] [--size BYTES]
  voltget provider list
  voltget stats [--days N]                 What was downloaded and how it went
  voltget journal [<id>] [--limit N]       What happened, newest first
  voltget advice <id>                      What is wrong and what would help
  voltget network                          The adapters VoltGet can use
  voltget mcp                              Serve AI agents over standard input and
                                           output (docs/MCP.md)
  voltget version

  --json       The answer as JSON, exactly as VoltGet gave it
  --data DIR   VoltGet's data folder (default %APPDATA%\com.voltget.desktop
               on Windows, ~/.local/share/com.voltget.desktop on Linux,
               or VOLTGET_DATA)

EXIT CODES: 0 done, 2 bad command line, 3 VoltGet not running, 4 not found,
5 refused, 6 token refused, 7 other."#
}

struct Args {
    positional: Vec<String>,
    flags: Vec<(String, Option<String>)>,
    json: bool,
    data: Option<PathBuf>,
}

impl Args {
    fn parse(raw: &[String]) -> Result<Self, String> {
        const SWITCHES: &[&str] = &["--no-start", "--delete-file", "--delete-local"];
        const VALUED: &[&str] = &["--folder", "--name", "--queue", "--category", "--tag", "--mirror", "--sha256", "--export", "--state", "--days", "--limit", "--mime", "--size", "--data", "--timeout", "--output"];
        let (mut positional, mut flags, mut json, mut data) = (Vec::new(), Vec::new(), false, None);
        let mut i = 0;
        while i < raw.len() {
            let a = &raw[i];
            if a == "--json" {
                json = true;
            } else if a == "--data" {
                data = Some(PathBuf::from(raw.get(i + 1).ok_or("--data needs a folder")?));
                i += 1;
            } else if VALUED.contains(&a.as_str()) {
                flags.push((a.clone(), Some(raw.get(i + 1).ok_or(format!("{a} needs a value"))?.clone())));
                i += 1;
            } else if SWITCHES.contains(&a.as_str()) {
                flags.push((a.clone(), None));
            } else if a.starts_with("--") {
                // A mistyped switch is an error, not ignored: `--delete-files`
                // must not quietly remove the record and keep the file.
                return Err(format!("{a} is not an option (see voltget help)"));
            } else {
                positional.push(a.clone());
            }
            i += 1;
        }
        Ok(Self { positional, flags, json, data })
    }

    fn one(&self, name: &str) -> Option<&str> {
        self.flags.iter().find(|(k, _)| k == name).and_then(|(_, v)| v.as_deref())
    }

    fn all(&self, name: &str) -> Vec<String> {
        self.flags.iter().filter(|(k, _)| k == name).filter_map(|(_, v)| v.clone()).collect()
    }

    fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(k, _)| k == name)
    }
}

fn state_dir(data: Option<PathBuf>) -> PathBuf {
    let data = data
        .or_else(|| std::env::var_os("VOLTGET_DATA").map(PathBuf::from))
        .unwrap_or_else(voltget_local_api::default_data_dir);
    data.join("state")
}

fn code_of(e: &ClientError) -> i32 {
    match e {
        ClientError::NotRunning(_) => EXIT_NOT_RUNNING,
        ClientError::Api(a) => match a.code {
            ErrorCode::NotFound => EXIT_NOT_FOUND,
            ErrorCode::Invalid | ErrorCode::UnknownMethod | ErrorCode::BadRequest => EXIT_REFUSED,
            ErrorCode::Unauthorized => EXIT_UNAUTHORIZED,
            ErrorCode::Busy | ErrorCode::Internal => EXIT_OTHER,
        },
        ClientError::Io(_) | ClientError::Protocol(_) => EXIT_OTHER,
    }
}

fn id_arg(a: &Args, at: usize) -> Result<u64, String> {
    a.positional.get(at).ok_or("a download id is needed")?.parse().map_err(|_| "a download id is a number".to_string())
}

/// The text of `arg` when it names a Metalink file on this computer
/// (`.meta4`, `.metalink`); `None` for anything else, an address included.
fn local_metalink(arg: &str) -> Result<Option<String>, String> {
    let lower = arg.to_ascii_lowercase();
    if !(lower.ends_with(".meta4") || lower.ends_with(".metalink")) || lower.contains("://") {
        return Ok(None);
    }
    let path = std::path::Path::new(arg);
    let Ok(meta) = std::fs::metadata(path) else { return Ok(None) };
    if !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > MAX_METALINK {
        return Err(format!("{arg} is too large to be a Metalink document"));
    }
    std::fs::read_to_string(path).map(Some).map_err(|e| format!("could not read {arg}: {e}"))
}

/// The most of a Metalink document the app reads
/// (`voltget_media::metalink::MAX_DOCUMENT`).
const MAX_METALINK: u64 = 1024 * 1024;

/// Round 97 (C3): each command takes only its own switches and only as many
/// arguments as it reads; anything else is refused (exit 2) instead of
/// ignored, so `remove 7 --delete-local` never removes the record and keeps
/// the file, and `pause 7 8` never pauses only 7.
fn check_shape(cmd: &str, a: &Args) -> Result<(), String> {
    let sub = a.positional.get(1).map(String::as_str);
    let (flags, most): (&[&str], usize) = match cmd {
        "version" | "provider" | "network" | "mcp" => (&[], 1),
        "wait" => (&["--timeout"], 2),
        "formats" => (&[], 2),
        "video" => (&["--output", "--folder", "--name", "--no-start"], 3),
        "add" => (&["--no-start", "--folder", "--name", "--queue", "--category", "--tag", "--mirror", "--sha256", "--export"], 2),
        "list" => (&["--state"], 1),
        "info" | "pause" | "resume" | "retry" | "cancel" | "advice" => (&[], 2),
        "remove" => (&["--delete-file"], 2),
        "limit" => (&[], 3),
        "cloud" => (&[], 2),
        "export" => match sub {
            Some("cancel" | "retry") => (&[], 4),
            _ => (&["--delete-local"], 3),
        },
        "queue" => (&[], 3),
        "rule" => match sub {
            Some("test") => (&["--name", "--mime", "--size"], 3),
            _ => (&[], 2),
        },
        "stats" => (&["--days"], 1),
        "journal" => (&["--limit"], 2),
        _ => return Ok(()),
    };
    if let Some((k, _)) = a.flags.iter().find(|(k, _)| !flags.contains(&k.as_str())) {
        return Err(format!("{k} does not go with {cmd} (see voltget help)"));
    }
    if let Some(extra) = a.positional.get(most) {
        return Err(format!("{cmd} does not take {extra:?}: one command at a time"));
    }
    Ok(())
}

/// What to call, from the command line.
fn plan(cmd: &str, a: &Args) -> Result<(&'static str, Value), String> {
    check_shape(cmd, a)?;
    Ok(match cmd {
        "version" => ("version", Value::Null),
        "add" => {
            let url = a.positional.get(1).ok_or("add needs an address")?;
            // A Metalink file on this computer: its text is sent, and the app
            // adds a download for each file it names (its addresses are a
            // document's, never this computer's).
            let mut p = match local_metalink(url)? {
                Some(text) => {
                    // Round 97 (C2): the app's Metalink add reads the folder,
                    // start, category, tags and queue only; the file's own
                    // names, mirrors and checksums stand. A switch it would
                    // drop is refused, not silently ignored.
                    if let Some(k) = ["--name", "--mirror", "--sha256", "--export"].into_iter().find(|k| a.has(k)) {
                        return Err(format!("{k} does not apply to a Metalink file: its own names, mirrors and checksums are used"));
                    }
                    json!({ "metalink": text, "start": !a.has("--no-start") })
                }
                None => json!({ "url": url, "start": !a.has("--no-start") }),
            };
            if let Some(f) = a.one("--folder") {
                p["folder"] = json!(f);
            }
            if let Some(n) = a.one("--name") {
                p["file_name"] = json!(n);
            }
            if let Some(q) = a.one("--queue") {
                p["queue"] = q.parse::<u64>().map(|n| json!(n)).unwrap_or_else(|_| json!(q));
            }
            if let Some(c) = a.one("--category") {
                p["category"] = json!(c);
            }
            p["tags"] = json!(a.all("--tag"));
            p["mirrors"] = json!(a.all("--mirror"));
            if let Some(h) = a.one("--sha256") {
                p["checksum"] = json!({ "algorithm": "sha256", "value": h, "trust": "user" });
            }
            let exports = a
                .all("--export")
                .iter()
                .map(|d| d.parse::<u32>().map(|d| json!({ "destination": d })).map_err(|_| "--export is a destination number (voltget cloud list)".to_string()))
                .collect::<Result<Vec<_>, _>>()?;
            if !exports.is_empty() {
                p["exports"] = json!(exports);
            }
            ("add", p)
        }
        "list" => ("list", json!({ "states": a.all("--state") })),
        "info" => ("info", json!({ "id": id_arg(a, 1)? })),
        "wait" => {
            if a.one("--timeout").is_some_and(|t| t.parse::<u32>().is_err()) {
                return Err("--timeout is a number of seconds".into());
            }
            ("info", json!({ "id": id_arg(a, 1)? }))
        }
        "network" => ("network", Value::Null),
        "formats" => ("media.formats", json!({ "page": a.positional.get(1).ok_or("formats needs a page's address")? })),
        "video" => {
            let (Some(analysis), Some(option)) = (a.positional.get(1), a.positional.get(2)) else {
                return Err("video needs an analysis and one of its formats (voltget formats <page>)".into());
            };
            let mut p = json!({ "analysis_id": analysis, "option_id": option, "start": !a.has("--no-start") });
            for (flag, k) in [("--output", "output"), ("--folder", "folder"), ("--name", "file_name")] {
                if let Some(v) = a.one(flag) {
                    p[k] = json!(v);
                }
            }
            ("media.download", p)
        }
        "pause" => ("pause", json!({ "id": id_arg(a, 1)? })),
        "resume" => ("resume", json!({ "id": id_arg(a, 1)? })),
        "retry" => ("retry", json!({ "id": id_arg(a, 1)? })),
        "cancel" => ("cancel", json!({ "id": id_arg(a, 1)? })),
        "advice" => ("advice", json!({ "id": id_arg(a, 1)? })),
        "remove" => ("remove", json!({ "id": id_arg(a, 1)?, "delete_file": a.has("--delete-file") })),
        "limit" => {
            let id = id_arg(a, 1)?;
            let bps = match a.positional.get(2).map(String::as_str) {
                Some("off" | "none" | "0") => Value::Null,
                Some(n) => json!(n.parse::<u64>().map_err(|_| "a limit is a number of bytes per second, or off")?),
                None => return Err("limit needs a number of bytes per second, or off".into()),
            };
            ("limit", json!({ "id": id, "bps": bps }))
        }
        "cloud" => match a.positional.get(1).map(String::as_str) {
            Some("list") | None => ("cloud.destinations", Value::Null),
            Some("providers") => ("cloud.providers", Value::Null),
            Some(other) => return Err(format!("cloud {other}? list or providers")),
        },
        "export" => match a.positional.get(1).map(String::as_str) {
            Some(op @ ("cancel" | "retry")) => {
                let id = id_arg(a, 2)?;
                let seq: u32 = a.positional.get(3).ok_or("which export? (voltget info <id>)")?.parse().map_err(|_| "an export is a number")?;
                (if op == "cancel" { "export.cancel" } else { "export.retry" }, json!({ "id": id, "export": seq }))
            }
            _ => {
                let id = id_arg(a, 1)?;
                let destination: u32 = a.positional.get(2).ok_or("export needs a destination (voltget cloud list)")?.parse().map_err(|_| "a destination is a number")?;
                ("export", json!({ "id": id, "destination": destination, "delete_local": a.has("--delete-local") }))
            }
        },
        "queue" => match a.positional.get(1).map(String::as_str) {
            Some("list") | None => ("queues", Value::Null),
            Some(op @ ("start" | "stop")) => {
                let q = a.positional.get(2).ok_or("which queue?")?;
                let q = q.parse::<u64>().map(|n| json!(n)).unwrap_or_else(|_| json!(q));
                (if op == "start" { "queue.start" } else { "queue.stop" }, json!({ "queue": q }))
            }
            Some(other) => return Err(format!("queue {other}? list, start or stop")),
        },
        "rule" => match a.positional.get(1).map(String::as_str) {
            Some("list") | None => ("rules", Value::Null),
            Some("test") => {
                let url = a.positional.get(2).ok_or("rule test needs an address")?;
                let mut p = json!({ "url": url });
                if let Some(n) = a.one("--name") {
                    p["file_name"] = json!(n);
                }
                if let Some(m) = a.one("--mime") {
                    p["mime"] = json!(m);
                }
                if let Some(s) = a.one("--size") {
                    p["size"] = json!(s.parse::<u64>().map_err(|_| "--size is a number of bytes")?);
                }
                ("rules.test", p)
            }
            Some(other) => return Err(format!("rule {other}? list or test")),
        },
        "provider" => ("providers", Value::Null),
        "stats" => ("stats", json!({ "days": a.one("--days").map(|d| d.parse::<u32>()).transpose().map_err(|_| "--days is a number")?.unwrap_or(30) })),
        "journal" => {
            let mut p = json!({ "limit": a.one("--limit").map(|d| d.parse::<u32>()).transpose().map_err(|_| "--limit is a number")?.unwrap_or(50) });
            if a.positional.get(1).is_some() {
                p["id"] = json!(id_arg(a, 1)?);
            }
            ("journal", p)
        }
        other => return Err(format!("unknown command {other:?}")),
    })
}

/// Run one control command; the process's exit code.
pub async fn run(raw: &[String]) -> i32 {
    let a = match Args::parse(raw) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {}", crate::named(&e));
            return EXIT_USAGE;
        }
    };
    let cmd = a.positional.first().cloned().unwrap_or_default();
    if cmd == "mcp" {
        if let Err(e) = check_shape(&cmd, &a) {
            eprintln!("error: {}", crate::named(&e));
            return EXIT_USAGE;
        }
        return crate::mcp::serve(state_dir(a.data)).await;
    }
    let (method, params) = match plan(&cmd, &a) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {}\n\n{}", crate::named(&e), crate::named(usage()));
            return EXIT_USAGE;
        }
    };
    let state = state_dir(a.data.clone());
    let result = async {
        let mut client = Client::connect(&state).await?;
        if cmd == "wait" {
            wait(&mut client, params, a.one("--timeout").and_then(|t| t.parse().ok())).await
        } else {
            client.call(method, params).await
        }
    }
    .await;
    match result {
        // Waited for, and it did not complete.
        Ok(v) if cmd == "wait" && v["summary"]["state"] != "completed" => {
            if a.json {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else {
                print_human(method, &v);
            }
            EXIT_REFUSED
        }
        Ok(v) => {
            if a.json {
                println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            } else {
                print_human(method, &v);
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            code_of(&e)
        }
    }
}

/// `info` once a second until the download has completed or stopped, or the
/// time is up.
async fn wait(client: &mut Client, params: Value, seconds: Option<u64>) -> Result<Value, ClientError> {
    let until = seconds.map(|s| std::time::Instant::now() + std::time::Duration::from_secs(s));
    loop {
        let v = client.call("info", params.clone()).await?;
        let d = &v["summary"];
        let stopped = matches!(d["state"].as_str(), Some("completed" | "failed" | "cancelled" | "paused")) || d.get("hold").is_some_and(|h| !h.is_null());
        if stopped || until.is_some_and(|u| std::time::Instant::now() >= u) {
            return Ok(v);
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

fn bytes(n: Option<u64>) -> String {
    match n {
        None => "?".into(),
        Some(n) if n >= 1 << 30 => format!("{:.1} GiB", n as f64 / (1u64 << 30) as f64),
        Some(n) if n >= 1 << 20 => format!("{:.1} MiB", n as f64 / (1u64 << 20) as f64),
        Some(n) if n >= 1 << 10 => format!("{:.1} KiB", n as f64 / 1024.0),
        Some(n) => format!("{n} B"),
    }
}

fn print_human(method: &str, v: &Value) {
    let s = |x: &Value| x.as_str().unwrap_or_default().to_string();
    match method {
        "list" => {
            let rows = v.as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                println!("(no downloads)");
            }
            for d in rows {
                println!("{:>6}  {:<11}  {:>10}  {}", d["id"], s(&d["state"]), bytes(d["total_bytes"].as_u64()), s(&d["file_name"]));
            }
        }
        "info" => {
            let d = &v["summary"];
            println!("{}  ({})", s(&d["file_name"]), s(&d["state"]));
            println!("  id        {}", d["id"]);
            println!("  address   {}", s(&d["url"]));
            println!("  saved to  {}", s(&d["destination"]));
            println!("  size      {} of {}", bytes(d["downloaded_bytes"].as_u64()), bytes(d["total_bytes"].as_u64()));
            if let Some(tags) = d["tags"].as_array().filter(|t| !t.is_empty()) {
                println!("  tags      {}", tags.iter().map(s).collect::<Vec<_>>().join(", "));
            }
            if let Some(e) = d.get("error").filter(|e| !e.is_null()) {
                println!("  error     {} ({})", s(&e["message"]), s(&e["code"]));
            }
            for x in d["exports"].as_array().cloned().unwrap_or_default() {
                println!("  export {}  {} → {}  {} of {}", x["seq"], s(&x["state"]), s(&x["label"]), bytes(x["committed"].as_u64()), bytes(x["total"].as_u64()));
            }
            if let Some(a) = v.get("advice").filter(|a| !a.is_null()) {
                println!("  advice    {} → {}", s(&a["situation"]), a["action"].as_str().unwrap_or("nothing to do"));
            }
        }
        "add" => match v.get("ids").and_then(|i| i.as_array()) {
            Some(ids) => println!("added downloads {}", ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")),
            None => println!("added download {}", v["id"]),
        },
        "media.download" => println!("added download {}", v["id"]),
        "media.formats" => {
            println!("{}  ({})", v["title"].as_str().unwrap_or("video"), s(&v["state"]));
            println!("  analysis  {}", s(&v["analysis_id"]));
            for o in ["video", "audio"].iter().flat_map(|k| v[*k].as_array().cloned().unwrap_or_default()) {
                let size = o["size"]["bytes"].as_u64().map(|b| format!("  {}", bytes(Some(b)))).unwrap_or_default();
                let to: Vec<_> = o["outputs"].as_array().into_iter().flatten().map(|x| match x["id"].as_str() {
                    Some("original") => format!("original ({})", s(&x["container"])),
                    _ => s(&x["id"]),
                }).collect();
                println!("  {:<10}  {}{size}  as {}", s(&o["id"]), s(&o["label"]), to.join(", "));
            }
            if let Some(why) = v["reason"].as_str() {
                println!("  {why}");
            }
        }
        "network" => {
            for i in v.as_array().cloned().unwrap_or_default() {
                println!("{:<28}  {:<10}  {}", s(&i["name"]), s(&i["kind"]), if i["is_up"] == true { "up" } else { "down" });
            }
        }
        "export" => println!("export {} started", v["export"]),
        "cloud.destinations" => {
            let rows = v.as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                println!("(no destinations: add one in Options › Cloud)");
            }
            for d in rows {
                let attention = d.get("attention").and_then(|a| a.as_str()).map(|a| format!("  [{a}]")).unwrap_or_default();
                println!("{:>3}  {:<14} {:<24} {}{attention}", d["id"], s(&d["target"]["provider"]), s(&d["label"]), d.get("account").and_then(|a| a.as_str()).unwrap_or(""));
            }
        }
        "queues" => {
            for q in v.as_array().cloned().unwrap_or_default() {
                println!("{:>3}  {:<20}  {}  {} downloads", q["id"], s(&q["name"]), if q["running"] == true { "running" } else { "stopped" }, q["downloads"]);
            }
        }
        "rules" => {
            let rules = v.as_array().cloned().unwrap_or_default();
            if rules.is_empty() {
                println!("(no rules)");
            }
            for r in rules {
                println!("{:>3}  v{:<3} {:<5}  {}", r["id"], r["version"], if r["enabled"] == true { "on" } else { "off" }, s(&r["name"]));
            }
        }
        "rules.test" => {
            for t in v["trace"].as_array().cloned().unwrap_or_default() {
                println!("{} {}", if t["matched"] == true { "matched " } else { "no match" }, s(&t["name"]));
            }
            for k in ["category", "folder", "queue", "priority", "tags"] {
                if !v[k].is_null() && v[k] != json!([]) {
                    println!("  {k}: {}", v[k]);
                }
            }
        }
        "providers" => {
            for p in v.as_array().cloned().unwrap_or_default() {
                println!("{:<16} {:<12} {}", s(&p["id"]), s(&p["health"]["state"]), s(&p["name"]));
            }
        }
        "stats" => {
            println!("{} to {}", s(&v["from"]), s(&v["to"]));
            println!("  completed {}, failed {}, cancelled {}", v["completed"], v["failed"], v["cancelled"]);
            println!("  downloaded {}", bytes(v["bytes"].as_u64()));
            if let Some(r) = v["success_rate"].as_f64() {
                println!("  success rate {:.0} %", r * 100.0);
            }
            for f in v["top_failures"].as_array().cloned().unwrap_or_default() {
                println!("  failed {}× {}", f[1], s(&f[0]));
            }
        }
        "journal" => {
            for e in v.as_array().cloned().unwrap_or_default() {
                println!("{:>8}  {:<20}  {:>6}  {}", e["seq"], s(&e["kind"]), e["download"], s(&e["detail"]));
            }
        }
        // Removed, with files that stayed (docs/CLI.md).
        "remove" => {
            let k = &v["files_kept"];
            if !k.is_null() {
                println!("{} deleted, {} kept in {}", k["deleted"], k["kept_total"], s(&k["folder"]));
                for f in k["kept"].as_array().cloned().unwrap_or_default() {
                    println!("  kept  {}  ({})", s(&f["path"]), s(&f["reason"]).replace('_', " "));
                }
            }
        }
        "advice" => println!("{} → {}", s(&v["situation"]), v["action"].as_str().unwrap_or("nothing to do")),
        "version" => println!("VoltGet {} (local API {})", s(&v["version"]), v["protocol"]),
        _ => {
            if !v.is_null() {
                println!("{v}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Args {
        Args::parse(&s.split_whitespace().map(String::from).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn commands_become_the_calls_they_name() {
        let (m, p) = plan("add", &args("add https://x/a.iso --no-start --tag a --tag b --queue Night --sha256 ab")).unwrap();
        assert_eq!(m, "add");
        assert_eq!((p["start"].clone(), p["tags"].clone(), p["queue"].clone()), (json!(false), json!(["a", "b"]), json!("Night")));
        assert_eq!(p["checksum"]["algorithm"], "sha256");
        assert_eq!(plan("queue", &args("queue stop 2")).unwrap(), ("queue.stop", json!({ "queue": 2 })));
        assert_eq!(plan("remove", &args("remove 7 --delete-file")).unwrap().1, json!({ "id": 7, "delete_file": true }));
        assert!(Args::parse(&"remove 7 --delete-files".split_whitespace().map(String::from).collect::<Vec<_>>()).is_err(), "a mistyped switch is refused");
        assert!(plan("pause", &args("pause")).is_err());
        assert!(plan("pause", &args("pause seven")).is_err());
        assert!(plan("frobnicate", &args("frobnicate")).is_err());
        assert_eq!(plan("wait", &args("wait 7 --timeout 5")).unwrap(), ("info", json!({ "id": 7 })));
        assert!(plan("wait", &args("wait 7 --timeout soon")).is_err());
        assert_eq!(
            plan("video", &args("video an1 v2 --output mkv --no-start")).unwrap(),
            ("media.download", json!({ "analysis_id": "an1", "option_id": "v2", "output": "mkv", "start": false }))
        );
        assert!(plan("video", &args("video an1")).is_err(), "never a format of VoltGet's own choosing");
        assert!(check_shape("mcp", &args("mcp --folder x")).is_err());
    }

    /// Round 97 (C3): another command's switch, or an extra argument, is
    /// refused rather than ignored.
    #[test]
    fn a_switch_or_argument_a_command_does_not_read_is_refused() {
        assert!(plan("remove", &args("remove 7 --delete-local")).is_err(), "removed the record and kept the file");
        assert!(plan("export", &args("export 7 2 --delete-file")).is_err());
        assert!(plan("pause", &args("pause 7 8")).is_err(), "paused only 7");
        assert!(plan("pause", &args("pause 7 --folder X")).is_err());
        assert!(plan("list", &args("list --state paused --json")).is_ok());
        assert!(plan("export", &args("export 7 2 --delete-local")).is_ok());
        assert!(plan("export", &args("export cancel 7 1")).is_ok());
        assert!(plan("rule", &args("rule test https://x/a.iso --name a.iso --size 5")).is_ok());
        assert!(plan("journal", &args("journal 7 --limit 5")).is_ok());
        assert!(plan("limit", &args("limit 7 off")).is_ok());
        assert!(plan("queue", &args("queue start Night")).is_ok());
    }

    /// Round 97 (C2): a switch the Metalink add would drop is refused.
    #[test]
    fn a_metalink_add_refuses_what_it_would_drop() {
        let dir = std::env::temp_dir().join(format!("vg-c2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.meta4");
        std::fs::write(&f, "<metalink/>").unwrap();
        let f = f.display().to_string();
        for extra in ["--sha256 ab", "--export 2", "--mirror https://m/a", "--name b.iso"] {
            assert!(plan("add", &args(&format!("add {f} {extra}"))).is_err(), "{extra} accepted and dropped");
        }
        let (_, p) = plan("add", &args(&format!("add {f} --folder downloads --tag t --no-start"))).unwrap();
        assert!(p["metalink"].is_string() && p["start"] == json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refusals_map_to_stable_exit_codes() {
        let api = |code| ClientError::Api(voltget_local_api::ApiError { code, message: String::new() });
        assert_eq!(code_of(&ClientError::NotRunning(String::new())), EXIT_NOT_RUNNING);
        assert_eq!(code_of(&api(ErrorCode::NotFound)), EXIT_NOT_FOUND);
        assert_eq!(code_of(&api(ErrorCode::Invalid)), EXIT_REFUSED);
        assert_eq!(code_of(&api(ErrorCode::Unauthorized)), EXIT_UNAUTHORIZED);
        assert_eq!(code_of(&api(ErrorCode::Internal)), EXIT_OTHER);
    }

    #[test]
    fn the_data_folder_can_be_chosen() {
        assert_eq!(state_dir(Some(PathBuf::from("D:\\scratch"))), PathBuf::from("D:\\scratch").join("state"));
    }
}
