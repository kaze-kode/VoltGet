// SPDX-License-Identifier: AGPL-3.0-only
//! The tools an AI agent has, and the calls to VoltGet each one is. What a
//! tool may do is decided by VoltGet, not here.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, Semaphore};
use voltget_local_api::{Client, ClientError, ErrorCode};

/// Ids in one call.
const MAX_IDS: usize = 50;
/// A wait's length when none is given, and the longest.
const WAIT: u64 = 50;
const MAX_WAIT: u64 = 600;
/// How long VoltGet may take to answer; reading a video has its own limits
/// there, and this one is past them.
const CALL: Duration = Duration::from_secs(30);
const READ: Duration = Duration::from_secs(180);
/// The lowest speed limit VoltGet sets.
const MIN_LIMIT: u64 = voltget_core::limiter::MIN_LIMIT_BPS;

pub struct Tool {
    name: &'static str,
    title: &'static str,
    about: &'static str,
    /// Its arguments, as JSON Schema properties.
    takes: fn() -> Value,
    needs: &'static [&'static str],
    /// It changes nothing.
    reads: bool,
}

fn ids() -> Value {
    json!({ "ids": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "minItems": 1, "maxItems": MAX_IDS, "description": "Download ids" } })
}
fn id() -> Value {
    json!({ "type": "integer", "minimum": 1, "description": "The download's id" })
}
fn folder() -> Value {
    json!({ "type": "string", "description": "Full path of the folder to save in. Only the download folder and folders the user has allowed. Leave out for the user's own choice." })
}
fn start() -> Value {
    json!({ "type": "boolean", "default": true, "description": "Start now, or only add it to the list" })
}
fn file_name() -> Value {
    json!({ "type": "string", "description": "Name to save as. Leave out for the site's own." })
}
fn queue() -> Value {
    json!({ "queue": { "type": ["integer", "string"], "description": "The queue's id or name" } })
}

pub const TOOLS: &[Tool] = &[
    Tool {
        name: "add_downloads",
        title: "Add downloads",
        about: "Add one or more file addresses to VoltGet. Each gets its own result: an id, or why it was not added. For a video on a web page use get_video_formats instead.",
        takes: || {
            json!({
                "downloads": { "type": "array", "minItems": 1, "maxItems": 50, "items": {
                    "type": "object", "additionalProperties": false, "required": ["url"],
                    "properties": {
                        "url": { "type": "string", "description": "http, https or ftp address of the file" },
                        "file_name": file_name(),
                        "checksum": { "type": "object", "additionalProperties": false, "required": ["algorithm", "value"], "description": "Checked when the file is complete; get_download says whether it matched",
                            "properties": { "algorithm": { "type": "string", "enum": ["sha256", "sha512", "md5"] }, "value": { "type": "string", "description": "Hexadecimal" } } }
                    } } },
                "folder": folder(), "start": start()
            })
        },
        needs: &["downloads"],
        reads: false,
    },
    Tool {
        name: "add_magnet",
        title: "Add a torrent",
        about: "Add a torrent to VoltGet by its magnet link.",
        takes: || json!({ "magnet": { "type": "string", "description": "The magnet: link" }, "folder": folder(), "start": start() }),
        needs: &["magnet"],
        reads: false,
    },
    Tool {
        name: "get_video_formats",
        title: "Read a video's formats",
        about: "Read what a web page's video can be saved as: qualities, audio only, subtitles, and for each choice the file types it can become. Downloads nothing. The analysis_id is good for 15 minutes.",
        takes: || json!({ "page_url": { "type": "string", "description": "http or https address of the page with the video" }, "refresh": { "type": "boolean", "default": false, "description": "Read it again instead of using a recent answer" } }),
        needs: &["page_url"],
        reads: true,
    },
    Tool {
        name: "download_video",
        title: "Download a video",
        about: "Download exactly one of the choices get_video_formats gave. Never replaced by another quality: if the choice is gone, it fails and says so.",
        takes: || {
            json!({
                "analysis_id": { "type": "string" },
                "option_id": { "type": "string", "description": "The id of one of the video or audio choices" },
                "output": { "type": "string", "enum": ["original", "mp4", "mkv"], "default": "original", "description": "original keeps the file as the site has it; the others repackage it without loss. Only those the choice lists." },
                "audio_language": { "type": "string", "description": "One of audio_languages" },
                "subtitles": { "type": "array", "items": { "type": "string" }, "maxItems": 32, "description": "Keys of the subtitles to save beside it" },
                "folder": folder(), "file_name": file_name(), "start": start()
            })
        },
        needs: &["analysis_id", "option_id"],
        reads: false,
    },
    Tool {
        name: "list_downloads",
        title: "List downloads",
        about: "List downloads, newest first: those added by agents, or every one if the user has allowed it.",
        takes: || {
            json!({
                "states": { "type": "array", "items": { "type": "string", "enum": ["queued", "probing", "downloading", "paused", "verifying", "completed", "failed", "cancelled"] } },
                "text": { "type": "string", "description": "Words in the name, site, category or tags" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100 }
            })
        },
        needs: &[],
        reads: true,
    },
    Tool {
        name: "get_download",
        title: "Look at a download",
        about: "One download's state, progress, speed, error and checksum result.",
        takes: || json!({ "id": id() }),
        needs: &["id"],
        reads: true,
    },
    Tool {
        name: "wait_for_download",
        title: "Wait for a download",
        about: "Wait until a download completes, fails, is paused, or needs the user, or until the time is up; then say how it stands. If finished is false, call it again.",
        takes: || json!({ "id": id(), "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": MAX_WAIT, "default": WAIT } }),
        needs: &["id"],
        reads: true,
    },
    Tool { name: "pause_downloads", title: "Pause downloads", about: "Pause downloads. What has arrived is kept.", takes: ids, needs: &["ids"], reads: false },
    Tool { name: "resume_downloads", title: "Resume downloads", about: "Start or resume downloads that are paused, queued or failed.", takes: ids, needs: &["ids"], reads: false },
    Tool {
        name: "remove_from_list",
        title: "Take off the list",
        about: "Take completed downloads off VoltGet's list. Their files stay on the disk. An unfinished download is refused, because what has arrived would be lost.",
        takes: ids,
        needs: &["ids"],
        reads: false,
    },
    Tool { name: "list_queues", title: "List queues", about: "VoltGet's queues and whether each is running. Needs the user's permission to manage queues.", takes: || json!({}), needs: &[], reads: true },
    Tool { name: "start_queue", title: "Start a queue", about: "Start a queue. Needs the user's permission to manage queues.", takes: queue, needs: &["queue"], reads: false },
    Tool { name: "stop_queue", title: "Stop a queue", about: "Stop a queue. Needs the user's permission to manage queues.", takes: queue, needs: &["queue"], reads: false },
    Tool {
        name: "set_download_limit",
        title: "Limit a download's speed",
        about: "Set one download's own speed limit, or remove it. The user's overall limit always applies as well. Needs the user's permission.",
        takes: || json!({ "id": id(), "bytes_per_second": { "type": ["integer", "null"], "minimum": MIN_LIMIT, "description": "null for no limit of its own" } }),
        needs: &["id", "bytes_per_second"],
        reads: false,
    },
    Tool {
        name: "get_statistics",
        title: "Download statistics",
        about: "Totals over the last days: completed, failed, bytes, success rate and average speed. Needs the user's permission.",
        takes: || json!({ "days": { "type": "integer", "minimum": 1, "maximum": 365, "default": 30 } }),
        needs: &[],
        reads: true,
    },
    Tool { name: "get_network_status", title: "Network status", about: "The network adapters VoltGet can use: kind, whether each is up, and whether it is metered.", takes: || json!({}), needs: &[], reads: true },
];

pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == name)
}

/// Every tool, always in the same order.
pub fn listed() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|t| {
            json!({
                "name": t.name, "title": t.title, "description": t.about,
                "inputSchema": { "type": "object", "properties": (t.takes)(), "required": t.needs, "additionalProperties": false },
                "annotations": { "readOnlyHint": t.reads, "destructiveHint": false, "openWorldHint": matches!(t.name, "add_downloads" | "add_magnet" | "get_video_formats" | "download_video") }
            })
        })
        .collect()
}

/// The running VoltGet.
pub struct Api {
    state: PathBuf,
    /// Fewer connections than VoltGet gives agents, so two clients fit.
    connections: Semaphore,
}

impl Api {
    pub fn new(state: PathBuf) -> Self {
        Self { state, connections: Semaphore::new(4) }
    }

    /// One call on a connection of its own, so none waits for another.
    /// Dropped, its connection closes and VoltGet stops reading for it.
    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let within = if method == "media.formats" { READ } else { CALL };
        for turn in 1.. {
            let once = async {
                let _place = self.connections.acquire().await;
                Client::connect_agent(&self.state).await?.call(method, params.clone()).await
            };
            match tokio::time::timeout(within, once).await {
                Err(_) => return Err("VoltGet did not answer in time".into()),
                Ok(Ok(v)) => return Ok(v),
                // Refused before anything was done: a moment later there may
                // be room.
                Ok(Err(ClientError::Api(e))) if e.code == ErrorCode::Busy && turn < 4 => tokio::time::sleep(Duration::from_millis(350 * turn)).await,
                Ok(Err(ClientError::NotRunning(why))) => return Err(format!("VoltGet cannot be reached ({why}). Ask the user to open VoltGet and turn on AI agents in Options, MCP & CLI.")),
                Ok(Err(e)) => return Err(e.to_string()),
            }
        }
        unreachable!()
    }
}

/// Where a long call says it is still going, if the client asked to know.
pub struct Progress {
    pub token: Option<Value>,
    pub to: mpsc::Sender<Value>,
}

impl Progress {
    async fn tell(&self, seconds: u64, percent: Option<f64>) {
        if let Some(t) = &self.token {
            let message = percent.map_or("waiting".to_string(), |p| format!("{p} %"));
            let _ = self.to.send(json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": { "progressToken": t, "progress": seconds, "message": message } })).await;
        }
    }
}

/// The arguments, if they are those the tool takes.
fn checked<'a>(tool: &Tool, args: &'a Value) -> Result<&'a Map<String, Value>, String> {
    let args = args.as_object().ok_or("arguments is an object")?;
    let takes = (tool.takes)();
    if let Some(k) = args.keys().find(|k| takes.get(k.as_str()).is_none()) {
        return Err(format!("{} does not take {k:?}", tool.name));
    }
    if let Some(k) = tool.needs.iter().find(|k| !args.contains_key(**k)) {
        return Err(format!("{} needs {k}", tool.name));
    }
    Ok(args)
}

/// `args` under the names VoltGet's API has for them.
fn renamed(args: &Map<String, Value>, names: &[(&str, &str)]) -> Value {
    let name = |k: &str| names.iter().find(|(from, _)| *from == k).map_or(k.to_string(), |(_, to)| to.to_string());
    Value::Object(args.iter().map(|(k, v)| (name(k), v.clone())).collect())
}

pub async fn run(tool: &Tool, args: &Value, api: &Api, tell: &Progress) -> Result<Value, String> {
    let args = checked(tool, args)?;
    let done = |v: Value| if v.is_null() { json!({ "done": true }) } else { v };
    match tool.name {
        "add_downloads" => api.call("add", renamed(args, &[("downloads", "items")])).await,
        "add_magnet" => api.call("magnet", renamed(args, &[("magnet", "url")])).await,
        "get_video_formats" => api.call("media.formats", renamed(args, &[("page_url", "page"), ("refresh", "fresh")])).await,
        "download_video" => api.call("media.download", renamed(args, &[])).await,
        "list_downloads" => api.call("list", renamed(args, &[])).await,
        "get_download" => api.call("info", renamed(args, &[])).await,
        "wait_for_download" => wait(args, api, tell).await,
        "pause_downloads" => each("pause", args, api).await,
        "resume_downloads" => each("resume", args, api).await,
        "remove_from_list" => each("remove", args, api).await,
        "list_queues" => api.call("queues", json!({})).await,
        "start_queue" => api.call("queue.start", renamed(args, &[])).await.map(done),
        "stop_queue" => api.call("queue.stop", renamed(args, &[])).await.map(done),
        "set_download_limit" => api.call("limit", renamed(args, &[("bytes_per_second", "bps")])).await.map(done),
        "get_statistics" => api.call("stats", renamed(args, &[])).await,
        "get_network_status" => api.call("network", json!({})).await,
        other => Err(format!("{other} is not a tool")),
    }
}

/// The same for each id, with a result for each.
async fn each(method: &str, args: &Map<String, Value>, api: &Api) -> Result<Value, String> {
    let ids: Vec<u64> = args.get("ids").and_then(Value::as_array).and_then(|a| a.iter().map(Value::as_u64).collect()).ok_or("ids is a list of download ids")?;
    if ids.is_empty() || ids.len() > MAX_IDS {
        return Err(format!("ids holds 1 to {MAX_IDS} download ids"));
    }
    let mut results = Vec::with_capacity(ids.len());
    for id in ids {
        results.push(match api.call(method, json!({ "id": id })).await {
            Ok(_) => json!({ "id": id, "done": true }),
            Err(why) => json!({ "id": id, "error": why }),
        });
    }
    Ok(json!({ "results": results }))
}

/// Nothing more happens to it by itself.
pub fn settled(d: &Value) -> bool {
    matches!(d["state"].as_str(), Some("completed" | "failed" | "cancelled" | "paused")) || d["waiting_for_user"] == true
}

async fn wait(args: &Map<String, Value>, api: &Api, tell: &Progress) -> Result<Value, String> {
    let most = args.get("timeout_seconds").map_or(Some(WAIT), Value::as_u64).ok_or("timeout_seconds is a number of seconds")?.clamp(1, MAX_WAIT);
    let began = Instant::now();
    let until = began + Duration::from_secs(most);
    let mut told = 0;
    loop {
        let d = api.call("info", json!({ "id": args.get("id") })).await?;
        let finished = settled(&d);
        if finished || Instant::now() >= until {
            return Ok(json!({ "finished": finished, "download": d }));
        }
        let at = began.elapsed().as_secs();
        if at >= told + 5 {
            told = at;
            tell.tell(at, d["percent"].as_f64()).await;
        }
        tokio::time::sleep_until((Instant::now() + Duration::from_secs(1)).min(until).into()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tools_are_the_sixteen_and_none_can_delete() {
        let names: Vec<_> = TOOLS.iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            [
                "add_downloads", "add_magnet", "get_video_formats", "download_video", "list_downloads", "get_download", "wait_for_download", "pause_downloads", "resume_downloads",
                "remove_from_list", "list_queues", "start_queue", "stop_queue", "set_download_limit", "get_statistics", "get_network_status"
            ]
        );
        for (t, l) in TOOLS.iter().zip(listed()) {
            let schema = &l["inputSchema"];
            assert_eq!((&schema["type"], &schema["additionalProperties"]), (&json!("object"), &json!(false)));
            for n in t.needs {
                assert!(schema["properties"].get(n).is_some(), "{}: {n}", t.name);
            }
            assert!(!schema.to_string().contains("delete"), "{}", t.name);
        }
    }

    #[test]
    fn arguments_a_tool_does_not_take_are_refused_not_dropped() {
        let t = find("remove_from_list").unwrap();
        assert!(checked(t, &json!({ "ids": [1] })).is_ok());
        assert!(checked(t, &json!({ "ids": [1], "delete_file": true })).unwrap_err().contains("delete_file"));
        assert!(checked(t, &json!({})).unwrap_err().contains("needs ids"));
        assert!(checked(t, &json!([1])).is_err());
    }

    #[test]
    fn a_wait_ends_where_only_a_person_goes_on() {
        for (d, end) in [
            (json!({ "state": "downloading" }), false),
            (json!({ "state": "queued" }), false),
            (json!({ "state": "queued", "waiting_for_user": true }), true),
            (json!({ "state": "paused" }), true),
            (json!({ "state": "completed" }), true),
        ] {
            assert_eq!(settled(&d), end, "{d}");
        }
    }
}
