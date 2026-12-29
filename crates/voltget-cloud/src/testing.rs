// SPDX-License-Identifier: AGPL-3.0-only
//! Fake providers in memory, behind a [`CloudTransport`], for tests: Google
//! Drive, OneDrive, Dropbox, S3, Telegram, and (`testing_more`) Nextcloud, a
//! generic WebDAV server, MediaFire, Box, pCloud and a build's token
//! service, each answering the subset of
//! its API VoltGet uses, the way the real one does (sessions, ranges,
//! offsets, errors), with faults to inject. Never built into the app.
//!
//! This proves VoltGet's side of each protocol against a faithful model. It
//! is not the real provider: nothing here counts as real-provider
//! validation.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use base64::Engine as _;
use bytes::Bytes;
use sha2::{Digest, Sha256};

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method, TransportError};
use crate::oauth::OAuthEndpoints;
use crate::upload::Endpoints;

#[path = "testing_more.rs"]
mod more;
pub use more::*;

pub const ACCESS_KEY: &str = "AKIAFAKEFAKEFAKE";
pub const SECRET_KEY: &str = "fake/secret/key";
pub const BOT_TOKEN: &str = "123456:AAFAKE-bot-token-for-voltget-tests";
pub const CLIENT_ID: &str = "voltget-test-client";

/// The fake providers' addresses.
pub fn endpoints() -> Endpoints {
    let oauth = |p: &str, device: bool| OAuthEndpoints {
        device: device.then(|| format!("https://oauth.fake/{p}/device")),
        authorize: (!device).then(|| format!("https://oauth.fake/{p}/authorize")),
        token: format!("https://oauth.fake/{p}/token"),
        scope: "files".into(),
        revoke: (p == "google").then(|| format!("https://oauth.fake/{p}/revoke")),
    };
    let mut e = Endpoints {
        google_api: "https://drive.fake".into(),
        google_upload: "https://drive.fake".into(),
        graph: "https://graph.fake/v1.0".into(),
        dropbox_api: "https://dbapi.fake".into(),
        dropbox_content: "https://dbcontent.fake".into(),
        telegram: "https://tg.fake".into(),
        google_oauth: oauth("google", true),
        microsoft_oauth: oauth("microsoft", true),
        dropbox_oauth: oauth("dropbox", false),
        ..Endpoints::default()
    };
    more::more_endpoints(&mut e);
    e
}

/// A file a fake provider holds.
#[derive(Debug, Clone)]
pub struct Stored {
    pub provider: &'static str,
    /// Folder path (or bucket/key for S3, chat for Telegram).
    pub path: String,
    pub name: String,
    pub bytes: Vec<u8>,
}

/// A one-shot answer to the next request whose URL contains `url_has`.
#[derive(Debug, Clone)]
pub struct Fault {
    pub url_has: String,
    pub status: u16,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Default)]
struct Session {
    path: String,
    name: String,
    total: u64,
    data: Vec<u8>,
    parts: BTreeMap<u32, Vec<u8>>,
}

#[derive(Default)]
pub struct State {
    pub files: Vec<Stored>,
    pub folders: Vec<(String, String)>,
    sessions: HashMap<String, Session>,
    next_id: u64,
    pub access_token: String,
    pub refresh_token: String,
    /// The refresh token no longer works (revoked).
    pub revoked: bool,
    pub faults: VecDeque<Fault>,
    /// Every request after this many fails at the network.
    pub offline_after: Option<usize>,
    pub requests: usize,
    /// Body bytes received, by provider.
    pub received: BTreeMap<&'static str, u64>,
    /// Report a size one byte off, or a wrong checksum, for the next file.
    pub lie_size: bool,
    pub lie_hash: bool,
    /// The storage is full.
    pub full: bool,
    /// A request that carried something it must not have (a token where
    /// none belongs), described.
    pub leaks: Vec<String>,
    /// Device sign-ins: polls before the user "approves".
    pub device_pending_polls: u32,
    /// S3 multipart uploads abandoned (AbortMultipartUpload).
    pub aborted: u32,
    /// Finished Drive sessions: asking one again answers with its file.
    done: HashMap<String, serde_json::Value>,
    /// S3 takes only temporary credentials with this session token (STS).
    pub s3_session_token: Option<String>,
    /// That session token has expired.
    pub s3_token_expired: bool,
    /// The S3 keys may write but not list: a name that is not there
    /// answers `403`, as S3 does without `s3:ListBucket`.
    pub s3_deny_list: bool,
    /// The bucket lives in this region; a request signed for another is
    /// refused with `AuthorizationHeaderMalformed`, as S3 does.
    pub s3_bucket_region: Option<String>,
    /// Grants given back (Google's revoke, Dropbox's token/revoke), by provider.
    pub revocations: Vec<&'static str>,
    /// The account's name as each provider's API gives it (Google's
    /// `about`, Graph's drive owner, Dropbox's current account).
    pub account_email: String,
    /// Telegram: the bot was removed from the chat.
    pub tg_bot_left: bool,
    /// The fakes in `testing_more`.
    pub ext: more::Ext,
}

pub struct FakeCloud {
    pub state: Mutex<State>,
}

impl Default for FakeCloud {
    fn default() -> Self {
        Self::new()
    }
}

fn resp(status: u16, body: impl Into<Bytes>) -> CloudResponse {
    CloudResponse { status, headers: BTreeMap::new(), body: body.into() }
}

fn json(status: u16, v: serde_json::Value) -> CloudResponse {
    let mut r = resp(status, serde_json::to_vec(&v).unwrap());
    r.headers.insert("content-type".into(), "application/json".into());
    r
}

fn with(mut r: CloudResponse, k: &str, v: &str) -> CloudResponse {
    r.headers.insert(k.to_ascii_lowercase(), v.to_string());
    r
}

fn header<'a>(req: &'a CloudRequest, name: &str) -> Option<&'a str> {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// `bytes a-b/total` → (a, b, total); `bytes */total` → (None, total).
fn content_range(v: &str) -> (Option<(u64, u64)>, u64) {
    let v = v.trim_start_matches("bytes ");
    let (range, total) = v.split_once('/').unwrap_or((v, "0"));
    let total = total.parse().unwrap_or(0);
    let r = range.split_once('-').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
    (r, total)
}

fn query(url: &str) -> HashMap<String, String> {
    url.split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .split('&')
        .filter_map(|p| p.split_once('=').map(|(k, v)| (k.to_string(), urlencoding::decode(v).map(|c| c.into_owned()).unwrap_or_default())))
        .collect()
}

fn path_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.split('?').next().unwrap_or("");
    rest.find('/').map_or("/".into(), |i| rest[i..].to_string())
}

fn quick_xor(b: &[u8]) -> String {
    let mut h = crate::hash::QuickXor::new();
    h.update(b);
    h.finish()
}

fn dropbox_hash(b: &[u8]) -> String {
    let mut h = crate::hash::DropboxHash::new();
    h.update(b);
    h.finish()
}

impl FakeCloud {
    pub fn new() -> Self {
        Self { state: Mutex::new(State { access_token: "at-1".into(), refresh_token: "rt-1".into(), account_email: "ana@example.org".into(), ..Default::default() }) }
    }

    /// The OAuth credentials the fakes accept now.
    pub fn oauth(&self) -> crate::Credentials {
        let s = self.state.lock().unwrap();
        crate::Credentials::OAuth { access_token: s.access_token.clone(), refresh_token: Some(s.refresh_token.clone()), expires_unix: 0, client: crate::OAuthClient { client_id: CLIENT_ID.into(), client_secret: None } }
    }

    /// The access token stops working; the refresh token still does.
    pub fn expire_access(&self) {
        let mut s = self.state.lock().unwrap();
        s.next_id += 1;
        s.access_token = format!("at-{}", s.next_id + 1000);
    }

    pub fn fault(&self, url_has: &str, status: u16, body: &str) {
        self.state.lock().unwrap().faults.push_back(Fault { url_has: url_has.into(), status, body: body.into(), headers: Vec::new() });
    }

    pub fn fault_with(&self, f: Fault) {
        self.state.lock().unwrap().faults.push_back(f);
    }

    /// Every upload session in progress is forgotten, as a provider does
    /// when a session expires (or an S3 lifecycle rule aborts a multipart
    /// upload). Finished files stay.
    pub fn forget_sessions(&self) {
        self.state.lock().unwrap().sessions.clear();
    }

    pub fn files(&self) -> Vec<Stored> {
        self.state.lock().unwrap().files.clone()
    }

    pub fn received(&self, provider: &'static str) -> u64 {
        self.state.lock().unwrap().received.get(provider).copied().unwrap_or(0)
    }

    fn id(&self, s: &mut State, prefix: &str) -> String {
        s.next_id += 1;
        format!("{prefix}{}", s.next_id)
    }

    fn authorized(s: &State, req: &CloudRequest) -> bool {
        header(req, "authorization").is_some_and(|a| a == format!("Bearer {}", s.access_token))
    }

    fn store(&self, s: &mut State, provider: &'static str, path: &str, name: &str, bytes: Vec<u8>) -> (String, Vec<u8>) {
        let id = self.id(s, "f");
        s.files.push(Stored { provider, path: path.to_string(), name: name.to_string(), bytes: bytes.clone() });
        (id, bytes)
    }

    /// What a provider reports about a file: its size and bytes for the
    /// checksum, lied about when the test asks.
    fn reported(s: &mut State, bytes: &[u8]) -> (u64, Vec<u8>) {
        let size = bytes.len() as u64 + u64::from(std::mem::take(&mut s.lie_size));
        let mut hashed = bytes.to_vec();
        if std::mem::take(&mut s.lie_hash) {
            hashed.push(0);
        }
        (size, hashed)
    }

    fn answer(&self, req: CloudRequest) -> Result<CloudResponse, TransportError> {
        let mut s = self.state.lock().unwrap();
        s.requests += 1;
        let signed = header(&req, "authorization").is_some();
        s.ext.log.push((req.method, req.url.clone(), signed));
        if s.offline_after.is_some_and(|n| s.requests > n) {
            return Err(TransportError::Network("connection reset".into()));
        }
        if let Some(i) = s.faults.iter().position(|f| req.url.contains(&f.url_has)) {
            let f = s.faults.remove(i).unwrap();
            let mut r = resp(f.status, f.body.clone());
            for (k, v) in f.headers {
                r = with(r, &k, &v);
            }
            return Ok(r);
        }
        let host = req.url.split_once("://").map_or("", |(_, r)| r.split('/').next().unwrap_or(""));
        if let Some((status, to)) = s.ext.redirects.get(&format!("{host}{}", path_of(&req.url))).cloned() {
            return Ok(with(resp(status, ""), "Location", &to));
        }
        if let Some(r) = self.more(&mut s, &req, host) {
            return Ok(r);
        }
        let provider: &'static str = match host {
            "oauth.fake" => return Ok(self.oauth_answer(&mut s, &req)),
            "drive.fake" => "google_drive",
            "graph.fake" | "upload.graph.fake" => "one_drive",
            "dbapi.fake" | "dbcontent.fake" => "dropbox",
            // `s3.fake` is any S3-compatible server; `s3.fake.amazonaws.com`
            // is taken for Amazon S3, whose uploads are content-checked (SEC-12).
            "s3.fake" | "s3.fake.amazonaws.com" => "s3",
            "tg.fake" => "telegram",
            _ => return Err(TransportError::Refused("no such fake host".into())),
        };
        *s.received.entry(provider).or_insert(0) += req.body.len() as u64;
        Ok(match provider {
            "google_drive" => self.drive(&mut s, &req),
            "one_drive" => self.graph(&mut s, &req, host),
            "dropbox" => self.dropbox(&mut s, &req),
            "s3" => self.s3(&mut s, &req),
            _ => self.telegram(&mut s, &req),
        })
    }

    fn oauth_answer(&self, s: &mut State, req: &CloudRequest) -> CloudResponse {
        let form = query(&format!("?{}", String::from_utf8_lossy(&req.body)));
        if req.url.ends_with("/revoke") {
            if form.get("token").is_some_and(|t| *t == s.refresh_token || *t == s.access_token) {
                s.revoked = true;
                s.revocations.push("google_drive");
                return resp(200, "");
            }
            return json(400, serde_json::json!({ "error": "invalid_token" }));
        }
        if req.url.ends_with("/device") {
            return json(200, serde_json::json!({ "device_code": "dev-secret", "user_code": "WDJB-MJHT", "verification_url": "https://example.test/device", "expires_in": 900, "interval": 1 }));
        }
        let grant = form.get("grant_type").map(String::as_str).unwrap_or("");
        let issue = |s: &mut State| {
            s.next_id += 1;
            s.access_token = format!("at-{}", s.next_id + 1000);
            json(200, serde_json::json!({ "access_token": s.access_token, "refresh_token": s.refresh_token, "expires_in": 3600 }))
        };
        match grant {
            "refresh_token" if !s.revoked && form.get("refresh_token") == Some(&s.refresh_token) => issue(s),
            "refresh_token" => json(400, serde_json::json!({ "error": "invalid_grant" })),
            "urn:ietf:params:oauth:grant-type:device_code" => {
                if s.device_pending_polls > 0 {
                    s.device_pending_polls -= 1;
                    json(400, serde_json::json!({ "error": "authorization_pending" }))
                } else {
                    issue(s)
                }
            }
            "authorization_code" if form.get("code").map(String::as_str) == Some("good-code") && form.get("code_verifier").is_some_and(|v| v.len() >= 43) => issue(s),
            _ => json(400, serde_json::json!({ "error": "invalid_grant" })),
        }
    }

    // ── Google Drive ──────────────────────────────────────────────────────

    fn drive(&self, s: &mut State, req: &CloudRequest) -> CloudResponse {
        let path = path_of(&req.url);
        let q = query(&req.url);
        if path == "/drive/v3/about" && req.method == Method::Get {
            if !Self::authorized(s, req) {
                return resp(401, "");
            }
            return json(200, serde_json::json!({ "user": { "emailAddress": s.account_email, "displayName": "Ana" } }));
        }
        if path == "/drive/v3/files" && req.method == Method::Get {
            if !Self::authorized(s, req) {
                return resp(401, "");
            }
            let want = q.get("q").cloned().unwrap_or_default();
            if want.contains(" in parents") {
                // A file of a name in a folder (drive.file: only files the
                // app made, which is every file this fake holds).
                let files: Vec<serde_json::Value> = s
                    .files
                    .iter()
                    .filter(|f| f.provider == "google_drive" && want.contains(&format!("name = '{}'", f.name)) && want.contains(&format!("'{}' in parents", f.path)))
                    .map(|f| serde_json::json!({ "id": "f", "name": f.name }))
                    .collect();
                return json(200, serde_json::json!({ "files": files }));
            }
            let files: Vec<serde_json::Value> = s.folders.iter().filter(|(_, n)| want.contains(&format!("name = '{n}'"))).map(|(id, n)| serde_json::json!({ "id": id, "name": n })).collect();
            return json(200, serde_json::json!({ "files": files }));
        }
        if path == "/drive/v3/files" && req.method == Method::Post {
            if !Self::authorized(s, req) {
                return resp(401, "");
            }
            let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let id = self.id(s, "folder");
            s.folders.push((id.clone(), v["name"].as_str().unwrap_or("").to_string()));
            return json(200, serde_json::json!({ "id": id }));
        }
        if path == "/upload/drive/v3/files" && q.get("uploadType").map(String::as_str) == Some("resumable") && !q.contains_key("upload_id") {
            if !Self::authorized(s, req) {
                return resp(401, "");
            }
            if s.full {
                return json(403, serde_json::json!({ "error": { "errors": [{ "reason": "storageQuotaExceeded" }] } }));
            }
            let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let total = header(req, "x-upload-content-length").and_then(|t| t.parse().ok()).unwrap_or(0);
            let sid = self.id(s, "drv");
            s.sessions.insert(sid.clone(), Session { path: v["parents"][0].as_str().unwrap_or("").into(), name: v["name"].as_str().unwrap_or("").into(), total, ..Default::default() });
            return with(resp(200, ""), "location", &format!("https://drive.fake/upload/drive/v3/files?uploadType=resumable&upload_id={sid}"));
        }
        if let Some(sid) = q.get("upload_id") {
            if let Some(file) = s.done.get(sid) {
                return json(200, file.clone());
            }
            let Some(sess) = s.sessions.get_mut(sid) else { return resp(404, "") };
            let (range, total) = content_range(header(req, "content-range").unwrap_or(""));
            if let Some((a, b)) = range {
                if a != sess.data.len() as u64 || b + 1 - a != req.body.len() as u64 || total != sess.total {
                    return resp(400, "bad range");
                }
                sess.data.extend_from_slice(&req.body);
            }
            if (sess.data.len() as u64) < sess.total {
                let r = resp(308, "");
                return if sess.data.is_empty() { r } else { with(r, "range", &format!("bytes=0-{}", sess.data.len() - 1)) };
            }
            let sess = s.sessions.remove(sid).unwrap();
            let (id, bytes) = self.store(s, "google_drive", &sess.path, &sess.name, sess.data);
            let (size, hashed) = Self::reported(s, &bytes);
            let file = serde_json::json!({ "id": id, "name": sess.name, "size": size.to_string(), "sha256Checksum": hex::encode(Sha256::digest(&hashed)) });
            s.done.insert(sid.clone(), file.clone());
            return json(200, file);
        }
        resp(404, "")
    }

    // ── OneDrive (Graph) ──────────────────────────────────────────────────

    fn graph(&self, s: &mut State, req: &CloudRequest, host: &str) -> CloudResponse {
        let path = path_of(&req.url);
        if host == "upload.graph.fake" {
            if header(req, "authorization").is_some() {
                s.leaks.push("a token was sent to a OneDrive upload URL".into());
            }
            let sid = path.trim_start_matches("/session/").to_string();
            let Some(sess) = s.sessions.get_mut(&sid) else { return resp(404, "") };
            if req.method == Method::Get {
                return json(200, serde_json::json!({ "nextExpectedRanges": [format!("{}-", sess.data.len())] }));
            }
            let (range, total) = content_range(header(req, "content-range").unwrap_or(""));
            let Some((a, b)) = range else { return resp(400, "") };
            if a != sess.data.len() as u64 {
                return json(416, serde_json::json!({ "error": { "code": "invalidRange" } }));
            }
            if b + 1 - a != req.body.len() as u64 || total != sess.total {
                return resp(400, "");
            }
            sess.data.extend_from_slice(&req.body);
            if (sess.data.len() as u64) < sess.total {
                return json(202, serde_json::json!({ "nextExpectedRanges": [format!("{}-", sess.data.len())] }));
            }
            let sess = s.sessions.remove(&sid).unwrap();
            return self.graph_item(s, &sess.path, &sess.name, sess.data);
        }
        if !Self::authorized(s, req) {
            return resp(401, "");
        }
        if path == "/v1.0/me/drive" && req.method == Method::Get {
            // A personal account's drive owner carries a display name, no email.
            return json(200, serde_json::json!({ "owner": { "user": { "displayName": "Ana Example", "id": "0123" } } }));
        }
        let rest = path.trim_start_matches("/v1.0/me/drive/root");
        if rest == "/children" || rest.ends_with(":/children") {
            let parent = rest.trim_start_matches(':').trim_end_matches(":/children").trim_end_matches("/children").trim_start_matches('/');
            let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let full = format!("{}{}", if parent.is_empty() { String::new() } else { format!("{}/", urlencoding::decode(parent).unwrap()) }, v["name"].as_str().unwrap_or(""));
            if s.folders.iter().any(|(_, n)| *n == full) {
                return json(409, serde_json::json!({ "error": { "code": "nameAlreadyExists" } }));
            }
            let id = self.id(s, "fld");
            s.folders.push((id.clone(), full));
            return json(201, serde_json::json!({ "id": id }));
        }
        if let Some(item) = rest.strip_prefix(":/").and_then(|r| r.strip_suffix(":/createUploadSession")) {
            if s.full {
                return json(507, serde_json::json!({ "error": { "code": "quotaLimitReached" } }));
            }
            let item = urlencoding::decode(item).unwrap().into_owned();
            let (folder, name) = item.rsplit_once('/').map_or((String::new(), item.clone()), |(f, n)| (f.to_string(), n.to_string()));
            if !folder.is_empty() && !s.folders.iter().any(|(_, n)| *n == folder) {
                return json(404, serde_json::json!({ "error": { "code": "itemNotFound" } }));
            }
            let total = 0;
            let sid = self.id(s, "ods");
            s.sessions.insert(sid.clone(), Session { path: folder, name, total, ..Default::default() });
            return json(200, serde_json::json!({ "uploadUrl": format!("https://upload.graph.fake/session/{sid}"), "expirationDateTime": "2099-01-01T00:00:00Z" }));
        }
        if let Some(item) = rest.strip_prefix(":/").and_then(|r| r.strip_suffix(":/content")) {
            let item = urlencoding::decode(item).unwrap().into_owned();
            let (folder, name) = item.rsplit_once('/').map_or((String::new(), item.clone()), |(f, n)| (f.to_string(), n.to_string()));
            return self.graph_item(s, &folder, &name, req.body.to_vec());
        }
        resp(404, "")
    }

    fn graph_item(&self, s: &mut State, folder: &str, name: &str, data: Vec<u8>) -> CloudResponse {
        let (id, bytes) = self.store(s, "one_drive", folder, name, data);
        let (size, hashed) = Self::reported(s, &bytes);
        json(201, serde_json::json!({ "id": id, "name": name, "size": size, "file": { "hashes": { "quickXorHash": quick_xor(&hashed) } } }))
    }

    // ── Dropbox ───────────────────────────────────────────────────────────

    fn dropbox(&self, s: &mut State, req: &CloudRequest) -> CloudResponse {
        if !Self::authorized(s, req) {
            return json(401, serde_json::json!({ "error": { ".tag": "expired_access_token" } }));
        }
        let arg: serde_json::Value = header(req, "dropbox-api-arg").and_then(|a| serde_json::from_str(a).ok()).unwrap_or_default();
        if !header(req, "dropbox-api-arg").unwrap_or("").is_ascii() {
            s.leaks.push("Dropbox-API-Arg was not ASCII".into());
        }
        let path = path_of(&req.url);
        match path.as_str() {
            "/2/users/get_current_account" => json(200, serde_json::json!({ "email": s.account_email, "name": { "display_name": "Ana" } })),
            "/2/files/get_metadata" => {
                // A folder is there once a file was put in it.
                let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let want = v.get("path").and_then(|p| p.as_str()).unwrap_or("").to_string();
                if s.files.iter().any(|f| f.provider == "dropbox" && f.path == want) {
                    json(200, serde_json::json!({ ".tag": "folder", "name": want.rsplit('/').next().unwrap_or(""), "path_display": want }))
                } else {
                    json(409, serde_json::json!({ "error_summary": "path/not_found/", "error": { ".tag": "path", "path": { ".tag": "not_found" } } }))
                }
            }
            "/2/auth/token/revoke" => {
                s.revoked = true;
                s.revocations.push("dropbox");
                json(200, serde_json::Value::Null)
            }
            "/2/files/upload_session/start" => {
                let sid = self.id(s, "dbs");
                s.sessions.insert(sid.clone(), Session { data: req.body.to_vec(), ..Default::default() });
                json(200, serde_json::json!({ "session_id": sid }))
            }
            "/2/files/upload_session/append_v2" => {
                let sid = arg["cursor"]["session_id"].as_str().unwrap_or("").to_string();
                let offset = arg["cursor"]["offset"].as_u64().unwrap_or(0);
                let Some(sess) = s.sessions.get_mut(&sid) else { return json(409, serde_json::json!({ "error": { ".tag": "not_found" } })) };
                if offset != sess.data.len() as u64 {
                    return json(409, serde_json::json!({ "error": { ".tag": "incorrect_offset", "correct_offset": sess.data.len() } }));
                }
                sess.data.extend_from_slice(&req.body);
                json(200, serde_json::Value::Null)
            }
            "/2/files/upload_session/finish" => {
                let sid = arg["cursor"]["session_id"].as_str().unwrap_or("").to_string();
                let Some(sess) = s.sessions.remove(&sid) else { return json(409, serde_json::json!({ "error": { ".tag": "lookup_failed", "lookup_failed": { ".tag": "not_found" } } })) };
                if s.full {
                    return json(409, serde_json::json!({ "error": { ".tag": "path", "path": { ".tag": "insufficient_space" } } }));
                }
                let full = arg["commit"]["path"].as_str().unwrap_or("/").to_string();
                let (folder, mut name) = full.rsplit_once('/').map_or((String::new(), full.clone()), |(f, n)| (f.to_string(), n.to_string()));
                let taken = |s: &State, n: &str| s.files.iter().any(|f| f.provider == "dropbox" && f.path == folder && f.name == n);
                if taken(s, &name) {
                    if arg["commit"]["autorename"].as_bool() != Some(true) {
                        return json(409, serde_json::json!({ "error": { ".tag": "path", "path": { ".tag": "conflict" } } }));
                    }
                    let mut n = 1;
                    while taken(s, &format!("{name} ({n})")) {
                        n += 1;
                    }
                    name = format!("{name} ({n})");
                }
                let (id, bytes) = self.store(s, "dropbox", &folder, &name, sess.data);
                let (size, hashed) = Self::reported(s, &bytes);
                json(200, serde_json::json!({ "id": format!("id:{id}"), "name": name, "size": size, "content_hash": dropbox_hash(&hashed), "path_display": format!("{folder}/{name}") }))
            }
            _ => resp(404, ""),
        }
    }

    // ── S3 ────────────────────────────────────────────────────────────────

    fn s3(&self, s: &mut State, req: &CloudRequest) -> CloudResponse {
        let err = |status: u16, code: &str| resp(status, format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code></Error>"));
        let auth = header(req, "authorization").unwrap_or("");
        if !auth.starts_with(&format!("AWS4-HMAC-SHA256 Credential={ACCESS_KEY}/")) {
            return err(403, "InvalidAccessKeyId");
        }
        if let Some(want) = s.s3_session_token.clone() {
            // Temporary keys are refused without their token, and the token
            // must be among the signed headers.
            match header(req, "x-amz-security-token") {
                None => return err(403, "InvalidAccessKeyId"),
                Some(_) if s.s3_token_expired => return err(400, "ExpiredToken"),
                Some(t) if t != want || !auth.contains("x-amz-security-token") => return err(403, "InvalidToken"),
                Some(_) => {}
            }
        }
        if let Some(region) = s.s3_bucket_region.clone() {
            if !auth.contains(&format!("/{region}/s3/aws4_request")) {
                // A HEAD answer has no body: the region is only in a header.
                let body = if req.method == Method::Head { String::new() } else { format!("<?xml version=\"1.0\"?><Error><Code>AuthorizationHeaderMalformed</Code><Region>{region}</Region></Error>") };
                return with(resp(400, body), "x-amz-bucket-region", &region);
            }
        }
        // The service checks each payload against its signed hash.
        let claimed = header(req, "x-amz-content-sha256").unwrap_or("");
        if claimed != hex::encode(Sha256::digest(&req.body)) {
            return err(400, "XAmzContentSHA256Mismatch");
        }
        let path = urlencoding::decode(&path_of(&req.url)).unwrap().into_owned();
        let (bucket, key) = path.trim_start_matches('/').split_once('/').map_or((path.clone(), String::new()), |(b, k)| (b.to_string(), k.to_string()));
        if bucket != "voltget-test" {
            return err(404, "NoSuchBucket");
        }
        let q = query(&req.url);
        match req.method {
            Method::Head => match s.files.iter().find(|f| f.provider == "s3" && f.path == key) {
                Some(f) => {
                    let size = f.bytes.len() as u64 + u64::from(std::mem::take(&mut s.lie_size));
                    with(resp(200, ""), "content-length", &size.to_string())
                }
                None if s.s3_deny_list => resp(403, ""),
                None => resp(404, ""),
            },
            Method::Get => match s.files.iter().find(|f| f.provider == "s3" && f.path == key) {
                Some(f) => resp(200, f.bytes.clone()),
                None if s.s3_deny_list => err(403, "AccessDenied"),
                None => err(404, "NoSuchKey"),
            },
            Method::Post if req.url.contains("?uploads") => {
                let id = self.id(s, "mpu+/=");
                s.sessions.insert(id.clone(), Session { path: key, ..Default::default() });
                resp(200, format!("<InitiateMultipartUploadResult><UploadId>{id}</UploadId></InitiateMultipartUploadResult>"))
            }
            Method::Put => {
                let Some(sess) = q.get("uploadId").and_then(|id| s.sessions.get_mut(id)) else { return err(404, "NoSuchUpload") };
                let n: u32 = q.get("partNumber").and_then(|n| n.parse().ok()).unwrap_or(0);
                sess.parts.insert(n, req.body.to_vec());
                with(resp(200, ""), "etag", &format!("\"{}\"", &hex::encode(Sha256::digest(&req.body))[..32]))
            }
            Method::Post => {
                let Some(id) = q.get("uploadId").cloned() else { return err(400, "InvalidRequest") };
                let Some(sess) = s.sessions.remove(&id) else { return err(404, "NoSuchUpload") };
                let listed = String::from_utf8_lossy(&req.body).matches("<Part>").count();
                if listed != sess.parts.len() {
                    return err(400, "InvalidPart");
                }
                let bytes: Vec<u8> = sess.parts.into_values().flatten().collect();
                self.store(s, "s3", &sess.path, sess.path.rsplit('/').next().unwrap_or(""), bytes);
                resp(200, "<CompleteMultipartUploadResult><ETag>\"x-2\"</ETag></CompleteMultipartUploadResult>")
            }
            Method::Delete => {
                let Some(id) = q.get("uploadId") else { return err(400, "InvalidRequest") };
                if s.sessions.remove(id).is_none() {
                    return err(404, "NoSuchUpload");
                }
                s.aborted += 1;
                resp(204, "")
            }
            _ => err(405, "MethodNotAllowed"),
        }
    }

    // ── Telegram ──────────────────────────────────────────────────────────

    fn telegram(&self, s: &mut State, req: &CloudRequest) -> CloudResponse {
        let path = path_of(&req.url);
        let Some(rest) = path.strip_prefix(&format!("/bot{BOT_TOKEN}/")) else {
            return json(401, serde_json::json!({ "ok": false, "error_code": 401, "description": "Unauthorized" }));
        };
        if rest == "getMe" {
            return json(200, serde_json::json!({ "ok": true, "result": { "id": 123456, "is_bot": true, "username": "voltget_test_bot" } }));
        }
        // The chat the fake knows: a channel where the bot is an administrator
        // that may post (or, with `tg_bot_left`, no longer a member).
        if rest == "getChat" || rest == "getChatMember" {
            let v: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let chat = v.get("chat_id").map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string())).unwrap_or_default();
            if chat != "-1001234567890" {
                return json(400, serde_json::json!({ "ok": false, "error_code": 400, "description": "Bad Request: chat not found" }));
            }
            if rest == "getChat" {
                return json(200, serde_json::json!({ "ok": true, "result": { "id": -1001234567890i64, "type": "channel", "title": "Exports" } }));
            }
            let status = if s.tg_bot_left { "left" } else { "administrator" };
            return json(200, serde_json::json!({ "ok": true, "result": { "status": status, "can_post_messages": true, "user": { "id": 123456 } } }));
        }
        if rest != "sendDocument" {
            return json(404, serde_json::json!({ "ok": false, "description": "Not Found: method not found" }));
        }
        let body = &req.body;
        let text = String::from_utf8_lossy(body);
        let chat = text.split("name=\"chat_id\"\r\n\r\n").nth(1).and_then(|r| r.split("\r\n").next()).unwrap_or("").to_string();
        if chat != "-1001234567890" {
            return json(400, serde_json::json!({ "ok": false, "error_code": 400, "description": "Bad Request: chat not found" }));
        }
        let name = text.split("filename=\"").nth(1).and_then(|r| r.split('"').next()).unwrap_or("").to_string();
        // The document's bytes: after its part's headers, up to the closing boundary.
        let start = text.find("Content-Type: application/octet-stream\r\n\r\n").map(|i| i + "Content-Type: application/octet-stream\r\n\r\n".len()).unwrap_or(0);
        let boundary = header(req, "content-type").and_then(|c| c.split("boundary=").nth(1)).unwrap_or("");
        let end_marker = format!("\r\n--{boundary}--");
        let end = (0..body.len().saturating_sub(end_marker.len()) + 1).rev().find(|i| body[*i..].starts_with(end_marker.as_bytes())).unwrap_or(body.len());
        let bytes = body[start..end].to_vec();
        if bytes.len() > 50 * 1000 * 1000 {
            return json(413, serde_json::json!({ "ok": false, "description": "Request Entity Too Large" }));
        }
        let (_, stored) = self.store(s, "telegram", &chat, &name, bytes);
        let size = stored.len() as u64 + u64::from(std::mem::take(&mut s.lie_size));
        json(200, serde_json::json!({ "ok": true, "result": { "message_id": 77, "chat": { "id": -1001234567890i64 }, "document": { "file_id": "BQAC", "file_unique_id": "AgAD", "file_name": name, "file_size": size } } }))
    }
}

impl CloudTransport for FakeCloud {
    fn send<'a>(&'a self, request: CloudRequest) -> Pin<Box<dyn Future<Output = Result<CloudResponse, TransportError>> + Send + 'a>> {
        // A request the test slows (`Ext::delay_on`) is answered after the
        // delay, as a slow link would, and a set abort flag stops it then.
        let delay = {
            let s = self.state.lock().unwrap();
            (!s.ext.delay_on.is_empty() && request.url.contains(&s.ext.delay_on) && request.method != Method::Propfind).then_some(s.ext.delay_ms)
        };
        if let Some(ms) = delay {
            return Box::pin(async move {
                {
                    let mut s = self.state.lock().unwrap();
                    s.ext.in_flight += 1;
                    s.ext.max_in_flight = s.ext.max_in_flight.max(s.ext.in_flight);
                }
                if let Some(sent) = &request.sent {
                    sent.store(request.body_len() / 2, std::sync::atomic::Ordering::Relaxed);
                }
                let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
                let mut aborted = false;
                while std::time::Instant::now() < until {
                    if request.abort.as_ref().is_some_and(|a| a.load(std::sync::atomic::Ordering::Relaxed)) {
                        aborted = true;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                self.state.lock().unwrap().ext.in_flight -= 1;
                if aborted {
                    return Err(TransportError::Cancelled);
                }
                if let Some(sent) = &request.sent {
                    sent.store(0, std::sync::atomic::Ordering::Relaxed);
                }
                self.send_now(request)
            });
        }
        let answer = self.send_now(request);
        Box::pin(async move { answer })
    }
}

impl FakeCloud {
    fn send_now(&self, mut request: CloudRequest) -> Result<CloudResponse, TransportError> {
        // A part named in a file is what the body would have carried.
        if let Some(part) = request.file.take() {
            use std::io::{Read, Seek};
            let mut body = vec![0; part.len as usize];
            let read = std::fs::File::open(&part.path).and_then(|mut f| {
                f.seek(std::io::SeekFrom::Start(part.offset))?;
                f.read_exact(&mut body)
            });
            if read.is_err() {
                return Err(TransportError::Refused("the part asked for could not be read".into()));
            }
            // A form's framing around the file, as the transport sends it.
            let mut framed = part.prefix.to_vec();
            framed.extend_from_slice(&body);
            framed.extend_from_slice(&part.suffix);
            request.body = framed.into();
        }
        // The size a OneDrive session will carry is told by its first
        // fragment's Content-Range; teach the fake before answering.
        if request.url.starts_with("https://upload.graph.fake/session/") {
            if let Some((_, total)) = header(&request, "content-range").map(content_range) {
                let sid = path_of(&request.url).trim_start_matches("/session/").to_string();
                if let Some(sess) = self.state.lock().unwrap().sessions.get_mut(&sid) {
                    if sess.total == 0 {
                        sess.total = total;
                    }
                }
            }
        }
        let limit = request.answer_limit.unwrap_or(4 * 1024 * 1024);
        let answer = self.answer(request)?;
        // As the Core's transport: an answer past its bound is not read.
        if answer.body.len() as u64 > limit {
            return Err(TransportError::AnswerTooLarge);
        }
        Ok(answer)
    }
}

/// Base64 helper for tests that build Basic-style values.
pub fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s)
}
