// SPDX-License-Identifier: AGPL-3.0-only
//! A provider that behaves like the real one, without the real one.
//!
//! Behind the `test-support` feature, so none of it is built into VoltGet.
//! It exists because the alternative is a test suite that needs a paid
//! account and an Internet connection to say whether the code works, which
//! means a suite that does not run.
//!
//! One state machine, reachable two ways:
//!
//! * as an [`HttpTransport`], for the provider's own tests: no socket, no
//!   timing, no ports;
//! * as a real HTTP server on loopback ([`MockProvider::serve`]), for the
//!   Core's tests: the Core's own transport, its proxy handling and its JSON
//!   all take part, and the files it hands out are really downloaded.
//!
//! What it does **not** do is pretend to be Real-Debrid faithfully in every
//! detail. It answers the documented shapes this code reads, and is
//! deliberately strict about them, so a change in what the provider module
//! sends is caught here.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::http::{HttpRequest, HttpResponse, HttpTransport, TransportError};

/// A torrent the mock knows about.
#[derive(Debug, Clone)]
pub struct MockTorrent {
    pub id: String,
    pub name: String,
    pub info_hash: String,
    /// Relative path and content, in the torrent's own order.
    pub files: Vec<(String, Vec<u8>)>,
    /// Chosen file ids (1-based, as the service numbers them). Empty until
    /// the caller selects.
    pub selected: Vec<usize>,
    /// The service's own status word.
    pub status: String,
    /// Polls of `info` still to go before it becomes `downloaded`. Zero means
    /// the provider already had it: the cached case.
    pub polls_left: u32,
    pub progress: f64,
}

/// What a new torrent looks like when the mock is handed one.
#[derive(Debug, Clone)]
pub struct MockTorrentSpec {
    pub name: String,
    pub files: Vec<(String, Vec<u8>)>,
    /// Polls spent in `downloading` after the files are chosen.
    pub polls_before_ready: u32,
    /// Answer `magnet_conversion` for this many polls first.
    pub polls_in_metadata: u32,
}

impl Default for MockTorrentSpec {
    fn default() -> Self {
        Self {
            name: "show".into(),
            files: vec![("show/one.bin".into(), payload(1024, 1)), ("show/two.bin".into(), payload(2048, 2))],
            polls_before_ready: 0,
            polls_in_metadata: 0,
        }
    }
}

/// Deterministic bytes: position-dependent, so a misplaced range shows up.
pub fn payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed).wrapping_add((i >> 8) as u8)).collect()
}

#[derive(Default)]
struct State {
    torrents: BTreeMap<String, MockTorrent>,
    /// Files the mock serves at `/dl/<name>`.
    payloads: BTreeMap<String, Vec<u8>>,
    requests: Vec<HttpRequest>,
    unrestrict_error: Option<(String, u16)>,
    unrestrict_name: Option<String>,
    rate_limit_next: Option<u64>,
    spec: MockTorrentSpec,
    next_id: u64,
    /// Every submission makes a new task, as the real service does.
    duplicates: bool,
    /// Accept the next submission, then answer as if the gateway failed.
    lose_next_add_reply: bool,
    /// Answer this many API calls with a bare 503 first.
    busy_calls: u32,
    /// Answer this many file downloads with this status first: a signed link
    /// that has run out.
    expired_downloads: (u32, u16),
}

/// A stand-in for a debrid provider.
pub struct MockProvider {
    state: Mutex<State>,
    token: String,
    revoked: AtomicBool,
    garbage: AtomicBool,
    calls: AtomicU64,
    /// Set once the mock is serving, so its answers can name themselves.
    base: Mutex<String>,
}

impl MockProvider {
    /// The base URL a transport-only test passes to the provider. Nothing
    /// resolves it: the transport never leaves this process.
    pub const BASE: &'static str = "https://mock.debrid.test/rest/1.0";

    /// The token this mock accepts. Anything else is answered `bad_token`.
    pub const TOKEN: &'static str = "TESTTOKEN0123456789ABCDEF";

    pub fn new() -> Arc<Self> {
        Self::with_spec(MockTorrentSpec::default())
    }

    pub fn with_spec(spec: MockTorrentSpec) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State { spec, next_id: 1, ..Default::default() }),
            token: Self::TOKEN.to_string(),
            revoked: AtomicBool::new(false),
            garbage: AtomicBool::new(false),
            calls: AtomicU64::new(0),
            base: Mutex::new(Self::BASE.to_string()),
        })
    }

    /// Serve on loopback and answer real HTTP. Returns the API base URL.
    ///
    /// The listener lives as long as the returned guard, which also keeps the
    /// mock alive, so a test drops one thing and the port is gone.
    pub async fn serve(self: &Arc<Self>) -> std::io::Result<MockServer> {
        self.serve_on("127.0.0.1").await
    }

    /// The same, on a chosen address.
    ///
    /// Only the by-hand pass needs this: VoltGet binds every socket to a real
    /// adapter, so a running app cannot reach a loopback server at all. A
    /// test never uses anything but loopback.
    pub async fn serve_on(self: &Arc<Self>, host: &str) -> std::io::Result<MockServer> {
        let listener = tokio::net::TcpListener::bind((host, 0)).await?;
        let addr = listener.local_addr()?;
        let base = format!("http://{addr}/rest/1.0");
        *self.base.lock().unwrap() = base.clone();
        let me = self.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let me = me.clone();
                tokio::spawn(async move {
                    let _ = serve_connection(me, stream).await;
                });
            }
        });
        Ok(MockServer { base, addr, task, _mock: self.clone() })
    }

    /// Every request the mock has been given.
    pub fn requests(&self) -> Vec<HttpRequest> {
        self.state.lock().unwrap().requests.clone()
    }

    /// How many calls have been made, for asserting that polling is not wild.
    pub fn call_count(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }

    /// Answer unrestriction with this service error, once configured.
    pub fn set_unrestrict_error(&self, slug: &str, status: u16) {
        self.state.lock().unwrap().unrestrict_error = Some((slug.to_string(), status));
    }

    pub fn clear_unrestrict_error(&self) {
        self.state.lock().unwrap().unrestrict_error = None;
    }

    /// Claim this file name when unrestricting, whatever the link says.
    ///
    /// A real provider reports the hoster's name, and a hoster will report
    /// whatever it likes. This is how a test makes it report something
    /// hostile.
    pub fn set_unrestrict_name(&self, name: &str) {
        self.state.lock().unwrap().unrestrict_name = Some(name.to_string());
    }

    /// Answer the next call with 429 and this `Retry-After`.
    pub fn rate_limit_next(&self, seconds: u64) {
        self.state.lock().unwrap().rate_limit_next = Some(seconds);
    }

    /// Make a new task for every submission, even of the same torrent, as
    /// the real service does. By default the mock is forgiving and hands back
    /// the task it already has.
    pub fn set_duplicates(&self, on: bool) {
        self.state.lock().unwrap().duplicates = on;
    }

    /// Accept the next submission, then answer 504 as if the reply was lost
    /// on the way back.
    pub fn lose_next_add_reply(&self) {
        self.state.lock().unwrap().lose_next_add_reply = true;
    }

    /// Answer the next `n` API calls with a bare 503: the service having a
    /// bad moment.
    pub fn busy_for(&self, n: u32) {
        self.state.lock().unwrap().busy_calls = n;
    }

    /// Stop accepting the token, as revoking it on the website would.
    pub fn revoke_token(&self, revoked: bool) {
        self.revoked.store(revoked, Ordering::SeqCst);
    }

    /// Answer the next `n` downloads of a served file with `status`, as a
    /// hoster does once a signed link has run out.
    pub fn expire_next_downloads(&self, n: u32, status: u16) {
        self.state.lock().unwrap().expired_downloads = (n, status);
    }

    /// Forget a remote task, as a user deleting it on the website would.
    pub fn delete_torrent(&self, id: &str) {
        self.state.lock().unwrap().torrents.remove(id);
    }

    /// Answer with something that is not JSON.
    pub fn set_garbage(&self, on: bool) {
        self.garbage.store(on, Ordering::SeqCst);
    }

    /// Force a remote task into a status.
    pub fn set_torrent_status(&self, id: &str, status: &str) {
        if let Some(t) = self.state.lock().unwrap().torrents.get_mut(id) {
            t.status = status.to_string();
            t.polls_left = 0;
        }
    }

    /// What a torrent submitted from now on looks like.
    pub fn set_spec(&self, spec: MockTorrentSpec) {
        self.state.lock().unwrap().spec = spec;
    }

    /// Remote tasks the mock is holding. A restart test asserts on this.
    pub fn torrents(&self) -> Vec<MockTorrent> {
        self.state.lock().unwrap().torrents.values().cloned().collect()
    }

    /// The bytes the mock serves for a file, so a test can compare them with
    /// what landed on disk.
    pub fn payload_of(&self, path: &str) -> Option<Vec<u8>> {
        let state = self.state.lock().unwrap();
        state
            .torrents
            .values()
            .flat_map(|t| t.files.iter())
            .find(|(p, _)| p == path)
            .map(|(_, b)| b.clone())
            .or_else(|| state.payloads.get(path).cloned())
    }

    /// Serve `bytes` at `/dl/<name>`, which is what an unrestricted link for
    /// a plain hoster URL points at.
    pub fn set_link_payload(&self, name: &str, bytes: Vec<u8>) {
        self.state.lock().unwrap().payloads.insert(name.to_string(), bytes);
    }

    // ── the state machine ──────────────────────────────────────────────────

    fn answer(&self, request: &HttpRequest) -> HttpResponse {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.state.lock().unwrap().requests.push(request.clone());

        if let Some(seconds) = self.state.lock().unwrap().rate_limit_next.take() {
            return reply(429, &[("retry-after", &seconds.to_string())], br#"{"error":"too_many_requests","error_code":34}"#.to_vec());
        }
        if self.garbage.load(Ordering::SeqCst) {
            return reply(200, &[], b"<html>not json at all</html>".to_vec());
        }

        let path = request.url.split_once("/rest/1.0").map(|(_, p)| p).unwrap_or(&request.url);
        let (path, _query) = path.split_once('?').unwrap_or((path, ""));
        if !path.starts_with("/dl/") {
            let mut state = self.state.lock().unwrap();
            if state.busy_calls > 0 {
                state.busy_calls -= 1;
                return reply(503, &[], Vec::new());
            }
        }

        // A file the mock serves. No token needed: a signed link stands alone.
        if let Some(name) = path.strip_prefix("/dl/") {
            {
                let mut state = self.state.lock().unwrap();
                if state.expired_downloads.0 > 0 {
                    state.expired_downloads.0 -= 1;
                    return reply(state.expired_downloads.1, &[], Vec::new());
                }
            }
            let name = urlencoding::decode(name).map(|s| s.into_owned()).unwrap_or_else(|_| name.to_string());
            return match self.payload_of(&name) {
                Some(bytes) => reply(200, &[("content-type", "application/octet-stream")], bytes),
                None => reply(404, &[], b"{}".to_vec()),
            };
        }

        let authorised = request
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == &format!("Bearer {}", self.token));
        if !authorised || self.revoked.load(Ordering::SeqCst) {
            return reply(401, &[], br#"{"error":"bad_token","error_code":8}"#.to_vec());
        }

        match (request.method, path) {
            (_, "/user") => reply(
                200,
                &[],
                br#"{"id":1,"username":"tester","email":"t@example.test","type":"premium","premium":864000,"expiration":"2026-01-01T03:04:05.000Z"}"#.to_vec(),
            ),
            (_, "/hosts/domains") => reply(200, &[], br#"["hoster.example","other.example"]"#.to_vec()),
            (_, "/unrestrict/link") => self.unrestrict(request),
            (_, "/torrents/addMagnet") => self.add(field(&request.body, "magnet").unwrap_or_default().as_str()),
            (_, "/torrents/addTorrent") => self.add(""),
            (_, "/torrents") => {
                let state = self.state.lock().unwrap();
                let list: Vec<serde_json::Value> = state
                    .torrents
                    .values()
                    .rev()
                    .map(|t| serde_json::json!({ "id": t.id, "hash": t.info_hash, "status": t.status }))
                    .collect();
                if list.is_empty() {
                    reply(204, &[], Vec::new())
                } else {
                    reply(200, &[], serde_json::Value::Array(list).to_string().into_bytes())
                }
            }
            (_, p) if p.starts_with("/torrents/info/") => self.info(&p["/torrents/info/".len()..]),
            (_, p) if p.starts_with("/torrents/selectFiles/") => {
                self.select(&p["/torrents/selectFiles/".len()..], field(&request.body, "files").unwrap_or_default())
            }
            (_, p) if p.starts_with("/torrents/delete/") => {
                let id = &p["/torrents/delete/".len()..];
                let removed = self.state.lock().unwrap().torrents.remove(id).is_some();
                if removed { reply(204, &[], Vec::new()) } else { reply(404, &[], b"{}".to_vec()) }
            }
            _ => reply(404, &[], br#"{"error":"unknown_ressource","error_code":7}"#.to_vec()),
        }
    }

    fn unrestrict(&self, request: &HttpRequest) -> HttpResponse {
        if let Some((slug, status)) = self.state.lock().unwrap().unrestrict_error.clone() {
            return reply(status, &[], format!(r#"{{"error":"{slug}","error_code":1}}"#).into_bytes());
        }
        let Some(link) = field(&request.body, "link") else {
            return reply(400, &[], br#"{"error":"bad_request","error_code":2}"#.to_vec());
        };
        // A real link, from the mock's own torrents, is passed straight back
        // as something downloadable; a hoster link becomes a payload.
        if let Some(name) = link.split("/dl/").nth(1) {
            let name = urlencoding::decode(name).map(|s| s.into_owned()).unwrap_or_else(|_| name.to_string());
            let size = self.payload_of(&name).map(|b| b.len()).unwrap_or(0);
            let file = name.rsplit('/').next().unwrap_or(&name).to_string();
            return reply(
                200,
                &[],
                serde_json::json!({
                    "filename": file,
                    "filesize": size,
                    "host": "hoster.example",
                    "download": format!("{}/dl/{}", self.base.lock().unwrap(), urlencoding::encode(&name)),
                })
                .to_string()
                .into_bytes(),
            );
        }
        let host = crate::host_of(&link).unwrap_or_default();
        if !(host == "hoster.example" || host.ends_with(".hoster.example") || host == "other.example") {
            return reply(503, &[], br#"{"error":"unsupported_hoster","error_code":14}"#.to_vec());
        }
        let name = "payload.bin".to_string();
        let size = self.payload_of(&name).map(|b| b.len()).unwrap_or(4096);
        if self.payload_of(&name).is_none() {
            self.set_link_payload(&name, payload(4096, 7));
        }
        let claimed = self.state.lock().unwrap().unrestrict_name.clone().unwrap_or_else(|| name.clone());
        reply(
            200,
            &[],
            serde_json::json!({
                "filename": claimed,
                "filesize": size,
                "host": host,
                "download": format!("{}/dl/{}", self.base.lock().unwrap(), name),
            })
            .to_string()
            .into_bytes(),
        )
    }

    fn add(&self, magnet: &str) -> HttpResponse {
        let mut state = self.state.lock().unwrap();
        let hash = magnet
            .split("btih:")
            .nth(1)
            .map(|s| s.split('&').next().unwrap_or("").to_ascii_lowercase())
            .filter(|h| h.len() == 40)
            .unwrap_or_else(|| "0".repeat(40));
        // One task per info hash, unless the test asked for the real
        // service's behaviour: submitting the same magnet twice is what a
        // restart must not do, and the mock makes that visible either way.
        if !state.duplicates {
            if let Some(existing) = state.torrents.values().find(|t| t.info_hash == hash) {
                let id = existing.id.clone();
                return reply(201, &[], format!(r#"{{"id":"{id}","uri":"/torrents/info/{id}"}}"#).into_bytes());
            }
        }
        let id = format!("T{}", state.next_id);
        state.next_id += 1;
        let spec = state.spec.clone();
        let status = if spec.polls_in_metadata > 0 { "magnet_conversion" } else { "waiting_files_selection" };
        state.torrents.insert(
            id.clone(),
            MockTorrent {
                id: id.clone(),
                name: spec.name,
                info_hash: hash,
                files: spec.files,
                selected: Vec::new(),
                status: status.to_string(),
                polls_left: spec.polls_in_metadata,
                progress: 0.0,
            },
        );
        if std::mem::take(&mut state.lose_next_add_reply) {
            return reply(504, &[], Vec::new());
        }
        reply(201, &[], format!(r#"{{"id":"{id}","uri":"/torrents/info/{id}"}}"#).into_bytes())
    }

    fn select(&self, id: &str, files: String) -> HttpResponse {
        let id = urlencoding::decode(id).map(|s| s.into_owned()).unwrap_or_else(|_| id.to_string());
        let mut state = self.state.lock().unwrap();
        let polls = state.spec.polls_before_ready;
        let Some(t) = state.torrents.get_mut(&id) else {
            return reply(404, &[], b"{}".to_vec());
        };
        t.selected = if files == "all" {
            (1..=t.files.len()).collect()
        } else {
            files.split(',').filter_map(|s| s.trim().parse::<usize>().ok()).filter(|i| *i >= 1 && *i <= t.files.len()).collect()
        };
        if t.selected.is_empty() {
            return reply(400, &[], br#"{"error":"bad_request","error_code":2}"#.to_vec());
        }
        t.polls_left = polls;
        t.status = if polls == 0 { "downloaded".into() } else { "downloading".into() };
        t.progress = if polls == 0 { 100.0 } else { 0.0 };
        reply(204, &[], Vec::new())
    }

    fn info(&self, id: &str) -> HttpResponse {
        let id = urlencoding::decode(id).map(|s| s.into_owned()).unwrap_or_else(|_| id.to_string());
        let base = self.base.lock().unwrap().clone();
        let mut state = self.state.lock().unwrap();
        let Some(t) = state.torrents.get_mut(&id) else {
            return reply(404, &[], br#"{"error":"unknown_ressource","error_code":7}"#.to_vec());
        };
        // Time only passes when someone asks, so a test never waits.
        if t.polls_left > 0 {
            t.polls_left -= 1;
            if t.status == "magnet_conversion" && t.polls_left == 0 {
                t.status = "waiting_files_selection".into();
            } else if t.status == "downloading" {
                t.progress = if t.polls_left == 0 { 100.0 } else { 100.0 - (t.polls_left as f64 * 10.0).min(90.0) };
                if t.polls_left == 0 {
                    t.status = "downloaded".into();
                }
            }
        }
        let files: Vec<serde_json::Value> = t
            .files
            .iter()
            .enumerate()
            .map(|(i, (path, bytes))| {
                serde_json::json!({
                    "id": i + 1,
                    "path": format!("/{path}"),
                    "bytes": bytes.len(),
                    "selected": if t.selected.contains(&(i + 1)) { 1 } else { 0 },
                })
            })
            .collect();
        let links: Vec<String> = if t.status == "downloaded" {
            t.selected
                .iter()
                .filter_map(|i| t.files.get(i - 1))
                .map(|(path, _)| format!("{base}/dl/{}", urlencoding::encode(path)))
                .collect()
        } else {
            Vec::new()
        };
        let total: u64 = t.selected.iter().filter_map(|i| t.files.get(i - 1)).map(|(_, b)| b.len() as u64).sum();
        let body = serde_json::json!({
            "id": t.id,
            "filename": t.name,
            "hash": t.info_hash,
            "bytes": if total > 0 { total } else { t.files.iter().map(|(_, b)| b.len() as u64).sum::<u64>() },
            "status": t.status,
            "progress": t.progress,
            "files": files,
            "links": links,
        });
        reply(200, &[], body.to_string().into_bytes())
    }
}

impl HttpTransport for MockProvider {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, TransportError>> + Send + 'a>> {
        Box::pin(async move { Ok(self.answer(&request)) })
    }
}

/// A running mock. Dropping it stops serving.
pub struct MockServer {
    /// The API root to configure a provider with.
    pub base: String,
    pub addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
    _mock: Arc<MockProvider>,
}

impl MockServer {
    /// A hoster link the mock's account supports.
    pub fn hoster_link(&self) -> String {
        "https://hoster.example/f/abc".to_string()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn reply(status: u16, headers: &[(&str, &str)], body: Vec<u8>) -> HttpResponse {
    HttpResponse {
        status,
        headers: headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.to_string())).collect(),
        body,
    }
}

/// One field of a form-encoded body.
fn field(body: &[u8], name: &str) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    text.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (urlencoding::decode(k).ok()? == name).then(|| urlencoding::decode(v).ok().map(|s| s.into_owned()))?
    })
}

// ── the loopback server ────────────────────────────────────────────────────

async fn serve_connection(mock: Arc<MockProvider>, mut stream: tokio::net::TcpStream) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut buffer = Vec::new();
    loop {
        // Read one request: headers to the blank line, then the body.
        let head_end = loop {
            if let Some(i) = find(&buffer, b"\r\n\r\n") {
                break i + 4;
            }
            let mut chunk = [0u8; 8192];
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Ok(());
            }
            buffer.extend_from_slice(&chunk[..n]);
            if buffer.len() > 64 * 1024 * 1024 {
                return Ok(());
            }
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
        let mut lines = head.lines();
        let start = lines.next().unwrap_or_default().to_string();
        let mut parts = start.split_whitespace();
        let method = parts.next().unwrap_or("GET").to_string();
        let target = parts.next().unwrap_or("/").to_string();
        let mut headers = Vec::new();
        let mut length = 0usize;
        for line in lines {
            let Some((k, v)) = line.split_once(':') else { continue };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
            if k == "content-length" {
                length = v.parse().unwrap_or(0);
            }
            headers.push((k, v));
        }
        while buffer.len() < head_end + length {
            let mut chunk = [0u8; 8192];
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Ok(());
            }
            buffer.extend_from_slice(&chunk[..n]);
        }
        let body = buffer[head_end..head_end + length].to_vec();
        buffer.drain(..head_end + length);

        let request = HttpRequest {
            method: match method.as_str() {
                "POST" => crate::http::Method::Post,
                "PUT" => crate::http::Method::Put,
                "DELETE" => crate::http::Method::Delete,
                _ => crate::http::Method::Get,
            },
            url: target,
            headers,
            body,
            timeout: std::time::Duration::from_secs(30),
        };
        let response = mock.answer(&request);

        let mut out = format!("HTTP/1.1 {} {}\r\n", response.status, reason(response.status));
        for (k, v) in &response.headers {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        if !response.headers.contains_key("content-type") {
            out.push_str("content-type: application/json\r\n");
        }
        // Ranges are not served: the Core's engine falls back to one whole
        // request, which is what a debrid link often allows anyway.
        out.push_str("accept-ranges: none\r\n");
        out.push_str(&format!("content-length: {}\r\n\r\n", response.body.len()));
        stream.write_all(out.as_bytes()).await?;
        stream.write_all(&response.body).await?;
        stream.flush().await?;
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
