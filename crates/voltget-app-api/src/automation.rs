// SPDX-License-Identifier: AGPL-3.0-only
//! What an AI agent may do through VoltGet (`docs/MCP.md`).
//!
//! An agent reaches VoltGet through `voltget-cli mcp`, which speaks to the
//! local API with a token of its own (`voltget_local_api::AGENT_TOKEN_FILE`).
//! That token exists only while the user has agents turned on, and it is the
//! token, not the program that holds it, that decides what a request may do:
//! everything here is checked in the Core.
//!
//! * **An allow list.** A method not named in [`dispatch`] does not exist for
//!   an agent, one added to the API later included.
//! * **Its own downloads.** An agent sees and steers what agents added. The
//!   user can widen that; downloads from private windows are never shown.
//! * **Never a file's loss.** There is no delete and no cancel, and an
//!   unfinished download is not removed, because its part would go with it.
//! * **Addresses as a web page's.** An agent's address may come from a page
//!   it read: it may not reach this computer, at its first address or a later
//!   one, and what is not encrypted waits for the user.
//! * **Folders the user named.** Resolved before they are compared, so a link
//!   or a junction leads nowhere else, and again when the download starts.
//!
//! VoltGet answers for what is done through VoltGet. It is no sandbox for a
//! program that already runs as the user.

use std::collections::VecDeque;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use voltget_local_api::ErrorCode as E;

use crate::dto::{DownloadHold, MediaAnalyzeRequest, MediaChoice, MediaContainer, TorrentRequest};
use crate::journal::EventKind;
use crate::local_api::{failed, id, ok, opt, param, queue_of, url_shown, Failure};
use crate::rules;
use crate::{ChecksumSpec, CoreApiError, CoreState, CreateDownloadRequest, DownloadId, DownloadSource, DownloadSourceKind, DownloadState, DownloadSummary};

/// Requests a second, over every agent connection.
const PER_SECOND: usize = 20;
/// Downloads an agent may add in a minute.
const NEW_PER_MINUTE: usize = 60;
/// Addresses in one request.
pub const MAX_ITEMS: usize = 50;
/// Agent connections at once: the other half stays for scripts.
pub(crate) const MAX_CONNECTIONS: usize = 8;
/// Videos read at once for agents.
const MAX_ANALYSES: usize = 2;
/// Folders the user may add.
const MAX_FOLDERS: usize = 32;
/// Who an agent's video readings belong to: never a browser's, whose own may
/// hold the user's sign-in.
const OWNER: &str = "agent";

fn yes() -> bool {
    true
}

pub(crate) fn is_default_settings(a: &AutomationSettings) -> bool {
    *a == AutomationSettings::default()
}

/// Settings › MCP & CLI. Everything beyond adding and following an agent's
/// own downloads is off until the user turns it on. Additive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationSettings {
    /// AI agents may use VoltGet at all.
    #[serde(default)]
    pub mcp_enabled: bool,
    /// Add downloads, and follow, pause and resume those agents added.
    #[serde(default = "yes")]
    pub add: bool,
    /// See every download (never a private window's) and the statistics.
    #[serde(default)]
    pub see_all: bool,
    /// Pause, resume and take off the list what the user added, and start
    /// and stop queues.
    #[serde(default)]
    pub manage: bool,
    /// Set a download's own speed limit.
    #[serde(default)]
    pub limits: bool,
    /// Folders agents may save into, besides the download folder.
    #[serde(default)]
    pub folders: Vec<String>,
    /// The command line may delete files (`--delete-file`, `--delete-local`).
    /// Agents never can.
    #[serde(default)]
    pub scripts_delete_files: bool,
}

impl Default for AutomationSettings {
    fn default() -> Self {
        Self { mcp_enabled: false, add: true, see_all: false, manage: false, limits: false, folders: Vec::new(), scripts_delete_files: false }
    }
}

/// How the integration stands, for its settings page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationStatus {
    /// Agents are turned on, and VoltGet is answering them.
    pub agents_ready: bool,
    /// The command line is turned on, and VoltGet is answering it.
    pub scripts_ready: bool,
    /// Agent connections open now.
    pub agent_connections: usize,
}

/// What every agent together has used.
#[derive(Default)]
pub(crate) struct Budget {
    requests: std::sync::Mutex<VecDeque<Instant>>,
    added: std::sync::Mutex<VecDeque<Instant>>,
}

fn spend(log: &std::sync::Mutex<VecDeque<Instant>>, n: usize, most: usize, within: Duration, now: Instant) -> bool {
    let mut log = log.lock().unwrap();
    while log.front().is_some_and(|t| now.duration_since(*t) >= within) {
        log.pop_front();
    }
    if log.len() + n > most {
        return false;
    }
    log.extend(std::iter::repeat_n(now, n));
    true
}

impl Budget {
    pub(crate) fn request(&self) -> bool {
        spend(&self.requests, 1, PER_SECOND, Duration::from_secs(1), Instant::now())
    }

    fn add(&self, n: usize) -> Result<(), Failure> {
        if spend(&self.added, n, NEW_PER_MINUTE, Duration::from_secs(60), Instant::now()) {
            return Ok(());
        }
        Err((E::Busy, format!("at most {NEW_PER_MINUTE} downloads can be added in a minute; wait and try again")))
    }
}

pub(crate) fn analyses() -> Arc<tokio::sync::Semaphore> {
    Arc::new(tokio::sync::Semaphore::new(MAX_ANALYSES))
}

fn refused(why: impl Into<String>) -> Failure {
    (E::Invalid, why.into())
}

/// The permission the user has not given, by its name on the page.
fn needs(on: bool, name: &str) -> Result<(), Failure> {
    if on {
        return Ok(());
    }
    Err(refused(format!("the user has not allowed this: \"{name}\" is off in VoltGet, Options, MCP & CLI")))
}
const SEE_ALL: &str = "See my other downloads and statistics";
const MANAGE: &str = "Control those downloads, and start and stop queues";

/// Text that came from a site: one line, no control or direction characters,
/// no address beyond its host, and not endless.
fn said(text: &str) -> String {
    let invisible = |c: char| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}');
    voltget_core::redact::urls(text).chars().map(|c| if c == '\n' || c == '\t' { ' ' } else { c }).filter(|c| !invisible(*c)).take(300).collect()
}

/// An address an agent may give. The connection itself is checked again at
/// every address it opens (`LocalDestinations::Deny`), redirects included;
/// this is the plain answer before anything is added.
async fn address(core: &CoreState, url: &str, schemes: &[&str]) -> Result<String, Failure> {
    let url = url.trim();
    if url.is_empty() || url.len() > 8192 || url.chars().any(char::is_control) {
        return Err(refused("not an address"));
    }
    let parsed = url::Url::parse(url).map_err(|_| refused("not an address"))?;
    if !schemes.contains(&parsed.scheme()) {
        return Err(refused(format!("only {} addresses are taken here", schemes.join(", "))));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(refused("the address names no server"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(refused("an address with a user name or password in it is not taken from an agent"));
    }
    let proxied = core.inner.lock().await.settings.proxy.is_some();
    if crate::aims_at_this_computer(parsed.as_str(), proxied).await {
        return Err(refused("the address points at this computer, which an agent may not download from"));
    }
    Ok(url.to_string())
}

/// `\\?\C:\x` as `C:\x`, which everything else compares and shows.
fn plain(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(share) => PathBuf::from(format!(r"\\{share}")),
            None => PathBuf::from(rest),
        },
        None => p,
    }
}

/// Where `path` really is: every link and junction in the part that exists
/// followed, the rest as written (it has been checked for `..`).
fn resolved(path: &Path) -> Result<PathBuf, String> {
    let mut at = path.to_path_buf();
    let mut rest = Vec::new();
    loop {
        match std::fs::canonicalize(&at) {
            Ok(real) => {
                if !real.is_dir() {
                    return Err("part of that path is a file, not a folder".into());
                }
                let mut out = plain(real);
                out.extend(rest.iter().rev());
                return Ok(out);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // There, but leading nowhere: what it will lead to is not known.
                if std::fs::symlink_metadata(&at).is_ok() {
                    return Err("part of that path is a link that leads nowhere".into());
                }
                let Some(name) = at.file_name().map(std::ffi::OsStr::to_os_string) else {
                    return Err("there is no such drive".into());
                };
                rest.push(name);
                if !at.pop() {
                    return Err("there is no such drive".into());
                }
            }
            Err(_) => return Err("that folder cannot be read".into()),
        }
    }
}

fn same_part(a: &Component, b: &Component) -> bool {
    if cfg!(windows) {
        a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// Whether `path` is `root` or below it. Both resolved.
fn within(root: &Path, path: &Path) -> bool {
    let mut p = path.components();
    root.components().all(|r| p.next().is_some_and(|c| same_part(&r, &c)))
}

/// The folder an agent named, resolved, if it is in one of `roots`.
fn settle(folder: &str, roots: &[PathBuf]) -> Result<PathBuf, String> {
    let folder = folder.trim();
    if folder.starts_with(r"\\") || folder.starts_with("//") {
        return Err("a network or device path is not taken from an agent".into());
    }
    rules::check_folder(folder).map_err(|e| e.replace("a rule's folder", "the folder"))?;
    let real = resolved(Path::new(folder))?;
    let allowed = roots.iter().filter_map(|r| resolved(r).ok()).any(|r| within(&r, &real));
    if !allowed {
        return Err("that folder is not one the user allowed: the download folder, and those added in VoltGet, Options, MCP & CLI".into());
    }
    Ok(real)
}

/// [`resolved`] off the async threads: a disk that is off answers late.
pub(crate) async fn resolved_folder(folder: PathBuf) -> Result<PathBuf, String> {
    tokio::task::spawn_blocking(move || resolved(&folder)).await.map_err(|e| e.to_string())?
}

/// Whether a folder an agent's download was given still is where it was: a
/// link or junction put in its place since would take the file elsewhere.
pub(crate) async fn still_there(folder: &str) -> bool {
    let given = PathBuf::from(folder);
    match resolved_folder(given.clone()).await {
        Ok(now) => within(&given, &now) && within(&now, &given),
        Err(_) => false,
    }
}

impl CoreState {
    /// The page's settings.
    pub async fn automation(&self) -> AutomationSettings {
        self.inner.lock().await.settings.automation.clone()
    }

    pub fn automation_status(&self) -> AutomationStatus {
        let up = self.local_api_listening();
        AutomationStatus {
            agents_ready: up && self.doors.agent_open(),
            scripts_ready: up && self.doors.full_open(),
            agent_connections: MAX_CONNECTIONS - self.doors.agents.available_permits(),
        }
    }

    /// Keep the page's settings. Only VoltGet's own window calls this: the
    /// API has no method for it. Turning agents off ends every one of their
    /// connections before this returns, and their token is gone.
    pub async fn set_automation(&self, mut a: AutomationSettings) -> crate::ApiResult<()> {
        let mut kept: Vec<String> = Vec::new();
        for f in std::mem::take(&mut a.folders) {
            let f = f.trim().to_string();
            rules::check_folder(&f).map_err(|e| CoreApiError::InvalidRequest(e.replace("a rule's folder", "the folder")))?;
            if !Path::new(&f).components().any(|c| matches!(c, Component::Normal(_))) {
                return Err(CoreApiError::InvalidRequest("a whole drive cannot be opened to agents: choose a folder on it".into()));
            }
            if !kept.iter().any(|k| within(Path::new(k), Path::new(&f)) && within(Path::new(&f), Path::new(k))) {
                kept.push(f);
            }
        }
        if kept.len() > MAX_FOLDERS {
            return Err(CoreApiError::InvalidRequest(format!("at most {MAX_FOLDERS} folders")));
        }
        a.folders = kept;
        let was = {
            let mut inner = self.inner.lock().await;
            std::mem::replace(&mut inner.settings.automation, a.clone())
        };
        if !a.mcp_enabled {
            self.doors.close_agent();
            voltget_local_api::forget_agent_token(&self.config.state_dir);
        } else if !was.mcp_enabled {
            // Turned on: a token nobody has seen before.
            voltget_local_api::forget_agent_token(&self.config.state_dir);
        }
        self.changed().await?;
        self.settle_local_api().await;
        Ok(())
    }

    /// Folders an agent may name: the download folder (categories' are below
    /// it) and those the user added. A folder the user's own rules choose is
    /// the user's choice, and stands.
    async fn agent_roots(&self) -> Vec<PathBuf> {
        let inner = self.inner.lock().await;
        let mut roots = vec![self.default_dir(&inner.settings)];
        roots.extend(inner.settings.automation.folders.iter().map(PathBuf::from));
        roots
    }

    /// An agent's download is in `jobs`, and may be seen: `Ok(true)` when an
    /// agent added it. What may not be seen is not there.
    async fn agent_sees(&self, id: DownloadId, a: &AutomationSettings) -> Result<bool, Failure> {
        let none = || (E::NotFound, format!("no download with id {}", id.0));
        let inner = self.inner.lock().await;
        let job = inner.jobs.get(&id).filter(|j| j.predownload.is_none()).ok_or_else(none)?;
        if job.request.source.as_ref().is_some_and(|s| s.private) {
            return Err(none());
        }
        if !job.request.agent && !a.see_all && !a.manage {
            return Err(none());
        }
        Ok(job.request.agent)
    }

    /// [`Self::agent_sees`], and may be steered.
    async fn agent_steers(&self, id: DownloadId, a: &AutomationSettings) -> Result<(), Failure> {
        if !self.agent_sees(id, a).await? {
            needs(a.manage, MANAGE)?;
        }
        Ok(())
    }
}

/// A download as an agent sees it: what it needs to say how it stands.
fn shown(s: &DownloadSummary, own: bool) -> Value {
    let word = |v: Value| if v.is_null() { None } else { Some(v) };
    let mut v = json!({
        "id": s.id.0,
        "name": said(&s.file_name),
        "state": s.state,
        "downloaded_bytes": s.downloaded_bytes,
        "total_bytes": s.total_bytes,
        "speed_bps": s.speed_bps,
        "added_by_agent": own,
        "saved_to": s.destination,
    });
    let host = url::Url::parse(&s.url).ok().and_then(|u| u.host_str().map(str::to_string));
    let more = [
        ("percent", s.total_bytes.filter(|t| *t > 0).map(|t| json!((s.downloaded_bytes.min(t) as f64 * 1000.0 / t as f64).round() / 10.0))),
        ("eta_seconds", s.eta_seconds.map(|e| json!(e))),
        ("site", host.map(|h| json!(h))),
        ("address", own.then(|| json!(url_shown(&s.url)))),
        ("waiting", s.waiting.and_then(|w| serde_json::to_value(w).ok()).and_then(word)),
        ("waiting_for_user", s.hold.is_some().then_some(json!(true))),
        ("limit_bps", s.limit_bps.map(|l| json!(l))),
        ("error", s.error.as_ref().map(|e| json!({ "code": e.code, "message": said(&e.message) }))),
        ("torrent", s.torrent.is_some().then_some(json!(true))),
    ];
    for (k, x) in more {
        if let Some(x) = x {
            v[k] = x;
        }
    }
    v
}

/// What every address an agent gives becomes.
fn request(url: String, folder: Option<&Path>, start: bool) -> CreateDownloadRequest {
    let mut req = CreateDownloadRequest::new(url, folder.map(|f| f.to_string_lossy().into_owned()).unwrap_or_default());
    req.agent = true;
    // The user did not type it: trusted as an address from a web page is.
    req.source = Some(DownloadSource { kind: DownloadSourceKind::Document, browser: None, private: false });
    req.start_immediately = start;
    hold(&mut req);
    req
}

/// What is not encrypted waits for the user, as a browser's does.
fn hold(req: &mut CreateDownloadRequest) {
    let lower = req.url.trim().to_ascii_lowercase();
    if lower.starts_with("http:") || lower.starts_with("ftp:") {
        req.hold = Some(DownloadHold::InsecureConnection);
        req.start_immediately = false;
    }
}

/// A name for the file: a name, not a path (made safe again when saved).
fn file_name(p: &Value) -> Result<Option<String>, Failure> {
    let name: Option<String> = opt(p, "file_name")?;
    if name.as_deref().is_some_and(|n| n.len() > 255 || n.contains(['/', '\\', ':']) || n.chars().any(char::is_control)) {
        return Err(refused("file_name is a name, not a path"));
    }
    Ok(name.filter(|n| !n.trim().is_empty()))
}

async fn folder(core: &CoreState, p: &Value) -> Result<Option<PathBuf>, Failure> {
    let Some(f) = opt::<String>(p, "folder")?.filter(|f| !f.trim().is_empty()) else { return Ok(None) };
    let roots = core.agent_roots().await;
    tokio::task::spawn_blocking(move || settle(&f, &roots)).await.map_err(|e| (E::Internal, e.to_string()))?.map(Some).map_err(refused)
}

async fn create(core: &Arc<CoreState>, req: CreateDownloadRequest) -> Result<Value, Failure> {
    let held = req.hold.is_some();
    let id = core.create_download(req).await.map_err(failed)?;
    let own = core.inner.lock().await.jobs.get(&id).is_some_and(|j| j.request.agent);
    if !own {
        return Err(refused("not added: it cannot be added by an agent, for example because it is on the list already. The user can add it in VoltGet"));
    }
    let mut v = json!({ "id": id.0 });
    if held {
        v["waiting_for_user"] = json!(true);
        v["note"] = json!("The connection is not encrypted, so the user has to confirm this download in VoltGet.");
    }
    ok(v)
}

/// A list of files is judged file by file: the agent reads it and adds what
/// it wants, each within its own bounds.
pub(crate) const NO_METALINK: &str = "a Metalink list is not taken from an agent: add the files it names, one by one";

/// One of `add`'s items.
async fn add_one(core: &Arc<CoreState>, item: &Value, folder: Option<&Path>, start: bool) -> Result<Value, Failure> {
    let url: String = param(item, "url")?;
    if url.trim().to_ascii_lowercase().starts_with("magnet:") {
        return Err(refused("a magnet link is added with add_magnet"));
    }
    if crate::metalink::is_metalink_url(url.trim()) {
        return Err(refused(NO_METALINK));
    }
    let url = address(core, &url, &["http", "https", "ftp", "ftps", "ftpes"]).await?;
    let mut req = request(url, folder, start);
    req.file_name = file_name(item)?;
    if let Some(mut c) = opt::<ChecksumSpec>(item, "checksum")? {
        // It checks the file; it does not vouch for another address.
        c.trust = crate::ChecksumTrust::SameSource;
        req.checksum = Some(c.validated().map_err(refused)?);
    }
    create(core, req).await
}

/// One request with the agents' token. Every method an agent has is here.
pub(crate) async fn dispatch(core: &Arc<CoreState>, method: &str, p: Value) -> Result<Value, Failure> {
    let a = core.automation().await;
    if !a.mcp_enabled {
        return Err((E::Unauthorized, "AI agents are turned off in VoltGet".into()));
    }
    let at = opt::<u64>(&p, "id")?;
    let done = answer(core, &a, method, p).await;
    // What changed something, and what was refused: the tool, the download
    // and how it went. Never an address, a name or a folder.
    let reads = matches!(method, "version" | "list" | "info" | "queues" | "stats" | "network");
    if !reads || matches!(&done, Err((E::Invalid, _))) {
        let id = at.or_else(|| done.as_ref().ok().and_then(|v| v.get("id")).and_then(Value::as_u64));
        let how = match &done {
            Ok(_) => "done",
            Err((E::NotFound, _)) => "not_found",
            Err((E::Busy, _)) => "busy",
            Err((E::UnknownMethod, _)) => "unknown",
            Err(_) => "refused",
        };
        let known = METHODS.contains(&method);
        core.journal.record(id, EventKind::AgentRequest, Some(if known { method } else { "unknown" }), Some(how));
    }
    done
}

/// Everything [`answer`] answers.
pub(crate) const METHODS: &[&str] =
    &["version", "list", "info", "add", "magnet", "pause", "resume", "remove", "limit", "queues", "queue.start", "queue.stop", "stats", "network", "media.formats", "media.download"];

async fn answer(core: &Arc<CoreState>, a: &AutomationSettings, method: &str, p: Value) -> Result<Value, Failure> {
    match method {
        "version" => ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": voltget_local_api::PROTOCOL_VERSION,
            "permissions": { "add": a.add, "see_all": a.see_all, "manage": a.manage, "limits": a.limits },
        })),
        "list" => {
            let states: Vec<DownloadState> = opt(&p, "states")?.unwrap_or_default();
            let text: Option<String> = opt(&p, "text")?;
            let limit = opt::<usize>(&p, "limit")?.unwrap_or(100).clamp(1, 500);
            let found = core.search(crate::organize::SearchQuery { text, states, ..Default::default() }, None).await.map_err(failed)?;
            let snap = core.snapshot().await;
            let by_id: std::collections::HashMap<DownloadId, &DownloadSummary> = snap.downloads.iter().map(|d| (d.id, d)).collect();
            let (mut out, mut more) = (Vec::new(), false);
            for i in found.ids {
                let Ok(own) = core.agent_sees(i, a).await else { continue };
                let Some(d) = by_id.get(&i) else { continue };
                if out.len() == limit {
                    more = true;
                    break;
                }
                out.push(shown(d, own));
            }
            ok(json!({ "downloads": out, "more": more }))
        }
        "info" => {
            let id = id(&p)?;
            let own = core.agent_sees(id, a).await?;
            let d = core.get_download(id).await.ok_or((E::NotFound, format!("no download with id {}", id.0)))?;
            let mut v = shown(&d.summary, own);
            if let Some(c) = &d.checksum {
                v["checksum"] = json!({ "algorithm": c.spec.algorithm, "expected": c.spec.value, "verified": c.verified, "actual": c.actual });
            }
            if let Some(h) = &d.sha256 {
                v["sha256"] = json!(h);
            }
            ok(v)
        }
        "add" => {
            needs(a.add, "Add downloads and videos")?;
            let items: Vec<Value> = param(&p, "items")?;
            if items.is_empty() || items.len() > MAX_ITEMS {
                return Err(refused(format!("items holds 1 to {MAX_ITEMS} addresses")));
            }
            let folder = folder(core, &p).await?;
            let start = opt(&p, "start")?.unwrap_or(true);
            core.budget.add(items.len())?;
            let mut results = Vec::with_capacity(items.len());
            for item in &items {
                results.push(match add_one(core, item, folder.as_deref(), start).await {
                    Ok(v) => v,
                    Err((_, why)) => json!({ "error": said(&why) }),
                });
            }
            ok(json!({ "results": results }))
        }
        "magnet" => {
            needs(a.add, "Add downloads and videos")?;
            let url: String = param(&p, "url")?;
            let folder = folder(core, &p).await?;
            core.budget.add(1)?;
            let mut req = request(outward(core, &magnet(&url)?).await?, folder.as_deref(), opt(&p, "start")?.unwrap_or(true));
            req.torrent = Some(TorrentRequest { torrent_file: None, files: None });
            create(core, req).await
        }
        "pause" => {
            let id = id(&p)?;
            core.agent_steers(id, a).await?;
            core.pause(id).await.map_err(failed).and_then(|_| ok(Value::Null))
        }
        "resume" => {
            let id = id(&p)?;
            core.agent_steers(id, a).await?;
            core.start_download(id).await.map_err(failed).and_then(|_| ok(Value::Null))
        }
        "remove" => {
            let id = id(&p)?;
            core.agent_steers(id, a).await?;
            core.remove_keeping_files(id).await.map_err(failed).and_then(|_| ok(Value::Null))
        }
        "limit" => {
            let id = id(&p)?;
            needs(a.limits, "Set a download's speed limit")?;
            core.agent_steers(id, a).await?;
            let bps: Option<u64> = opt(&p, "bps")?;
            if bps == Some(0) {
                return Err(refused("a limit is at least 1 byte per second; leave it out for none"));
            }
            core.set_download_limit(id, bps).await.map_err(failed).and_then(|_| ok(Value::Null))
        }
        "queues" => {
            needs(a.see_all || a.manage, MANAGE)?;
            let snap = core.snapshot().await;
            ok(snap.queues.iter().map(|q| json!({ "id": q.id.0, "name": said(&q.name), "running": q.running, "max_active": q.max_active, "limit_bps": q.limit_bps })).collect::<Vec<_>>())
        }
        "queue.start" | "queue.stop" => {
            needs(a.manage, MANAGE)?;
            let q = queue_of(core, &p).await?;
            if method == "queue.start" { core.start_queue(q).await } else { core.stop_queue(q).await }.map_err(failed).and_then(|_| ok(Value::Null))
        }
        "stats" => {
            needs(a.see_all, SEE_ALL)?;
            let s = core.analytics(opt(&p, "days")?.unwrap_or(30)).await;
            // Totals only: no site, file or adapter.
            ok(json!({
                "from": s.from, "to": s.to, "completed": s.completed, "failed": s.failed, "cancelled": s.cancelled, "bytes": s.bytes,
                "success_rate": s.success_rate, "average_bps": s.average_bps, "average_completion_secs": s.average_completion_secs,
            }))
        }
        "network" => {
            let snap = core.snapshot().await;
            // No IP address, and an adapter's name only with everything else.
            ok(snap
                .interfaces
                .iter()
                .map(|i| {
                    let mut v = json!({ "kind": i.kind, "up": i.is_up, "usable": i.usable, "metered": i.metered, "link_speed_bps": i.link_speed_bps });
                    if a.see_all {
                        v["name"] = json!(said(&i.name));
                    }
                    v
                })
                .collect::<Vec<_>>())
        }
        "media.formats" => {
            needs(a.add, "Add downloads and videos")?;
            let page = address(core, &param::<String>(&p, "page")?, &["http", "https"]).await?;
            let Ok(_one) = core.analyses.clone().try_acquire_owned() else {
                return Err((E::Busy, format!("{MAX_ANALYSES} videos are being read already; wait for one")));
            };
            let req = MediaAnalyzeRequest { page_url: page, owner: Some(OWNER.into()), fresh: opt(&p, "fresh")?.unwrap_or(false), ..Default::default() };
            let mut found = core.analyze_media(req).await.map_err(failed)?;
            // Other downloads of the same video are the user's own matter.
            found.existing.clear();
            found.title = found.title.map(|t| said(&t));
            found.reason = found.reason.map(|t| said(&t));
            ok(found)
        }
        "media.download" => {
            needs(a.add, "Add downloads and videos")?;
            let choice = choice(&p, folder(core, &p).await?)?;
            let mut req = core.media_request_of(Some(OWNER), &param::<String>(&p, "analysis_id")?, &choice).map_err(failed)?;
            core.budget.add(1)?;
            req.agent = true;
            hold(&mut req);
            create(core, req).await
        }
        other => Err((E::UnknownMethod, format!("no method {other:?}"))),
    }
}

/// The choice a caller names: exactly one that was offered, and the file as
/// the site has it unless another is asked for.
pub(crate) fn choice(p: &Value, folder: Option<PathBuf>) -> Result<MediaChoice, Failure> {
    let output: MediaContainer = opt(p, "output")?.unwrap_or(MediaContainer::Original);
    if output.is_auto() {
        return Err(refused("output is original, mp4 or mkv"));
    }
    Ok(MediaChoice {
        option_id: param(p, "option_id")?,
        audio_language: opt(p, "audio_language")?,
        subtitles: opt(p, "subtitles")?.unwrap_or_default(),
        subtitle_mode: Default::default(),
        container: output,
        destination_dir: folder.map(|f| f.to_string_lossy().into_owned()),
        file_name: file_name(p)?,
        start: opt(p, "start")?.unwrap_or(true),
    })
}

/// A magnet link: one torrent, by its hash.
pub(crate) fn magnet(url: &str) -> Result<String, Failure> {
    let url = url.trim();
    if url.len() > 16 * 1024 || !url.to_ascii_lowercase().starts_with("magnet:?") || url.chars().any(char::is_control) {
        return Err(refused("not a magnet link"));
    }
    Ok(url.to_string())
}

/// Addresses in one magnet link, of either kind.
const MAX_SOURCES: usize = 64;

/// An address out in the world: not this computer, not a private network.
fn is_outside(ip: std::net::IpAddr) -> bool {
    use voltget_core::net::context::{is_local_address, is_private_address};
    let ip = ip.to_canonical();
    !(is_local_address(ip) || is_private_address(ip) || ip.is_multicast() || ip == std::net::Ipv4Addr::BROADCAST)
}

/// `url` as it was understood here, when it leads out of this computer and
/// the user's own network; `None` when it does not, or when that cannot be
/// told. The torrent engine reads addresses with a parser of its own, so it
/// is given what was judged, never the text as it came, and nothing two
/// parsers may read differently.
///
/// Only UDP trackers: a web address, HTTPS ones too, can answer with a redirect
/// to anywhere, which the engine follows without asking here. The engine also
/// looks names up itself, later and again and again, so a name is no promise:
/// it is given as the address found for it. `carried`: a SOCKS5 proxy carries
/// torrents and alone may look names up, so a name is dropped.
async fn leads_out(url: String, carried: bool) -> Option<String> {
    if !url.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'\\' | b'@' | b'#')) {
        return None;
    }
    let parsed = url::Url::parse(&url).ok()?;
    if parsed.scheme() != "udp" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    // A host is only understood fully (`2130706433`, `%6c`) under a web scheme.
    let web = url::Url::parse(&format!("http://{}:{port}/", parsed.host_str().filter(|h| !h.is_empty())?)).ok()?;
    let mut host = web.host_str()?.to_string();
    let out = match web.host()? {
        url::Host::Ipv4(ip) => is_outside(ip.into()),
        url::Host::Ipv6(ip) => is_outside(ip.into()),
        url::Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            if !name.contains('.') || [".localhost", ".local", ".internal", ".lan", ".home.arpa"].iter().any(|s| name.ends_with(s)) {
                return None;
            }
            if carried {
                return None;
            }
            let looked = tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((name, port))).await;
            let found: Vec<_> = looked.ok()?.ok()?.map(|a| a.ip()).collect();
            if found.is_empty() || !found.iter().all(|a| is_outside(*a)) {
                return None;
            }
            host = match found.iter().find(|a| a.is_ipv4()).unwrap_or(&found[0]) {
                std::net::IpAddr::V6(ip) => format!("[{ip}]"),
                ip => ip.to_string(),
            };
            true
        }
    };
    out.then(|| format!("udp://{host}:{port}{}{}", parsed.path(), parsed.query().map(|q| format!("?{q}")).unwrap_or_default()))
}

/// An agent's magnet link without what could call this computer or the user's
/// network: a link from a web page is no way to make VoltGet do that. Its UDP
/// trackers and its peers stay when they lead out; web trackers and web seeds
/// never do (`leads_out`). The torrent is still found through those and the DHT.
async fn outward(core: &CoreState, link: &str) -> Result<String, Failure> {
    let mut m = voltget_torrent::MagnetLink::parse(link).map_err(|e| refused(e.to_string()))?;
    // Only a SOCKS5 proxy carries torrents; past any other they go direct.
    let carried = core.torrent_socks5().await.map_err(failed)?.is_some();
    let looks: Vec<_> = std::mem::take(&mut m.trackers).into_iter().take(MAX_SOURCES).map(|u| tokio::spawn(leads_out(u, carried))).collect();
    for look in looks {
        m.trackers.extend(look.await.ok().flatten());
    }
    m.web_seeds.clear();
    let mut out = m.to_uri();
    for p in m.peers.iter().take(MAX_SOURCES) {
        if is_outside(p.ip()) {
            out.push_str("&x.pe=");
            out.push_str(&p.to_string());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voltget-agent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn off_and_narrow_until_the_user_says_otherwise() {
        let a = AutomationSettings::default();
        assert!(!a.mcp_enabled && a.add && !a.see_all && !a.manage && !a.limits && !a.scripts_delete_files && a.folders.is_empty());
        assert_eq!(serde_json::from_str::<AutomationSettings>("{}").unwrap(), a, "a store from before it reads the same");
    }

    #[test]
    fn a_folder_outside_the_allowed_ones_is_refused_however_it_is_written() {
        let d = dir("folders");
        let (inside, outside) = (d.join("in"), d.join("in-not"));
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let roots = [inside.clone()];
        let at = |p: &Path| settle(&p.display().to_string(), &roots);
        assert!(at(&inside).is_ok() && at(&inside.join("new").join("deeper")).is_ok(), "a folder not made yet is judged by where it would be");
        assert!(at(&outside).is_err(), "a name that only begins the same");
        assert!(at(&d).is_err(), "the one above");
        assert!(at(&inside.join("..").join("in-not")).is_err());
        for bad in [r"\\server\share", r"\\?\C:\x", r"\\.\C:\x", "//server/share", "relative", "", "  "] {
            assert!(settle(bad, &roots).is_err(), "{bad:?}");
        }
        if cfg!(windows) {
            assert!(settle(&inside.display().to_string().to_uppercase(), &roots).is_ok(), "Windows does not tell case apart");
            assert!(settle(&format!("{}:stream", inside.display()), &roots).is_err());
            assert!(settle(&format!("{}.", inside.display()), &roots).is_err());
        }
        std::fs::write(inside.join("file"), b"x").unwrap();
        assert!(at(&inside.join("file").join("under")).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_junction_leads_nowhere_an_agent_may_not_go() {
        let d = dir("junction");
        let (inside, outside) = (d.join("in"), d.join("out"));
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = |at: &Path, to: &Path| {
            let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(at).arg(to).output().unwrap();
            assert!(made.status.success(), "{made:?}");
        };
        link(&inside.join("door"), &outside);
        let roots = [inside.clone()];
        assert!(settle(&inside.join("door").display().to_string(), &roots).is_err());
        assert!(settle(&inside.join("door").join("new").display().to_string(), &roots).is_err());
        // Allowed when given, a way out by the time it starts.
        let later = inside.join("later");
        std::fs::create_dir_all(&later).unwrap();
        let given = settle(&later.display().to_string(), &roots).unwrap().display().to_string();
        assert!(still_there(&given).await);
        std::fs::remove_dir(&later).unwrap();
        link(&later, &outside);
        assert!(!still_there(&given).await);
        for l in [inside.join("door"), later] {
            std::fs::remove_dir(l).unwrap();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn a_magnets_addresses_lead_out_or_are_dropped() {
        for carried in [false, true] {
            for (url, kept) in [
                ("udp://203.0.113.5:6969", "udp://203.0.113.5:6969"),
                ("udp://203.0.113.5:6969/announce?k=1", "udp://203.0.113.5:6969/announce?k=1"),
                ("udp://3405803781:80/a", "udp://203.0.113.5:80/a"),
            ] {
                assert_eq!(leads_out(url.into(), carried).await.as_deref(), Some(kept), "{url}");
            }
            for url in [
                "http://127.0.0.1/announce", "http://192.168.1.1/", "udp://10.0.0.1:80", "udp://2130706433:80", "udp://%31%32%37.0.0.1:80", "http://[::1]/", "http://[::ffff:192.168.1.1]/",
                "http://[fd00::1]/", "http://169.254.169.254/", "http://100.64.0.1/", "udp://224.0.0.1:1", "http://255.255.255.255/", "http://localhost/", "http://a.localhost/", "http://router/", "http://nas.local/",
                "udp://203.0.113.5:80?@127.0.0.1:80", "udp://203.0.113.5:80#@127.0.0.1", "http://203.0.113.5\\@127.0.0.1/", "http://u:p@203.0.113.5/", "http://203.0.113.5/ x", "udp://203.0.113.5", "ftp://203.0.113.5/", "x",
                // web trackers, wherever they are: they can redirect
                "http://203.0.113.5/a", "https://203.0.113.5/a", "https://tracker.example/a",
                "udp://[::1]:80", "udp://[::ffff:192.168.1.1]:80", "udp://[fd00::1]:80", "udp://169.254.169.254:80", "udp://100.64.0.1:80", "udp://255.255.255.255:80", "udp://localhost:80", "udp://a.localhost:80", "udp://router:80", "udp://nas.local:80", "udp://u:p@203.0.113.5:80",
            ] {
                assert_eq!(leads_out(url.into(), carried).await, None, "{url}");
            }
        }
        // Names, which the engine looks up again.
        for (url, carried) in [("udp://no-such-name.invalid:80", false), ("udp://tracker.example:80", true)] {
            assert_eq!(leads_out(url.into(), carried).await, None, "{url} {carried}");
        }
    }

    #[test]
    fn budgets_fill_and_empty() {
        let log = std::sync::Mutex::default();
        let t = Instant::now();
        assert!(spend(&log, 50, 60, Duration::from_secs(60), t));
        assert!(!spend(&log, 11, 60, Duration::from_secs(60), t), "refused whole, not in part");
        assert!(spend(&log, 10, 60, Duration::from_secs(60), t));
        assert!(spend(&log, 60, 60, Duration::from_secs(60), t + Duration::from_secs(60)));
    }

    #[test]
    fn a_sites_words_are_one_plain_line() {
        let s = said("A\u{202e}b\nc\u{200b}\u{e0041} https://user:pw@x.example/secret?token=1");
        assert!(!s.contains("secret") && !s.contains("token") && !s.contains("pw"), "{s}");
        assert!(s.starts_with("Ab c "), "{s:?}");
        assert_eq!(said(&"x".repeat(5000)).len(), 300);
    }

    #[test]
    fn what_is_not_encrypted_waits_for_the_user() {
        for (url, held) in [("https://x.example/a", false), ("http://x.example/a", true), ("HTTP://x.example/a", true), ("ftp://x.example/a", true), ("ftps://x.example/a", false)] {
            let r = request(url.into(), None, true);
            assert_eq!((r.hold.is_some(), r.start_immediately), (held, !held), "{url}");
            assert!(r.agent && r.source.is_some(), "an agent's address is never a typed one");
        }
    }

    #[test]
    fn an_output_is_named_or_the_original() {
        let of = |v: Value| choice(&v, None).map(|c| c.container);
        assert_eq!(of(json!({ "option_id": "v1" })).unwrap(), MediaContainer::Original);
        assert_eq!(of(json!({ "option_id": "v1", "output": "mkv" })).unwrap(), MediaContainer::Mkv);
        assert!(of(json!({ "option_id": "v1", "output": "auto" })).is_err());
        assert!(of(json!({ "option_id": "v1", "output": "avi" })).is_err());
        assert!(of(json!({ "option_id": "v1", "file_name": "..\\x" })).is_err());
        assert!(of(json!({ "output": "mp4" })).is_err());
    }
}
