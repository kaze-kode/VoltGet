// SPDX-License-Identifier: AGPL-3.0-only
//! The local API's server (B10): the Core's own methods, for the command
//! line and for scripts, over a named pipe only this Windows user can open.
//! Protocol, pipe and token: `voltget_local_api`; `docs/LOCAL-API.md`.
//!
//! * One listener per user (the pipe is created as the first instance: a
//!   second VoltGet, or anything squatting the name, makes this one stand
//!   aside rather than share it).
//! * Every request carries a token; a wrong one ends the connection. The
//!   user's own allows everything here ([`Scope::Full`]); the agents' allows
//!   what `automation` does ([`Scope::Agent`]) and nothing else.
//! * At most 16 connections at once, 100 requests a second on each, lines
//!   of at most 1 MiB.
//! * What it returns never holds a password, cookie, token or header value;
//!   addresses lose their user information and the values of any signing
//!   or expiry parameters, and a final address (often a signed CDN link) is
//!   cut to its host.

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{watch, Semaphore};

use voltget_local_api::{ErrorCode as E, Request, Response, MAX_MESSAGE, PROTOCOL_VERSION};

use crate::{portable, CoreApiError, CoreState, CreateDownloadRequest, DownloadId, DownloadState};

const MAX_CONNECTIONS: usize = 16;
/// Who the command line's video readings belong to.
const SCRIPTS: &str = "scripts";
const MAX_PER_SECOND: u32 = 100;
/// A connection that sends nothing for this long is closed, so idle ones
/// cannot hold every slot.
const IDLE: Duration = Duration::from_secs(60);

pub(crate) type Failure = (E, String);

/// Whose token a connection uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// The user's: the command line and scripts.
    Full,
    /// AI agents (`automation`).
    Agent,
}

type Door = watch::Sender<Option<Arc<str>>>;

/// The tokens answered now. Closing one takes effect at once: a request in
/// hand is dropped, and nothing is answered after the call that closed it.
pub(crate) struct Doors {
    full: Door,
    agent: Door,
    /// Places for agent connections, fewer than there are in all.
    pub(crate) agents: Arc<Semaphore>,
}

impl Default for Doors {
    fn default() -> Self {
        Self { full: watch::channel(None).0, agent: watch::channel(None).0, agents: Arc::new(Semaphore::new(crate::automation::MAX_CONNECTIONS)) }
    }
}

impl Doors {
    fn of(&self, scope: Scope) -> &Door {
        match scope {
            Scope::Full => &self.full,
            Scope::Agent => &self.agent,
        }
    }

    pub(crate) fn full_open(&self) -> bool {
        self.full.borrow().is_some()
    }

    pub(crate) fn agent_open(&self) -> bool {
        self.agent.borrow().is_some()
    }

    pub(crate) fn close_agent(&self) {
        self.agent.send_replace(None);
    }

    /// Whose token this is, if it is anyone's now.
    fn whose(&self, token: &str) -> Option<Scope> {
        [Scope::Full, Scope::Agent].into_iter().find(|s| self.of(*s).borrow().as_deref().is_some_and(|t| voltget_local_api::tokens_equal(token, t)))
    }
}

/// The wait after a failed accept, doubled per failure in a row up to
/// [`ACCEPT_BACKOFF_MAX`] (N3).
const ACCEPT_BACKOFF_FIRST: Duration = Duration::from_millis(50);
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// The wait after the next failed accept in a row.
fn next_backoff(now: Duration) -> Duration {
    (now * 2).min(ACCEPT_BACKOFF_MAX)
}

impl CoreState {
    /// Start serving, unless turned off in the settings or another VoltGet
    /// already serves this user. Idempotent.
    pub(crate) async fn start_local_api(state: &Arc<CoreState>) {
        let (full, agent) = {
            let s = &state.inner.lock().await.settings;
            (!s.local_api_disabled, s.automation.mcp_enabled)
        };
        if !full && !agent {
            return;
        }
        let dir = &state.config.state_dir;
        let mut slot = state.local_api.lock().unwrap();
        let running = slot.as_ref().is_some_and(|t| !t.is_finished());
        let mut open = Vec::new();
        if full && !(running && state.doors.full_open()) {
            match voltget_local_api::load_or_create_token(dir) {
                Ok(t) => open.push((Scope::Full, t)),
                Err(e) => tracing::warn!(error = %e, "the local API's token could not be made; not serving the command line"),
            }
        }
        if agent && !(running && state.doors.agent_open()) {
            match voltget_local_api::load_or_create_agent_token(dir) {
                Ok(t) => open.push((Scope::Agent, t)),
                Err(e) => tracing::warn!(error = %e, "the agents' token could not be made; not serving agents"),
            }
        }
        if open.is_empty() {
            return;
        }
        if running {
            for (scope, t) in open {
                state.doors.of(scope).send_replace(Some(t.into()));
            }
            return;
        }
        let name = match voltget_local_api::pipe_name() {
            Ok(n) => n,
            Err(e) => return tracing::warn!(error = %e, "the local API has no pipe name"),
        };
        let mut listener = match voltget_browser::pipe::PipeListener::bind(&name) {
            Ok(l) => l,
            Err(e) => return tracing::info!(error = %e, "the local API is served by another VoltGet, or its name is taken; not serving"),
        };
        let me = Arc::downgrade(state);
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
        // Every connection checks its token's door before answering, so none
        // answers after "off" however long its task takes to be cancelled.
        for (scope, t) in open {
            state.doors.of(scope).send_replace(Some(t.into()));
        }
        *slot = Some(tokio::spawn(async move {
            // The connections belong to the listener: stopping it (turning
            // the API off) ends every one of them too.
            let mut conns = tokio::task::JoinSet::new();
            let mut backoff = ACCEPT_BACKOFF_FIRST;
            loop {
                while conns.try_join_next().is_some() {}
                let conn = match listener.accept().await {
                    Ok(c) => {
                        backoff = ACCEPT_BACKOFF_FIRST;
                        c
                    }
                    Err(e) if cfg!(windows) => {
                        tracing::warn!(error = %e, "the local API stopped accepting");
                        return;
                    }
                    // Off Windows an accept fails for a while and then works
                    // again (no descriptors left, a connection reset before
                    // it was taken): the listener waits and goes on, it does
                    // not end for good (N3).
                    Err(e) => {
                        tracing::warn!(error = %e, retry_in_ms = backoff.as_millis() as u64, "the local API could not accept a connection; trying again");
                        tokio::time::sleep(backoff).await;
                        backoff = next_backoff(backoff);
                        continue;
                    }
                };
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    drop(conn);
                    continue;
                };
                let me = me.clone();
                conns.spawn(async move {
                    serve(conn, me).await;
                    drop(permit);
                });
            }
        }));
        tracing::info!("the local API is listening");
    }

    /// Stop serving: the pipe goes away with its listener, and every open
    /// connection with it. No connection answers once this has returned:
    /// cancelling their tasks takes effect later, the closed doors at once.
    pub(crate) fn stop_local_api(&self) {
        let mut slot = self.local_api.lock().unwrap();
        self.doors.full.send_replace(None);
        self.doors.agent.send_replace(None);
        if let Some(t) = slot.take() {
            t.abort();
        }
    }

    /// Serve what the settings say, and nobody else.
    pub(crate) async fn settle_local_api(&self) {
        let (full, agent) = {
            let s = &self.inner.lock().await.settings;
            (!s.local_api_disabled, s.automation.mcp_enabled)
        };
        if !full {
            self.doors.full.send_replace(None);
        }
        if !agent {
            self.doors.agent.send_replace(None);
        }
        if !full && !agent {
            self.stop_local_api();
        } else if let Some(me) = self.me.upgrade().filter(|_| self.config.local_api) {
            CoreState::start_local_api(&me).await;
        }
    }

    /// Turn the local API on or off, now and for later starts.
    pub async fn set_local_api_enabled(&self, enabled: bool) -> crate::ApiResult<()> {
        self.inner.lock().await.settings.local_api_disabled = !enabled;
        if !enabled {
            self.doors.full.send_replace(None);
        }
        let kept = self.changed().await;
        self.settle_local_api().await;
        kept
    }

    /// Whether the local API is serving now.
    pub fn local_api_listening(&self) -> bool {
        self.local_api.lock().unwrap().as_ref().is_some_and(|t| !t.is_finished())
    }
}

/// The other end has gone, while its request is worked on.
async fn gone<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) {
    // It has sent more instead: the next request waits its turn.
    if matches!(reader.fill_buf().await, Ok(b) if !b.is_empty()) {
        std::future::pending::<()>().await;
    }
}

async fn serve<C>(conn: C, me: Weak<CoreState>)
where
    C: tokio::io::AsyncRead + tokio::io::AsyncWrite,
{
    let (r, mut w) = tokio::io::split(conn);
    let mut reader = tokio::io::BufReader::new(r);
    let mut window = Instant::now();
    let mut count = 0u32;
    // An agent's place, from its first request on.
    let mut place = None;
    loop {
        let mut line = String::new();
        let n = match tokio::time::timeout(IDLE, (&mut reader).take(MAX_MESSAGE as u64 + 1).read_line(&mut line)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(n)) => n,
        };
        if n > MAX_MESSAGE || !line.ends_with('\n') {
            let _ = write(&mut w, &Response::err(0, E::BadRequest, "a request line is at most 1 MiB")).await;
            return;
        }
        if window.elapsed() >= Duration::from_secs(1) {
            window = Instant::now();
            count = 0;
        }
        count += 1;
        let req: Request = match serde_json::from_str(line.trim_end()) {
            Ok(r) => r,
            Err(e) => {
                let _ = write(&mut w, &Response::err(0, E::BadRequest, format!("not a request: {e}"))).await;
                continue;
            }
        };
        let Request { v, token, id, method, params } = req;
        let Some(core) = me.upgrade() else { return };
        // Turned off since this connection began: it ends, unanswered.
        if !core.doors.full_open() && !core.doors.agent_open() {
            return;
        }
        let Some(scope) = core.doors.whose(&token) else {
            // No second guess on the same connection.
            let _ = write(&mut w, &Response::err(id, E::Unauthorized, "the token is not VoltGet's, or what it was for is turned off")).await;
            return;
        };
        if scope == Scope::Agent && place.is_none() {
            place = core.doors.agents.clone().try_acquire_owned().ok();
            if place.is_none() {
                let _ = write(&mut w, &Response::err(id, E::Busy, "too many agent connections; wait and try again")).await;
                return;
            }
        }
        let mut door = core.doors.of(scope).subscribe();
        let closed = async { let _ = door.wait_for(|t| !t.as_deref().is_some_and(|t| voltget_local_api::tokens_equal(&token, t))).await; };
        let resp = if v != PROTOCOL_VERSION {
            Response::err(id, E::BadRequest, format!("this VoltGet speaks protocol {PROTOCOL_VERSION}"))
        } else if count > MAX_PER_SECOND || (scope == Scope::Agent && !core.budget.request()) {
            Response::err(id, E::Busy, "too many requests; slow down")
        } else {
            // Reading a video stops when nobody waits for it any more; what
            // changes something is carried through.
            let reading = method == "media.formats";
            let work = async {
                match scope {
                    Scope::Full => dispatch(&core, &method, params).await,
                    Scope::Agent if hidden(&core, &params) => Err((E::NotFound, "there is no such download".into())),
                    Scope::Agent => crate::automation::dispatch(&core, &method, params).await,
                }
            };
            let done = tokio::select! {
                biased;
                _ = closed => return,
                _ = gone(&mut reader), if reading => return,
                r = work => r,
            };
            match done {
                Ok(r) => Response::ok(id, r),
                Err((code, message)) => Response::err(id, code, message),
            }
        };
        if core.doors.whose(&token) != Some(scope) {
            return;
        }
        drop(core);
        if write(&mut w, &resp).await.is_err() {
            return;
        }
    }
}

async fn write<C: tokio::io::AsyncWrite>(w: &mut tokio::io::WriteHalf<C>, resp: &Response) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(resp).map_err(std::io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line).await?;
    w.flush().await
}

/// An Add dialog's pre-download is no download yet (RC2 issue 12).
fn hidden(core: &CoreState, p: &Value) -> bool {
    param::<u64>(p, "id").is_ok_and(|i| core.hidden.contains(DownloadId(i)))
}

pub(crate) fn failed(e: CoreApiError) -> Failure {
    let code = match &e {
        CoreApiError::UnknownDownload(_) => E::NotFound,
        CoreApiError::InvalidTransition { .. } | CoreApiError::InvalidRequest(_) | CoreApiError::AwaitingConfirmation(_) => E::Invalid,
        _ => E::Internal,
    };
    (code, e.to_string())
}

pub(crate) fn param<T: serde::de::DeserializeOwned>(params: &Value, key: &str) -> Result<T, Failure> {
    serde_json::from_value(params.get(key).cloned().unwrap_or(Value::Null)).map_err(|e| (E::Invalid, format!("{key}: {e}")))
}

pub(crate) fn opt<T: serde::de::DeserializeOwned>(params: &Value, key: &str) -> Result<Option<T>, Failure> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|e| (E::Invalid, format!("{key}: {e}"))),
    }
}

pub(crate) fn id(params: &Value) -> Result<DownloadId, Failure> {
    param::<u64>(params, "id").map(DownloadId)
}

pub(crate) fn ok<T: serde::Serialize>(v: T) -> Result<Value, Failure> {
    serde_json::to_value(v).map_err(|e| (E::Internal, e.to_string()))
}

/// A summary as the API shows it.
fn shown(mut s: crate::DownloadSummary) -> crate::DownloadSummary {
    s.url = url_shown(&s.url);
    s
}

/// An address as the local API shows it: no user name or password, no
/// signature value (`redact::signed_query`) and, in a magnet link, every
/// address it carries (trackers, web seeds) cut to `scheme://host/…`: a
/// private tracker's passkey sits in its announce address (O3-2).
pub(crate) fn url_shown(url: &str) -> String {
    let url = voltget_core::redact::signed_query(&portable::strip_userinfo(url));
    let Some(query) = url.strip_prefix("magnet:?") else { return url };
    if !url::form_urlencoded::parse(query.as_bytes()).any(|(_, v)| v.contains("://")) {
        return url;
    }
    let mut out = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if v.contains("://") {
            out.append_pair(&k, &voltget_core::redact::urls(&v));
        } else {
            out.append_pair(&k, &v);
        }
    }
    format!("magnet:?{}", out.finish())
}

/// A queue by id (`2`) or by name (`"Night"`).
pub(crate) async fn queue_of(core: &CoreState, params: &Value) -> Result<crate::QueueId, Failure> {
    let v = params.get("queue").cloned().unwrap_or(Value::Null);
    let queues = core.snapshot().await.queues;
    let found = match &v {
        Value::Number(n) => queues.iter().find(|q| Some(u64::from(q.id.0)) == n.as_u64()),
        Value::String(s) => queues.iter().find(|q| q.name.eq_ignore_ascii_case(s.trim())),
        _ => None,
    };
    found.map(|q| q.id).ok_or((E::NotFound, "there is no such queue".into()))
}

async fn dispatch(core: &Arc<CoreState>, method: &str, p: Value) -> Result<Value, Failure> {
    if hidden(core, &p) {
        return Err(failed(CoreApiError::UnknownDownload(id(&p)?)));
    }
    // Agents have their own list, whatever they are allowed (`automation`).
    let exports: Vec<crate::cloud::ExportRequest> = if method == "add" { opt(&p, "exports")?.unwrap_or_default() } else { Vec::new() };
    let deletes = exports.iter().any(|e| e.delete_local)
        || (method == "remove" && opt::<bool>(&p, "delete_file")? == Some(true)) || (method == "export" && opt::<bool>(&p, "delete_local")? == Some(true));
    if deletes && !core.automation().await.scripts_delete_files {
        return Err((E::Invalid, "scripts may not delete files: turn on \"Allow scripts to delete files\" in VoltGet, Options, MCP & CLI".into()));
    }
    match method {
        "version" => ok(json!({ "version": env!("CARGO_PKG_VERSION"), "protocol": PROTOCOL_VERSION })),
        "list" | "search" => {
            let query: crate::organize::SearchQuery = opt(&p, "query")?.unwrap_or_default();
            let states: Vec<DownloadState> = opt(&p, "states")?.unwrap_or_default();
            let query = crate::organize::SearchQuery { states: if states.is_empty() { query.states } else { states }, ..query };
            let found = core.search(query, None).await.map_err(failed)?;
            let snap = core.snapshot().await;
            let by_id: std::collections::BTreeMap<DownloadId, crate::DownloadSummary> = snap.downloads.into_iter().map(|d| (d.id, d)).collect();
            let limit: usize = opt(&p, "limit")?.unwrap_or(1000).clamp(1, 10_000);
            ok(found.ids.into_iter().filter_map(|i| by_id.get(&i).cloned()).take(limit).map(shown).collect::<Vec<_>>())
        }
        "info" => {
            let id = id(&p)?;
            let mut d = core.get_download(id).await.ok_or((E::NotFound, format!("no download with id {}", id.0)))?;
            d.summary = shown(d.summary);
            d.final_url = d.final_url.map(|u| voltget_core::redact::urls(&u));
            // A private tracker's passkey sits in its announce address (O3-2).
            if let Some(t) = d.torrent.as_mut() {
                for tracker in &mut t.trackers {
                    *tracker = voltget_core::redact::urls(tracker);
                }
            }
            if let Some(s) = d.sources.as_mut() {
                for m in &mut s.list {
                    m.url = voltget_core::redact::signed_query(&portable::strip_userinfo(&m.url));
                }
            }
            ok(d)
        }
        // A Metalink document's text, from a `.meta4` the caller read (the
        // CLI's `add <file.meta4>`): a download for each file it names.
        "add" if p.get("metalink").is_some_and(|m| !m.is_null()) => {
            let text: String = param(&p, "metalink")?;
            let mut base = CreateDownloadRequest::new(String::new(), opt::<String>(&p, "folder")?.unwrap_or_default());
            base.start_immediately = opt(&p, "start")?.unwrap_or(true);
            base.category = opt(&p, "category")?;
            base.tags = opt(&p, "tags")?.unwrap_or_default();
            if p.get("queue").is_some_and(|q| !q.is_null()) {
                base.queue = Some(queue_of(core, &p).await?);
            }
            let ids = core.create_from_metalink_document(&text, base).await.map_err(failed)?;
            ok(json!({ "ids": ids.iter().map(|i| i.0).collect::<Vec<_>>() }))
        }
        "add" => {
            let url: String = param(&p, "url")?;
            let mut req = CreateDownloadRequest::new(url, opt::<String>(&p, "folder")?.unwrap_or_default());
            if req.url.trim().to_ascii_lowercase().starts_with("magnet:") {
                req.url = crate::automation::magnet(&req.url)?;
                req.torrent = Some(crate::dto::TorrentRequest { torrent_file: None, files: None });
            }
            req.file_name = opt(&p, "file_name")?;
            req.start_immediately = opt(&p, "start")?.unwrap_or(true);
            req.category = opt(&p, "category")?;
            req.tags = opt(&p, "tags")?.unwrap_or_default();
            req.mirrors = opt(&p, "mirrors")?.unwrap_or_default();
            req.checksum = opt(&p, "checksum")?;
            req.exports = opt(&p, "exports")?.unwrap_or_default();
            if p.get("queue").is_some_and(|q| !q.is_null()) {
                req.queue = Some(queue_of(core, &p).await?);
            }
            let id = core.create_download(req).await.map_err(failed)?;
            ok(json!({ "id": id.0 }))
        }
        "pause" => core.pause(id(&p)?).await.map_err(failed).and_then(|_| ok(Value::Null)),
        "resume" | "retry" => core.start_download(id(&p)?).await.map_err(failed).and_then(|_| ok(Value::Null)),
        "cancel" => core.cancel(id(&p)?).await.map_err(failed).and_then(|_| ok(Value::Null)),
        "remove" => {
            let delete: bool = opt(&p, "delete_file")?.unwrap_or(false);
            let id = id(&p)?;
            // What stayed, and why, is an event for the windows; this caller
            // has only the answer (F01).
            let mut events = core.subscribe_events();
            core.remove(id, delete).await.map_err(failed)?;
            loop {
                match events.try_recv() {
                    Ok(crate::CoreEvent::FilesKept(k)) if k.id == id => return ok(json!({ "files_kept": k })),
                    Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(_) => return ok(Value::Null),
                }
            }
        }
        "advice" => ok(core.advice(id(&p)?).await.map_err(failed)?),
        "journal" => {
            let q = crate::journal::JournalQuery { download: opt::<u64>(&p, "id")?, limit: opt(&p, "limit")?, ..Default::default() };
            ok(core.journal(q).await)
        }
        "queues" => {
            let snap = core.snapshot().await;
            ok(snap
                .queues
                .iter()
                .map(|q| json!({ "id": q.id.0, "name": q.name, "running": q.running, "max_active": q.max_active, "downloads": q.order.len(), "limit_bps": q.limit_bps }))
                .collect::<Vec<_>>())
        }
        "queue.start" => {
            let q = queue_of(core, &p).await?;
            core.start_queue(q).await.map_err(failed).and_then(|_| ok(Value::Null))
        }
        "queue.stop" => {
            let q = queue_of(core, &p).await?;
            core.stop_queue(q).await.map_err(failed).and_then(|_| ok(Value::Null))
        }
        "rules" => ok(core.rules().await),
        "rules.test" => {
            let url: String = param(&p, "url")?;
            let mut req = CreateDownloadRequest::new(url, "");
            req.file_name = opt(&p, "file_name")?;
            req.mime_hint = opt(&p, "mime")?;
            req.size_hint = opt(&p, "size")?;
            ok(core.test_rules(req).await)
        }
        "providers" => ok(core.providers().await),
        // A download's own speed cap; `bps` null removes it.
        "limit" => {
            let bps: Option<u64> = opt(&p, "bps")?;
            core.set_download_limit(id(&p)?, bps).await.map_err(failed).and_then(|_| ok(Value::Null))
        }
        // Cloud Export: destinations as configured (never a credential), and
        // exports of completed downloads.
        "cloud.destinations" => ok(core.cloud_destinations().await),
        "cloud.providers" => ok(core.cloud_providers()),
        "export" => {
            let destination: u32 = param(&p, "destination")?;
            let delete_local: bool = opt(&p, "delete_local")?.unwrap_or(false);
            let seq = core.export_download(id(&p)?, destination, delete_local).await.map_err(failed)?;
            ok(json!({ "export": seq }))
        }
        "export.cancel" => {
            let seq: u32 = param(&p, "export")?;
            core.cancel_export(id(&p)?, seq).await.map_err(failed).and_then(|_| ok(Value::Null))
        }
        "export.retry" => {
            let seq: u32 = param(&p, "export")?;
            core.retry_export(id(&p)?, seq).await.map_err(failed).and_then(|_| ok(Value::Null))
        }
        // A page's video: what it can be saved as, then one of those.
        "media.formats" => {
            let page_url: String = param(&p, "page")?;
            ok(core.analyze_media(crate::MediaAnalyzeRequest { page_url, owner: Some(SCRIPTS.into()), fresh: opt(&p, "fresh")?.unwrap_or(false), ..Default::default() }).await.map_err(failed)?)
        }
        "media.download" => {
            let folder: Option<std::path::PathBuf> = opt(&p, "folder")?;
            let choice = crate::automation::choice(&p, folder)?;
            let req = core.media_request_of(Some(SCRIPTS), &param::<String>(&p, "analysis_id")?, &choice).map_err(failed)?;
            let id = core.create_download(req).await.map_err(failed)?;
            ok(json!({ "id": id.0 }))
        }
        "network" => ok(core.snapshot().await.interfaces),
        "stats" => ok(core.analytics(opt(&p, "days")?.unwrap_or(30)).await),
        other => Err((E::UnknownMethod, format!("no method {other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A private tracker's passkey sits in its announce address, and a
    /// magnet link carries its trackers (O3-2): `info` and `list` show the
    /// tracker's host, never the passkey.
    #[test]
    fn a_magnet_links_trackers_are_shown_without_their_passkeys() {
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Release&tr=https%3A%2F%2Ftracker.example%2Fa%2FPASSKEY1234567890%2Fannounce&tr=udp%3A%2F%2Fopen.example%3A6969%2Fannounce%3Fpasskey%3DPASSKEY0987654321";
        let shown = url_shown(magnet);
        assert!(!shown.contains("PASSKEY"), "{shown}");
        assert!(shown.contains("tracker.example") && shown.contains("open.example") && shown.contains("0123456789abcdef0123456789abcdef01234567"), "{shown}");
        // Anything else is shown as before.
        assert_eq!(url_shown("https://example.com/a.zip"), "https://example.com/a.zip");
    }

    /// N3: failed accepts in a row wait longer each time, never without a
    /// wait and never more than the cap, so a lasting error neither spins
    /// nor ends the listener.
    #[test]
    fn the_wait_after_a_failed_accept_grows_to_a_cap() {
        let mut wait = ACCEPT_BACKOFF_FIRST;
        assert!(wait > Duration::ZERO);
        let mut seen = vec![wait];
        for _ in 0..20 {
            wait = next_backoff(wait);
            seen.push(wait);
        }
        assert!(seen.windows(2).all(|w| w[1] >= w[0]), "{seen:?}");
        assert_eq!(*seen.last().unwrap(), ACCEPT_BACKOFF_MAX);
        assert_eq!(seen[1], ACCEPT_BACKOFF_FIRST * 2);
    }
}
