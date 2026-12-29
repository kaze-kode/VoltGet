// SPDX-License-Identifier: AGPL-3.0-only
//! Fake Nextcloud, generic WebDAV, MediaFire, Box and pCloud servers, and a
//! fake token service, for the same `FakeCloud` transport. Each answers the
//! subset of its documented API VoltGet uses, as the real one documents it
//! (statuses, error codes, sessions, signatures), with faults to inject.
//! A faithful model, not the provider: nothing here counts as real-provider
//! validation.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use md5::{Digest as _, Md5};
use sha2::Sha256;

use super::{header, json, path_of, query, resp, with, FakeCloud, State};
use crate::http::{CloudRequest, CloudResponse, Method};
use crate::Credentials;

pub const NC_SERVER: &str = "https://nc.fake";
pub const NC_LOGIN: &str = "ana@example.org";
pub const NC_USER_ID: &str = "ana";
pub const NC_APP_PASSWORD: &str = "app-pass-1";
pub const DAV_ENDPOINT: &str = "https://dav.fake/dav";
pub const DAV_USER: &str = "ana";
pub const DAV_PASSWORD: &str = "dav-pass";
pub const MF_BASE: &str = "https://mf.fake/api/1.5";
pub const MF_APP: &str = "mf-app";
pub const MF_EMAIL: &str = "ana@example.org";
pub const MF_PASSWORD: &str = "mf-password";
pub const PC_TOKEN: &str = "pc-token";

/// The extra fakes' state.
#[derive(Debug)]
pub struct Ext {
    /// WebDAV files and folders by `host + decoded path` (folders end in `/`).
    pub dav_files: BTreeMap<String, Vec<u8>>,
    pub dav_dirs: BTreeSet<String>,
    /// Folders (as `dav_dirs` keys) this account may only read.
    pub dav_read_only: BTreeSet<String>,
    /// The generic server reports no privileges (RFC 3744 not supported).
    pub dav_no_privileges: bool,
    /// The generic server has no MOVE.
    pub dav_no_move: bool,
    /// The WebDAV/Nextcloud passwords no longer work (revoked, changed).
    pub dav_revoked: bool,
    /// Nextcloud chunked uploads: dir → (Destination, chunks by number).
    pub nc_uploads: BTreeMap<String, (String, BTreeMap<u64, Vec<u8>>)>,
    /// Login Flow polls answered "pending" before the user is signed in.
    pub nc_login_pending: u32,
    pub nc_login_done: bool,
    /// The Login Flow names a poll endpoint at another origin.
    pub nc_login_foreign: bool,
    /// The Login Flow names this sign-in page instead of its own.
    pub nc_login_page: Option<String>,
    /// The storage is full (507 for chunks and PUTs).
    pub dav_full: bool,
    /// Items (as `dav_files` / `dav_dirs` keys) the server holds a lock on:
    /// MOVE and DELETE answer `423`; a folder holding one answers a DELETE
    /// with `207`, removing the rest.
    pub dav_locked: BTreeSet<String>,
    /// Checksums a client recorded, by file key (`oc:checksums`).
    pub dav_checksums: BTreeMap<String, String>,
    /// A hostile server: listings also name entries outside the folder.
    pub dav_hostile: bool,
    /// The fake's clock for `getlastmodified`, by key (Unix seconds).
    pub dav_modified: BTreeMap<String, u64>,
    /// Requests whose URL contains this are answered after `delay_ms`
    /// (not PROPFINDs), and counted while in flight.
    pub delay_on: String,
    pub delay_ms: u64,
    pub in_flight: u32,
    pub max_in_flight: u32,
    /// SEARCH requests answered.
    pub searches: u32,
    /// MediaFire: the server's session and its signing key.
    pub mf_token: String,
    pub mf_key: u64,
    pub mf_time: String,
    /// Turn the key every this many signed calls (0: never).
    pub mf_rotate_every: u32,
    pub mf_calls: u32,
    pub mf_unit: u64,
    /// Folders: key → (parent key, name). Root is `None`.
    pub mf_folders: BTreeMap<String, (Option<String>, String)>,
    /// Files: quickkey → (folder key, name, bytes).
    pub mf_files: BTreeMap<String, (Option<String>, String, Vec<u8>)>,
    /// Units received, by `hash`: (size, unit size, units).
    pub mf_units: HashMap<String, MfUnits>,
    /// Finished uploads: poll key → quickkey; and polls to answer "busy" first.
    pub mf_polls: HashMap<String, String>,
    pub mf_poll_busy: u32,
    pub mf_full: bool,
    /// Box: folders id → (parent, name), files id → (parent, name, bytes).
    pub box_folders: BTreeMap<String, (String, String)>,
    pub box_files: BTreeMap<String, (String, String, Vec<u8>)>,
    pub box_read_only: BTreeSet<String>,
    pub box_part: u64,
    pub box_sessions: HashMap<String, BoxSession>,
    pub box_commit_busy: u32,
    pub box_full: bool,
    /// pCloud: the account's region (0: United States, 1: Europe), whether
    /// the token service names it, folders id → (parent, name), files.
    pub pc_region: usize,
    pub pc_name_region: bool,
    pub pc_token: String,
    pub pc_folders: BTreeMap<u64, (u64, String)>,
    pub pc_files: BTreeMap<u64, (u64, String, Vec<u8>)>,
    pub pc_full: bool,
    pub next: u64,
    /// Answers that send VoltGet elsewhere, by `host + path` (no query):
    /// the status and the `Location`, for any method.
    pub redirects: BTreeMap<String, (u16, String)>,
    /// Every request any fake host was sent: its method, its URL, and
    /// whether it carried an `Authorization` header.
    pub log: Vec<(Method, String, bool)>,
}

/// A MediaFire upload's units: the file's size, the unit size, the units.
pub type MfUnits = (u64, u64, BTreeMap<u64, Vec<u8>>);

#[derive(Debug, Clone, Default)]
pub struct BoxSession {
    pub parent: String,
    pub name: String,
    pub total: u64,
    pub part_size: u64,
    pub parts: BTreeMap<u64, (String, Vec<u8>)>,
}

impl Default for Ext {
    fn default() -> Self {
        let mut dav_dirs = BTreeSet::new();
        dav_dirs.insert(format!("nc.fake/remote.php/dav/files/{NC_USER_ID}/"));
        dav_dirs.insert("dav.fake/dav/".to_string());
        Self {
            dav_files: BTreeMap::new(),
            dav_dirs,
            dav_read_only: BTreeSet::new(),
            dav_no_privileges: false,
            dav_no_move: false,
            dav_revoked: false,
            nc_uploads: BTreeMap::new(),
            nc_login_pending: 0,
            nc_login_done: false,
            nc_login_foreign: false,
            nc_login_page: None,
            dav_full: false,
            dav_locked: BTreeSet::new(),
            dav_checksums: BTreeMap::new(),
            dav_hostile: false,
            dav_modified: BTreeMap::new(),
            delay_on: String::new(),
            delay_ms: 0,
            in_flight: 0,
            max_in_flight: 0,
            searches: 0,
            mf_token: "mf-session".into(),
            mf_key: 9_316_931,
            mf_time: "1359061000.8125".into(),
            mf_rotate_every: 2,
            mf_calls: 0,
            mf_unit: 64 * 1024,
            mf_folders: BTreeMap::new(),
            mf_files: BTreeMap::new(),
            mf_units: HashMap::new(),
            mf_polls: HashMap::new(),
            mf_poll_busy: 1,
            mf_full: false,
            box_folders: BTreeMap::new(),
            box_files: BTreeMap::new(),
            box_read_only: BTreeSet::new(),
            box_part: 8 * 1024 * 1024,
            box_sessions: HashMap::new(),
            box_commit_busy: 1,
            box_full: false,
            pc_region: 1,
            pc_name_region: true,
            pc_token: PC_TOKEN.into(),
            pc_folders: BTreeMap::new(),
            pc_files: BTreeMap::new(),
            pc_full: false,
            next: 100,
            redirects: BTreeMap::new(),
            log: Vec::new(),
        }
    }
}

fn sha256_hex(b: &[u8]) -> String {
    hex::encode(<Sha256 as sha2::Digest>::digest(b))
}

fn basic(user: &str, pass: &str) -> String {
    format!("Basic {}", super::b64(&format!("{user}:{pass}")))
}

/// An IMF-fixdate for Unix seconds (the inverse of `http::http_date`).
fn http_date_of(t: u64) -> String {
    let days = (t / 86_400) as i64;
    let (h, m, sec) = ((t % 86_400) / 3600, (t % 3600) / 60, t % 60);
    // Civil from days (H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    let wd = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(days.rem_euclid(7)) as usize];
    let mn = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][(mo - 1) as usize];
    format!("{wd}, {d:02} {mn} {y} {h:02}:{m:02}:{sec:02} GMT")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The file part of a `multipart/form-data` body, and its text fields.
fn multipart(req: &CloudRequest) -> (BTreeMap<String, String>, Vec<u8>, String) {
    let body = &req.body;
    let boundary = header(req, "content-type").and_then(|c| c.split("boundary=").nth(1)).unwrap_or("").to_string();
    let text = String::from_utf8_lossy(body).into_owned();
    let mut fields = BTreeMap::new();
    for part in text.split(&format!("--{boundary}\r\n")).skip(1) {
        if let Some(rest) = part.strip_prefix("Content-Disposition: form-data; name=\"") {
            let name = rest.split('"').next().unwrap_or("").to_string();
            if name != "file" {
                let value = rest.split("\r\n\r\n").nth(1).and_then(|v| v.strip_suffix("\r\n")).unwrap_or("").to_string();
                fields.insert(name, value);
            }
        }
    }
    let file_name = text.split("filename=\"").nth(1).and_then(|r| r.split('"').next()).unwrap_or("").to_string();
    let marker = "Content-Type: application/octet-stream\r\n\r\n";
    let start = text.find(marker).map(|i| i + marker.len()).unwrap_or(0);
    // Byte offsets: the text above is lossy only past the headers.
    let start = body.windows(marker.len()).position(|w| w == marker.as_bytes()).map(|i| i + marker.len()).unwrap_or(start);
    let end_marker = format!("\r\n--{boundary}--");
    let end = (0..body.len().saturating_sub(end_marker.len()) + 1).rev().find(|i| body[*i..].starts_with(end_marker.as_bytes())).unwrap_or(body.len());
    (fields, body[start.min(end)..end].to_vec(), file_name)
}

impl FakeCloud {
    /// The Nextcloud account's app password, as Login Flow v2 would give it.
    pub fn nextcloud_creds(&self) -> Credentials {
        Credentials::WebDav { username: NC_LOGIN.into(), password: NC_APP_PASSWORD.into(), user_id: None, issued: true }
    }

    pub fn webdav_creds(&self) -> Credentials {
        Credentials::WebDav { username: DAV_USER.into(), password: DAV_PASSWORD.into(), user_id: None, issued: false }
    }

    /// The MediaFire session as it stands now (its key turned as far as the
    /// server has turned it).
    pub fn mediafire_creds(&self) -> Credentials {
        let s = self.state.lock().unwrap();
        Credentials::MediaFire { session_token: s.ext.mf_token.clone(), secret_key: s.ext.mf_key, time: s.ext.mf_time.clone() }
    }

    pub fn pcloud_creds(&self) -> Credentials {
        let s = self.state.lock().unwrap();
        let host = if s.ext.pc_region == 0 { "https://pcus.fake" } else { "https://pceu.fake" };
        Credentials::PCloud { access_token: s.ext.pc_token.clone(), api_host: host.into() }
    }

    /// A WebDAV file the fakes hold, by host and decoded path.
    pub fn dav_file(&self, key: &str) -> Option<Vec<u8>> {
        self.state.lock().unwrap().ext.dav_files.get(key).cloned()
    }

    pub fn with_ext<R>(&self, f: impl FnOnce(&mut Ext) -> R) -> R {
        f(&mut self.state.lock().unwrap().ext)
    }

    pub(super) fn more(&self, s: &mut State, req: &CloudRequest, host: &str) -> Option<CloudResponse> {
        Some(match host {
            "nc.fake" => self.nextcloud(s, req),
            "dav.fake" => self.dav(s, req, "dav.fake", basic(DAV_USER, DAV_PASSWORD)),
            "mf.fake" => self.mediafire(s, req),
            "boxapi.fake" | "boxup.fake" => self.box_api(s, req),
            "pcus.fake" => self.pcloud(s, req, 0),
            "pceu.fake" => self.pcloud(s, req, 1),
            "tokens.fake" => self.tokens(s, req),
            _ => return None,
        })
    }

    // ── Nextcloud and WebDAV ──────────────────────────────────────────────

    fn nextcloud(&self, s: &mut State, req: &CloudRequest) -> CloudResponse {
        let path = path_of(&req.url);
        if path == "/index.php/login/v2" && req.method == Method::Post {
            let endpoint = if s.ext.nc_login_foreign { "https://evil.fake/login/v2/poll" } else { "https://nc.fake/login/v2/poll" };
            let login = s.ext.nc_login_page.clone().unwrap_or_else(|| "https://nc.fake/login/v2/flow/abc".into());
            return json(200, serde_json::json!({ "poll": { "token": "poll-secret", "endpoint": endpoint }, "login": login }));
        }
        if path == "/login/v2/poll" {
            let form = query(&format!("?{}", String::from_utf8_lossy(&req.body)));
            if form.get("token").map(String::as_str) != Some("poll-secret") || s.ext.nc_login_done {
                return resp(404, "");
            }
            if s.ext.nc_login_pending > 0 {
                s.ext.nc_login_pending -= 1;
                return resp(404, "");
            }
            s.ext.nc_login_done = true;
            return json(200, serde_json::json!({ "server": "https://nc.fake", "loginName": NC_LOGIN, "appPassword": NC_APP_PASSWORD }));
        }
        // Its public status, as Nextcloud answers it to anyone.
        if path == "/status.php" && req.method == Method::Get {
            return json(200, serde_json::json!({ "installed": true, "maintenance": false, "needsDbUpgrade": false, "version": "30.0.2.2", "versionstring": "30.0.2", "edition": "", "productname": "Nextcloud", "extendedSupport": false }));
        }
        // Its front controller sends a browser to the sign-in page.
        if path == "/" || path == "/index.php" || path.starts_with("/index.php/apps/") {
            return with(resp(302, ""), "Location", "https://nc.fake/login");
        }
        let authed = !s.ext.dav_revoked && header(req, "authorization") == Some(basic(NC_LOGIN, NC_APP_PASSWORD).as_str());
        if path.starts_with("/ocs/") {
            if header(req, "ocs-apirequest") != Some("true") {
                return resp(400, "");
            }
            if !authed {
                return json(401, serde_json::json!({ "ocs": { "meta": { "status": "failure", "statuscode": 401 } } }));
            }
            if path == "/ocs/v2.php/core/apppassword" && req.method == Method::Delete {
                s.ext.dav_revoked = true;
                s.revocations.push("nextcloud");
                return json(200, serde_json::json!({ "ocs": { "meta": { "status": "ok", "statuscode": 200 }, "data": [] } }));
            }
            if path == "/ocs/v1.php/cloud/capabilities" {
                return json(200, serde_json::json!({ "ocs": { "meta": { "status": "ok", "statuscode": 100 }, "data": { "capabilities": { "files": { "undelete": true, "bigfilechunking": true } } } } }));
            }
            if path == "/ocs/v2.php/cloud/user" {
                let used: u64 = s.ext.dav_files.iter().filter(|(k, _)| k.starts_with("nc.fake")).map(|(_, v)| v.len() as u64).sum();
                return json(200, serde_json::json!({ "ocs": { "meta": { "status": "ok", "statuscode": 200 }, "data": { "id": NC_USER_ID, "display-name": "Ana", "email": NC_LOGIN, "quota": { "used": used, "total": 10_737_418_240u64 } } } }));
            }
            return resp(404, "");
        }
        if !path.starts_with("/remote.php/dav/") {
            return resp(404, "");
        }
        if req.method == Method::Search && path == "/remote.php/dav/" {
            return if authed { self.nc_search(s, req) } else { resp(401, "") };
        }
        self.dav(s, req, "nc.fake", basic(NC_LOGIN, NC_APP_PASSWORD))
    }

    /// Nextcloud's `SEARCH` (basicsearch): names containing the literal,
    /// below the scope.
    fn nc_search(&self, s: &mut State, req: &CloudRequest) -> CloudResponse {
        s.ext.searches += 1;
        let body = String::from_utf8_lossy(&req.body).into_owned();
        let between = |a: &str, b: &str| body.split(a).nth(1).and_then(|r| r.split(b).next()).unwrap_or("").to_string();
        let scope = urlencoding::decode(&between("<d:href>", "</d:href>")).map(|c| c.into_owned()).unwrap_or_default();
        let literal = between("<d:literal>", "</d:literal>").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">");
        let needle = literal.trim_matches('%').to_lowercase();
        let Some(rest) = scope.strip_prefix("/files/") else { return resp(400, "") };
        let base = format!("nc.fake/remote.php/dav/files/{}/", rest.trim_end_matches('/'));
        let mut hits: Vec<(String, Option<u64>)> = Vec::new();
        for d in s.ext.dav_dirs.iter().filter(|d| d.starts_with(&base) && **d != base) {
            let name = d.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            if name.to_lowercase().contains(&needle) {
                hits.push((d.clone(), None));
            }
        }
        for (f, b) in s.ext.dav_files.iter().filter(|(f, _)| f.starts_with(&base)) {
            let name = f.rsplit('/').next().unwrap_or("");
            if name.to_lowercase().contains(&needle) {
                hits.push((f.clone(), Some(b.len() as u64)));
            }
        }
        let mut xml = String::from(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">"#);
        for (k, size) in hits {
            let href = urlencoding::encode(&k["nc.fake".len()..]).replace("%2F", "/");
            let prop = match size {
                None => "<d:resourcetype><d:collection/></d:resourcetype><oc:permissions>RGDNVCK</oc:permissions>".to_string(),
                Some(n) => format!("<d:resourcetype/><d:getcontentlength>{n}</d:getcontentlength><oc:permissions>RGDNVW</oc:permissions>"),
            };
            xml.push_str(&format!("<d:response><d:href>{}</d:href><d:propstat><d:prop>{prop}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>", xml_escape(&href)));
        }
        xml.push_str("</d:multistatus>");
        resp(207, xml)
    }

    fn dav(&self, s: &mut State, req: &CloudRequest, host: &str, want: String) -> CloudResponse {
        let raw = path_of(&req.url);
        let path = urlencoding::decode(&raw).map(|c| c.into_owned()).unwrap_or(raw.clone());
        let key = format!("{host}{path}");
        if req.method == Method::Options {
            return with(with(resp(200, ""), "DAV", "1, 2, 3"), "Allow", "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, MKCOL, MOVE");
        }
        if s.ext.dav_revoked || header(req, "authorization") != Some(want.as_str()) {
            return with(resp(401, ""), "WWW-Authenticate", "Basic realm=\"fake\"");
        }
        let is_dir = |s: &State, k: &str| s.ext.dav_dirs.contains(&format!("{}/", k.trim_end_matches('/')));
        let parent_of = |k: &str| {
            let k = k.trim_end_matches('/');
            format!("{}/", &k[..k.rfind('/').unwrap_or(0)])
        };
        let read_only = |s: &State, dir: &str| s.ext.dav_read_only.contains(dir);
        let upload_dir = path.starts_with("/remote.php/dav/uploads/");
        match req.method {
            Method::Propfind => {
                let depth = header(req, "depth").unwrap_or("0");
                let mut entries = Vec::new();
                if is_dir(s, &key) {
                    let dir = format!("{}/", key.trim_end_matches('/'));
                    entries.push((dir.clone(), None));
                    if depth == "1" {
                        for d in s.ext.dav_dirs.iter().filter(|d| **d != dir && d.starts_with(&dir) && !d[dir.len()..].trim_end_matches('/').contains('/')) {
                            entries.push((d.clone(), None));
                        }
                        for (f, b) in s.ext.dav_files.iter().filter(|(f, _)| f.starts_with(&dir) && !f[dir.len()..].contains('/')) {
                            entries.push((f.clone(), Some(b.len() as u64)));
                        }
                    }
                } else if let Some(b) = s.ext.dav_files.get(&key) {
                    entries.push((key.clone(), Some(b.len() as u64)));
                } else if upload_dir {
                    let dir = key.trim_end_matches('/').to_string();
                    let Some((_, chunks)) = s.ext.nc_uploads.get(&dir) else { return resp(404, "") };
                    entries.push((format!("{dir}/"), None));
                    for (n, b) in chunks {
                        entries.push((format!("{dir}/{n:05}"), Some(b.len() as u64)));
                    }
                } else {
                    return resp(404, "");
                }
                let mut xml = String::from(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns">"#);
                let listed = entries.first().map(|(k, _)| k.clone()).unwrap_or_default();
                for (k, size) in entries {
                    let href = urlencoding::encode(&k[host.len()..]).replace("%2F", "/");
                    let mut prop = String::new();
                    let modified = s.ext.dav_modified.get(k.trim_end_matches('/')).copied().unwrap_or(1_791_800_000);
                    prop.push_str(&format!("<d:getlastmodified>{}</d:getlastmodified>", http_date_of(modified)));
                    match size {
                        None => {
                            prop.push_str("<d:resourcetype><d:collection/></d:resourcetype>");
                            let ro = read_only(s, &k);
                            if host == "nc.fake" {
                                prop.push_str(&format!("<oc:permissions>{}</oc:permissions>", if ro { "RGDNV" } else { "RGDNVCK" }));
                                let tree: u64 = s.ext.dav_files.iter().filter(|(f, _)| f.starts_with(&k)).map(|(_, b)| b.len() as u64).sum();
                                prop.push_str(&format!("<oc:size>{tree}</oc:size>"));
                            } else if !s.ext.dav_no_privileges {
                                prop.push_str(if ro { "<d:current-user-privilege-set><d:privilege><d:read/></d:privilege></d:current-user-privilege-set>" } else { "<d:current-user-privilege-set><d:privilege><d:read/></d:privilege><d:privilege><d:write/></d:privilege></d:current-user-privilege-set>" });
                            }
                            prop.push_str("<d:quota-available-bytes>10737418240</d:quota-available-bytes><d:quota-used-bytes>0</d:quota-used-bytes>");
                        }
                        Some(n) => {
                            let n = n + u64::from(std::mem::take(&mut s.lie_size));
                            prop.push_str(&format!("<d:resourcetype/><d:getcontentlength>{n}</d:getcontentlength><d:getetag>&quot;e{n}&quot;</d:getetag>"));
                            let kind = if k.ends_with(".txt") { "text/plain" } else { "application/octet-stream" };
                            prop.push_str(&format!("<d:getcontenttype>{kind}</d:getcontenttype>"));
                            let ro = read_only(s, &parent_of(&k));
                            if host == "nc.fake" {
                                prop.push_str(&format!("<oc:fileid>{}</oc:fileid>", k.len()));
                                if !upload_dir {
                                    prop.push_str(&format!("<oc:permissions>{}</oc:permissions>", if ro { "G" } else { "RGDNVW" }));
                                }
                                if let Some(c) = s.ext.dav_checksums.get(&k) {
                                    prop.push_str(&format!("<oc:checksums><oc:checksum>{c}</oc:checksum></oc:checksums>"));
                                }
                            } else if !s.ext.dav_no_privileges && !upload_dir {
                                prop.push_str(if ro { "<d:current-user-privilege-set><d:privilege><d:read/></d:privilege></d:current-user-privilege-set>" } else { "<d:current-user-privilege-set><d:privilege><d:read/></d:privilege><d:privilege><d:write/></d:privilege></d:current-user-privilege-set>" });
                            }
                        }
                    }
                    xml.push_str(&format!("<d:response><d:href>{}</d:href><d:propstat><d:prop>{prop}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat><d:propstat><d:prop><d:displayname/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response>", xml_escape(&href)));
                }
                if s.ext.dav_hostile && depth == "1" {
                    // Entries a hostile server adds: outside the folder, a
                    // climb out, an encoded slash, another host's path.
                    let dir_href = urlencoding::encode(&listed[host.len()..]).replace("%2F", "/");
                    for evil in [format!("{dir_href}../escaped.txt"), "/elsewhere/secret.txt".to_string(), format!("{dir_href}a%2Fb.txt"), format!("{dir_href}sub/deeper.txt"), format!("https://evil.fake{dir_href}x/y.txt")] {
                        xml.push_str(&format!("<d:response><d:href>{}</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>1</d:getcontentlength></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>", xml_escape(&evil)));
                    }
                }
                xml.push_str("</d:multistatus>");
                with(resp(207, xml), "Content-Type", "application/xml; charset=utf-8")
            }
            Method::Mkcol => {
                if upload_dir {
                    let Some(dest) = header(req, "destination") else { return resp(400, "") };
                    s.ext.nc_uploads.insert(key.trim_end_matches('/').to_string(), (dest.to_string(), BTreeMap::new()));
                    return resp(201, "");
                }
                let dir = format!("{}/", key.trim_end_matches('/'));
                if s.ext.dav_dirs.contains(&dir) || s.ext.dav_files.contains_key(key.trim_end_matches('/')) {
                    return resp(405, "");
                }
                let parent = parent_of(&dir);
                if !s.ext.dav_dirs.contains(&parent) {
                    return resp(409, "");
                }
                if read_only(s, &parent) {
                    return resp(403, "");
                }
                s.ext.dav_dirs.insert(dir);
                resp(201, "")
            }
            Method::Put => {
                if s.ext.dav_full {
                    return resp(507, "");
                }
                if upload_dir {
                    let (dir, n) = key.rsplit_once('/').unwrap_or((&key, ""));
                    let Some((dest, chunks)) = s.ext.nc_uploads.get_mut(dir) else { return resp(404, "") };
                    if header(req, "destination") != Some(dest.as_str()) {
                        return resp(400, "");
                    }
                    let Ok(n) = n.parse::<u64>() else { return resp(400, "") };
                    if !(1..=10_000).contains(&n) {
                        return resp(400, "");
                    }
                    chunks.insert(n, req.body.to_vec());
                    return resp(201, "");
                }
                let parent = parent_of(&key);
                if !s.ext.dav_dirs.contains(&parent) {
                    return resp(409, "");
                }
                if read_only(s, &parent) {
                    return resp(403, "");
                }
                s.ext.dav_files.insert(key, req.body.to_vec());
                resp(201, "")
            }
            Method::Move => {
                let Some(dest) = header(req, "destination") else { return resp(400, "") };
                if !dest.starts_with(&format!("https://{host}/")) {
                    return resp(502, "");
                }
                let dest_path = urlencoding::decode(&path_of(dest)).map(|c| c.into_owned()).unwrap_or_default();
                let dest_key = format!("{host}{dest_path}");
                let no_overwrite = header(req, "overwrite") == Some("F");
                let locked = |s: &State, k: &str| s.ext.dav_locked.iter().any(|l| l == k.trim_end_matches('/') || l.starts_with(&format!("{}/", k.trim_end_matches('/'))));
                if !upload_dir && locked(s, &key) {
                    return resp(423, "");
                }
                if is_dir(s, &key) && !upload_dir {
                    let from = format!("{}/", key.trim_end_matches('/'));
                    let to = format!("{}/", dest_key.trim_end_matches('/'));
                    if to == from || to.starts_with(&from) {
                        return resp(403, "");
                    }
                    if s.ext.dav_dirs.contains(&to) || s.ext.dav_files.contains_key(to.trim_end_matches('/')) {
                        return resp(412, "");
                    }
                    let parent = parent_of(&to);
                    if !s.ext.dav_dirs.contains(&parent) {
                        return resp(409, "");
                    }
                    if read_only(s, &parent) || read_only(s, &parent_of(&from)) {
                        return resp(403, "");
                    }
                    let dirs: Vec<String> = s.ext.dav_dirs.iter().filter(|d| d.starts_with(&from)).cloned().collect();
                    for d in dirs {
                        s.ext.dav_dirs.remove(&d);
                        s.ext.dav_dirs.insert(format!("{to}{}", &d[from.len()..]));
                    }
                    let files: Vec<String> = s.ext.dav_files.keys().filter(|f| f.starts_with(&from)).cloned().collect();
                    for f in files {
                        let data = s.ext.dav_files.remove(&f).unwrap_or_default();
                        s.ext.dav_files.insert(format!("{to}{}", &f[from.len()..]), data);
                    }
                    return resp(201, "");
                }
                if (no_overwrite && s.ext.dav_files.contains_key(&dest_key)) || s.ext.dav_dirs.contains(&format!("{}/", dest_key.trim_end_matches('/'))) {
                    return resp(412, "");
                }
                if !upload_dir && s.ext.dav_files.contains_key(&key) && read_only(s, &parent_of(&key)) {
                    return resp(403, "");
                }
                let replaced = s.ext.dav_files.contains_key(&dest_key);
                let parent = parent_of(&dest_key);
                if !s.ext.dav_dirs.contains(&parent) {
                    return resp(409, "");
                }
                if read_only(s, &parent) {
                    return resp(403, "");
                }
                if upload_dir && key.ends_with("/.file") {
                    let dir = key.trim_end_matches("/.file").to_string();
                    let Some((_, chunks)) = s.ext.nc_uploads.get(&dir) else { return resp(404, "") };
                    let data: Vec<u8> = chunks.values().flatten().copied().collect();
                    if header(req, "oc-total-length").and_then(|v| v.parse::<u64>().ok()) != Some(data.len() as u64) {
                        return resp(400, "");
                    }
                    s.ext.nc_uploads.remove(&dir);
                    s.ext.dav_files.insert(dest_key.clone(), data.clone());
                    s.files.push(super::Stored { provider: "nextcloud", path: parent, name: dest_key.rsplit('/').next().unwrap_or("").to_string(), bytes: data });
                    return resp(201, "");
                }
                if s.ext.dav_no_move {
                    return resp(405, "");
                }
                let Some(data) = s.ext.dav_files.remove(&key) else { return resp(404, "") };
                s.ext.dav_files.insert(dest_key.clone(), data.clone());
                let provider = if host == "nc.fake" { "nextcloud" } else { "webdav" };
                s.files.push(super::Stored { provider, path: parent, name: dest_key.rsplit('/').next().unwrap_or("").to_string(), bytes: data });
                resp(if replaced { 204 } else { 201 }, "")
            }
            Method::Delete => {
                if upload_dir {
                    return if s.ext.nc_uploads.remove(key.trim_end_matches('/')).is_some() {
                        s.aborted += 1;
                        resp(204, "")
                    } else {
                        resp(404, "")
                    };
                }
                if s.ext.dav_locked.contains(key.trim_end_matches('/')) {
                    return resp(423, "");
                }
                if is_dir(s, &key) {
                    let dir = format!("{}/", key.trim_end_matches('/'));
                    if read_only(s, &parent_of(&dir)) {
                        return resp(403, "");
                    }
                    let held: Vec<String> = s.ext.dav_locked.iter().filter(|l| l.starts_with(&dir)).cloned().collect();
                    let files: Vec<String> = s.ext.dav_files.keys().filter(|f| f.starts_with(&dir) && !held.contains(f)).cloned().collect();
                    for f in files {
                        s.ext.dav_files.remove(&f);
                    }
                    if held.is_empty() {
                        let dirs: Vec<String> = s.ext.dav_dirs.iter().filter(|d| d.starts_with(&dir)).cloned().collect();
                        for d in dirs {
                            s.ext.dav_dirs.remove(&d);
                        }
                        return resp(204, "");
                    }
                    let mut xml = String::from(r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:">"#);
                    for h in held {
                        let href = urlencoding::encode(&h[host.len()..]).replace("%2F", "/");
                        xml.push_str(&format!("<d:response><d:href>{}</d:href><d:status>HTTP/1.1 423 Locked</d:status></d:response>", xml_escape(&href)));
                    }
                    xml.push_str("</d:multistatus>");
                    return resp(207, xml);
                }
                if s.ext.dav_files.contains_key(&key) && read_only(s, &parent_of(&key)) {
                    return resp(403, "");
                }
                if s.ext.dav_files.remove(&key).is_some() {
                    s.aborted += 1;
                    return resp(204, "");
                }
                resp(404, "")
            }
            Method::Search => resp(405, ""),
            Method::Get | Method::Head => match s.ext.dav_files.get(&key) {
                Some(b) => resp(200, b.clone()),
                None => resp(404, ""),
            },
            _ => resp(405, ""),
        }
    }

    // ── MediaFire ─────────────────────────────────────────────────────────

    fn mf_err(code: u64, status: u16) -> CloudResponse {
        json(status, serde_json::json!({ "response": { "result": "Error", "error": code, "message": "fake error" } }))
    }

    fn mediafire(&self, s: &mut State, req: &CloudRequest) -> CloudResponse {
        let path = path_of(&req.url);
        let call = path.trim_start_matches("/api/1.5/").to_string();
        if call == "user/get_session_token.php" {
            let f = query(&format!("?{}", String::from_utf8_lossy(&req.body)));
            let get = |k: &str| f.get(k).cloned().unwrap_or_default();
            if get("application_id") != MF_APP {
                return Self::mf_err(160, 400);
            }
            let sig = crate::hash::sha1(format!("{}{}{}", get("email"), get("password"), MF_APP).as_bytes()).hex();
            if get("email") != MF_EMAIL || get("password") != MF_PASSWORD || get("signature") != sig {
                return Self::mf_err(107, 400);
            }
            if get("token_version") != "2" {
                return Self::mf_err(160, 400);
            }
            return json(200, serde_json::json!({ "response": { "action": "user/get_session_token", "result": "Success", "session_token": s.ext.mf_token, "secret_key": s.ext.mf_key.to_string(), "time": s.ext.mf_time } }));
        }
        // Every other call: the session and its signature.
        let (before, signature) = req.url.rsplit_once("&signature=").unwrap_or((&req.url, ""));
        let uri = before.split_once("://").map(|(_, r)| r.find('/').map_or("", |i| &r[i..])).unwrap_or("");
        let q = query(&req.url);
        if q.get("session_token") != Some(&s.ext.mf_token) {
            return Self::mf_err(105, 400);
        }
        let expect = hex::encode(Md5::digest(format!("{}{}{uri}", s.ext.mf_key % 256, s.ext.mf_time).as_bytes()));
        if signature != expect {
            return Self::mf_err(127, 400);
        }
        s.ext.mf_calls += 1;
        let turn = s.ext.mf_rotate_every > 0 && s.ext.mf_calls % s.ext.mf_rotate_every == 0;
        if turn {
            s.ext.mf_key = crate::mediafire::next_key(s.ext.mf_key);
        }
        let mut out = self.mediafire_call(s, &call, &q, req);
        if turn && out.status == 200 {
            if let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&out.body) {
                v["response"]["new_key"] = serde_json::json!("yes");
                out.body = serde_json::to_vec(&v).unwrap().into();
            }
        }
        out
    }

    fn mediafire_call(&self, s: &mut State, call: &str, q: &HashMap<String, String>, req: &CloudRequest) -> CloudResponse {
        let ok = |v: serde_json::Value| {
            let mut v = v;
            v["result"] = serde_json::json!("Success");
            json(200, serde_json::json!({ "response": v }))
        };
        let folder = q.get("folder_key").cloned().filter(|k| !k.is_empty());
        if folder.as_ref().is_some_and(|k| !s.ext.mf_folders.contains_key(k)) {
            return Self::mf_err(112, 400);
        }
        match call {
            "user/get_info.php" => {
                let used: u64 = s.ext.mf_files.values().map(|f| f.2.len() as u64).sum();
                ok(serde_json::json!({ "user_info": { "email": MF_EMAIL, "display_name": "Ana", "used_storage_size": used.to_string(), "storage_limit": "10737418240" } }))
            }
            "folder/get_content.php" => {
                let folders: Vec<serde_json::Value> = s.ext.mf_folders.iter().filter(|(_, (p, _))| *p == folder).map(|(k, (_, n))| serde_json::json!({ "folderkey": k, "name": n })).collect();
                ok(serde_json::json!({ "folder_content": { "chunk_number": "1", "content_type": "folders", "folders": folders, "more_chunks": "no" } }))
            }
            "folder/create.php" => {
                let name = q.get("foldername").cloned().unwrap_or_default();
                let parent = q.get("parent_key").cloned().filter(|k| !k.is_empty());
                if let Some((k, _)) = s.ext.mf_folders.iter().find(|(_, (p, n))| *p == parent && *n == name) {
                    return ok(serde_json::json!({ "folder_key": k }));
                }
                s.ext.next += 1;
                let k = format!("fk{}", s.ext.next);
                s.ext.mf_folders.insert(k.clone(), (parent, name));
                ok(serde_json::json!({ "folder_key": k }))
            }
            "upload/check.php" => {
                let name = q.get("filename").cloned().unwrap_or_default();
                let size: u64 = q.get("size").and_then(|v| v.parse().ok()).unwrap_or(0);
                let hash = q.get("hash").cloned().unwrap_or_default();
                let exists = s.ext.mf_files.values().any(|f| f.0 == folder && f.1 == name);
                let hash_exists = s.ext.mf_files.values().any(|f| sha256_hex(&f.2) == hash);
                let unit = s.ext.mf_unit;
                let count = size.div_ceil(unit).max(1);
                let have = s.ext.mf_units.get(&hash).map(|u| u.2.keys().copied().collect::<Vec<_>>()).unwrap_or_default();
                let mut words = vec![0u64; count.div_ceil(16) as usize];
                for u in &have {
                    words[(*u / 16) as usize] |= 1 << (u % 16);
                }
                ok(serde_json::json!({
                    "file_exists": if exists { "yes" } else { "no" },
                    "hash_exists": if hash_exists { "yes" } else { "no" },
                    "storage_limit_exceeded": if s.ext.mf_full { "yes" } else { "no" },
                    "resumable_upload": { "all_units_ready": if have.len() as u64 == count { "yes" } else { "no" }, "number_of_units": count.to_string(), "unit_size": unit.to_string(), "bitmap": { "count": words.len().to_string(), "words": words } }
                }))
            }
            "upload/instant.php" => {
                let hash = q.get("hash").cloned().unwrap_or_default();
                let Some(bytes) = s.ext.mf_files.values().find(|f| sha256_hex(&f.2) == hash).map(|f| f.2.clone()) else { return Self::mf_err(110, 400) };
                let qk = self.mf_store(s, folder, q.get("filename").cloned().unwrap_or_default(), bytes);
                ok(serde_json::json!({ "quickkey": qk, "filename": "x" }))
            }
            "upload/resumable.php" => {
                let h = |k: &str| header(req, k).map(str::to_string).unwrap_or_default();
                let hash = h("x-filehash");
                let size: u64 = h("x-filesize").parse().unwrap_or(0);
                let unit: u64 = h("x-unit-id").parse().unwrap_or(u64::MAX);
                if h("x-unit-hash") != sha256_hex(&req.body) || h("x-unit-size").parse::<u64>().ok() != Some(req.body.len() as u64) {
                    return json(200, serde_json::json!({ "response": { "result": "Success", "doupload": { "result": "-21", "key": "" } } }));
                }
                let unit_size = s.ext.mf_unit;
                let count = size.div_ceil(unit_size).max(1);
                if unit >= count {
                    return Self::mf_err(160, 400);
                }
                *s.received.entry("mediafire").or_insert(0) += req.body.len() as u64;
                let entry = s.ext.mf_units.entry(hash.clone()).or_insert((size, unit_size, BTreeMap::new()));
                entry.2.insert(unit, req.body.to_vec());
                let done = entry.2.len() as u64 == count;
                let mut words = vec![0u64; count.div_ceil(16) as usize];
                for u in entry.2.keys() {
                    words[(*u / 16) as usize] |= 1 << (u % 16);
                }
                let key = format!("pk-{}", &hash[..8.min(hash.len())]);
                if done {
                    let (_, _, units) = s.ext.mf_units.remove(&hash).unwrap();
                    let data: Vec<u8> = units.into_values().flatten().collect();
                    if sha256_hex(&data) != hash || data.len() as u64 != size {
                        s.ext.mf_polls.insert(key.clone(), "error:7".into());
                    } else {
                        let name = urlencoding::decode(&h("x-filename")).map(|c| c.into_owned()).unwrap_or_default();
                        let qk = self.mf_store(s, folder, name, data);
                        s.ext.mf_polls.insert(key.clone(), qk);
                    }
                }
                ok(serde_json::json!({ "doupload": { "result": "0", "key": key }, "resumable_upload": { "all_units_ready": if done { "yes" } else { "no" }, "bitmap": { "count": words.len().to_string(), "words": words } } }))
            }
            "upload/poll_upload.php" => {
                let key = q.get("key").cloned().unwrap_or_default();
                let Some(qk) = s.ext.mf_polls.get(&key).cloned() else {
                    return ok(serde_json::json!({ "doupload": { "result": "-20" } }));
                };
                if s.ext.mf_poll_busy > 0 {
                    s.ext.mf_poll_busy -= 1;
                    return ok(serde_json::json!({ "doupload": { "result": "0", "status": "17", "description": "Verifying" } }));
                }
                if let Some(code) = qk.strip_prefix("error:") {
                    return ok(serde_json::json!({ "doupload": { "result": "0", "status": "99", "fileerror": code } }));
                }
                let f = s.ext.mf_files.get(&qk).cloned().unwrap_or_default();
                ok(serde_json::json!({ "doupload": { "result": "0", "status": "99", "fileerror": "", "quickkey": qk, "filename": f.1, "size": f.2.len().to_string() } }))
            }
            "file/get_info.php" => {
                let qk = q.get("quick_key").cloned().unwrap_or_default();
                let Some((_, name, bytes)) = s.ext.mf_files.get(&qk).cloned() else { return Self::mf_err(110, 400) };
                let size = bytes.len() as u64 + u64::from(std::mem::take(&mut s.lie_size));
                let mut hashed = bytes;
                if std::mem::take(&mut s.lie_hash) {
                    hashed.push(0);
                }
                ok(serde_json::json!({ "file_info": { "quickkey": qk, "filename": name, "size": size.to_string(), "hash": sha256_hex(&hashed) } }))
            }
            _ => Self::mf_err(100, 500),
        }
    }

    /// A file, kept as MediaFire's "keep" does: a taken name gets a number.
    fn mf_store(&self, s: &mut State, folder: Option<String>, name: String, bytes: Vec<u8>) -> String {
        let mut stored = name.clone();
        let mut n = 2;
        while s.ext.mf_files.values().any(|f| f.0 == folder && f.1 == stored) {
            stored = crate::webdav::numbered(&name, n);
            n += 1;
        }
        s.ext.next += 1;
        let qk = format!("qk{}", s.ext.next);
        s.ext.mf_files.insert(qk.clone(), (folder.clone(), stored.clone(), bytes.clone()));
        s.files.push(super::Stored { provider: "mediafire", path: folder.unwrap_or_default(), name: stored, bytes });
        qk
    }

    // ── Box ───────────────────────────────────────────────────────────────

    fn box_err(status: u16, code: &str) -> CloudResponse {
        json(status, serde_json::json!({ "type": "error", "status": status, "code": code }))
    }

    fn box_api(&self, s: &mut State, req: &CloudRequest) -> CloudResponse {
        if header(req, "authorization") != Some(format!("Bearer {}", s.access_token).as_str()) {
            return Self::box_err(401, "unauthorized");
        }
        let path = path_of(&req.url);
        let path = path.trim_start_matches("/api").trim_start_matches("/2.0").to_string();
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
        let folder_exists = |s: &State, id: &str| id == "0" || s.ext.box_folders.contains_key(id);
        let name_in_use = |s: &State, parent: &str, name: &str| s.ext.box_folders.iter().find(|(_, (p, n))| p == parent && n == name).map(|(id, _)| id.clone()).or_else(|| s.ext.box_files.iter().find(|(_, (p, n, _))| p == parent && n == name).map(|(id, _)| id.clone()));
        let file_json = |id: &str, name: &str, bytes: &[u8], lie_size: bool, lie_hash: bool| {
            let mut hashed = bytes.to_vec();
            if lie_hash {
                hashed.push(0);
            }
            serde_json::json!({ "total_count": 1, "entries": [{ "type": "file", "id": id, "name": name, "size": bytes.len() as u64 + u64::from(lie_size), "sha1": crate::hash::sha1(&hashed).hex() }] })
        };
        let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
        match (req.method, segs.as_slice()) {
            (Method::Get, ["users", "me"]) => json(200, serde_json::json!({ "type": "user", "login": "ana@example.org", "name": "Ana", "space_amount": 10_737_418_240u64, "space_used": 0 })),
            (Method::Get, ["folders", id, "items"]) => {
                if !folder_exists(s, id) {
                    return Self::box_err(404, "not_found");
                }
                let mut entries: Vec<serde_json::Value> = s.ext.box_folders.iter().filter(|(_, (p, _))| p == id).map(|(fid, (_, n))| serde_json::json!({ "type": "folder", "id": fid, "name": n })).collect();
                entries.extend(s.ext.box_files.iter().filter(|(_, (p, _, _))| p == id).map(|(fid, (_, n, _))| serde_json::json!({ "type": "file", "id": fid, "name": n })));
                json(200, serde_json::json!({ "total_count": entries.len(), "entries": entries }))
            }
            (Method::Get, ["folders", id]) => {
                if !folder_exists(s, id) {
                    return Self::box_err(404, "not_found");
                }
                json(200, serde_json::json!({ "type": "folder", "id": id, "permissions": { "can_upload": !s.ext.box_read_only.contains(*id) } }))
            }
            (Method::Post, ["folders"]) => {
                let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let parent = body.pointer("/parent/id").and_then(|v| v.as_str()).unwrap_or("0").to_string();
                if !folder_exists(s, &parent) {
                    return Self::box_err(404, "not_found");
                }
                if s.ext.box_read_only.contains(&parent) {
                    return Self::box_err(403, "access_denied_insufficient_permissions");
                }
                if let Some(id) = name_in_use(s, &parent, &name) {
                    return json(409, serde_json::json!({ "type": "error", "code": "item_name_in_use", "context_info": { "conflicts": [{ "type": "folder", "id": id }] } }));
                }
                s.ext.next += 1;
                let id = format!("{}", s.ext.next);
                s.ext.box_folders.insert(id.clone(), (parent, name));
                json(201, serde_json::json!({ "type": "folder", "id": id }))
            }
            (Method::Options, ["files", "content"]) => {
                let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let parent = body.pointer("/parent/id").and_then(|v| v.as_str()).unwrap_or("0");
                if s.ext.box_full {
                    return Self::box_err(403, "storage_limit_exceeded");
                }
                if s.ext.box_read_only.contains(parent) {
                    return Self::box_err(403, "access_denied_insufficient_permissions");
                }
                if name_in_use(s, parent, name).is_some() {
                    return Self::box_err(409, "item_name_in_use");
                }
                json(200, serde_json::json!({ "upload_url": "https://boxup.fake/api/2.0/files/content", "upload_token": "x" }))
            }
            (Method::Post, ["files", "content"]) => {
                let (fields, bytes, _) = multipart(req);
                let attrs: serde_json::Value = serde_json::from_str(fields.get("attributes").map(String::as_str).unwrap_or("{}")).unwrap_or_default();
                let name = attrs.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let parent = attrs.pointer("/parent/id").and_then(|v| v.as_str()).unwrap_or("0").to_string();
                if name_in_use(s, &parent, &name).is_some() {
                    return Self::box_err(409, "item_name_in_use");
                }
                *s.received.entry("box").or_insert(0) += bytes.len() as u64;
                s.ext.next += 1;
                let id = format!("{}", s.ext.next);
                s.ext.box_files.insert(id.clone(), (parent.clone(), name.clone(), bytes.clone()));
                s.files.push(super::Stored { provider: "box", path: parent, name: name.clone(), bytes: bytes.clone() });
                let (ls, lh) = (std::mem::take(&mut s.lie_size), std::mem::take(&mut s.lie_hash));
                json(201, file_json(&id, &name, &bytes, ls, lh))
            }
            (Method::Post, ["files", "upload_sessions"]) => {
                let name = body.get("file_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let parent = body.get("folder_id").and_then(|v| v.as_str()).unwrap_or("0").to_string();
                let total = body.get("file_size").and_then(|v| v.as_u64()).unwrap_or(0);
                if total < 20_000_000 && s.ext.box_part >= 8 * 1024 * 1024 {
                    return Self::box_err(400, "file_size_too_small");
                }
                if name_in_use(s, &parent, &name).is_some() {
                    return Self::box_err(409, "item_name_in_use");
                }
                s.ext.next += 1;
                let id = format!("S{}", s.ext.next);
                let part_size = s.ext.box_part;
                s.ext.box_sessions.insert(id.clone(), BoxSession { parent, name, total, part_size, parts: BTreeMap::new() });
                json(201, serde_json::json!({ "id": id, "type": "upload_session", "part_size": part_size, "total_parts": total.div_ceil(part_size) }))
            }
            (Method::Put, ["files", "upload_sessions", id]) => {
                let Some(sess) = s.ext.box_sessions.get_mut(*id) else { return Self::box_err(404, "not_found") };
                let Some((Some((a, b)), total)) = header(req, "content-range").map(super::content_range) else { return Self::box_err(400, "bad_request") };
                let digest = header(req, "digest").and_then(|d| d.strip_prefix("sha=")).unwrap_or("");
                if digest != crate::hash::sha1(&req.body).base64() {
                    return Self::box_err(412, "sha1_mismatch");
                }
                if total != sess.total || b + 1 - a != req.body.len() as u64 || a % sess.part_size != 0 {
                    return Self::box_err(416, "range_not_satisfiable");
                }
                let part_id = format!("P{a}");
                sess.parts.insert(a, (part_id.clone(), req.body.to_vec()));
                *s.received.entry("box").or_insert(0) += req.body.len() as u64;
                json(200, serde_json::json!({ "part": { "part_id": part_id, "offset": a, "size": req.body.len(), "sha1": crate::hash::sha1(&req.body).hex() } }))
            }
            (Method::Get, ["files", "upload_sessions", id, "parts"]) => {
                let Some(sess) = s.ext.box_sessions.get(*id) else { return Self::box_err(404, "not_found") };
                let entries: Vec<serde_json::Value> = sess.parts.iter().map(|(o, (pid, b))| serde_json::json!({ "part_id": pid, "offset": o, "size": b.len(), "sha1": crate::hash::sha1(b).hex() })).collect();
                json(200, serde_json::json!({ "total_count": entries.len(), "entries": entries }))
            }
            (Method::Post, ["files", "upload_sessions", id, "commit"]) => {
                let Some(sess) = s.ext.box_sessions.get(*id).cloned() else { return Self::box_err(404, "not_found") };
                let listed = body.get("parts").and_then(|p| p.as_array()).map_or(0, Vec::len);
                if listed != sess.parts.len() {
                    return Self::box_err(400, "bad_request");
                }
                let data: Vec<u8> = sess.parts.values().flat_map(|(_, b)| b.clone()).collect();
                let digest = header(req, "digest").and_then(|d| d.strip_prefix("sha=")).unwrap_or("");
                if data.len() as u64 != sess.total || digest != crate::hash::sha1(&data).base64() {
                    return Self::box_err(422, "upload_session_not_complete");
                }
                if s.ext.box_commit_busy > 0 {
                    s.ext.box_commit_busy -= 1;
                    return with(resp(202, ""), "Retry-After", "1");
                }
                s.ext.box_sessions.remove(*id);
                s.ext.next += 1;
                let fid = format!("{}", s.ext.next);
                s.ext.box_files.insert(fid.clone(), (sess.parent.clone(), sess.name.clone(), data.clone()));
                s.files.push(super::Stored { provider: "box", path: sess.parent, name: sess.name.clone(), bytes: data.clone() });
                let (ls, lh) = (std::mem::take(&mut s.lie_size), std::mem::take(&mut s.lie_hash));
                json(201, file_json(&fid, &sess.name, &data, ls, lh))
            }
            (Method::Delete, ["files", "upload_sessions", id]) => {
                if s.ext.box_sessions.remove(*id).is_some() {
                    s.aborted += 1;
                    resp(204, "")
                } else {
                    Self::box_err(404, "not_found")
                }
            }
            _ => Self::box_err(404, "not_found"),
        }
    }

    // ── pCloud ────────────────────────────────────────────────────────────

    fn pcloud(&self, s: &mut State, req: &CloudRequest, region: usize) -> CloudResponse {
        let err = |code: u64| json(200, serde_json::json!({ "result": code, "error": "fake" }));
        if header(req, "authorization") != Some(format!("Bearer {}", s.ext.pc_token).as_str()) || region != s.ext.pc_region {
            return err(2000);
        }
        let path = path_of(&req.url);
        let q = query(&req.url);
        let folder_path = |s: &State, mut id: u64| {
            let mut parts = Vec::new();
            while id != 0 {
                let Some((p, n)) = s.ext.pc_folders.get(&id) else { break };
                parts.push(n.clone());
                id = *p;
            }
            parts.reverse();
            format!("/{}", parts.join("/"))
        };
        let find_folder = |s: &State, path: &str| -> Option<u64> {
            let mut id = 0u64;
            for seg in path.split('/').filter(|x| !x.is_empty()) {
                id = *s.ext.pc_folders.iter().find(|(_, (p, n))| *p == id && n == seg)?.0;
            }
            Some(id)
        };
        match path.as_str() {
            "/userinfo" => json(200, serde_json::json!({ "result": 0, "email": "ana@example.org", "usedquota": 0, "quota": 10_737_418_240u64 })),
            "/createfolderifnotexists" => {
                let parent: u64 = q.get("folderid").and_then(|v| v.parse().ok()).unwrap_or(0);
                let name = q.get("name").cloned().unwrap_or_default();
                if parent != 0 && !s.ext.pc_folders.contains_key(&parent) {
                    return err(2002);
                }
                let existing = s.ext.pc_folders.iter().find(|(_, (p, n))| *p == parent && *n == name).map(|(id, _)| *id);
                let id = existing.unwrap_or_else(|| {
                    s.ext.next += 1;
                    let id = s.ext.next;
                    s.ext.pc_folders.insert(id, (parent, name.clone()));
                    id
                });
                json(200, serde_json::json!({ "result": 0, "created": existing.is_none(), "metadata": { "folderid": id, "isfolder": true, "name": name } }))
            }
            "/listfolder" => match find_folder(s, q.get("path").map(String::as_str).unwrap_or("/")) {
                Some(id) => json(200, serde_json::json!({ "result": 0, "metadata": { "folderid": id, "isfolder": true, "ismine": true } })),
                None => err(2005),
            },
            "/stat" => {
                let p = q.get("path").cloned().unwrap_or_default();
                let (dir, name) = p.rsplit_once('/').unwrap_or(("", &p));
                let Some(fid) = find_folder(s, dir) else { return err(2005) };
                match s.ext.pc_files.iter().find(|(_, (f, n, _))| *f == fid && n == name) {
                    Some((id, _)) => json(200, serde_json::json!({ "result": 0, "metadata": { "fileid": id } })),
                    None => err(2009),
                }
            }
            "/uploadfile" => {
                if s.ext.pc_full {
                    return err(2008);
                }
                let folder: u64 = q.get("folderid").and_then(|v| v.parse().ok()).unwrap_or(0);
                if folder != 0 && !s.ext.pc_folders.contains_key(&folder) {
                    return err(2005);
                }
                if q.get("renameifexists").map(String::as_str) != Some("1") {
                    // The fake keeps what VoltGet promises: never an overwrite.
                    return err(2003);
                }
                let (_, bytes, name) = multipart(req);
                *s.received.entry("pcloud").or_insert(0) += bytes.len() as u64;
                let mut stored = name.clone();
                let mut n = 2;
                while s.ext.pc_files.values().any(|(f, x, _)| *f == folder && *x == stored) {
                    stored = format!("{} ({n}){}", name.rsplit_once('.').map_or(name.as_str(), |(a, _)| a), name.rsplit_once('.').map_or(String::new(), |(_, e)| format!(".{e}")));
                    n += 1;
                }
                s.ext.next += 1;
                let id = s.ext.next;
                s.ext.pc_files.insert(id, (folder, stored.clone(), bytes.clone()));
                let at = folder_path(s, folder);
                s.files.push(super::Stored { provider: "pcloud", path: at, name: stored.clone(), bytes: bytes.clone() });
                json(200, serde_json::json!({ "result": 0, "fileids": [id], "metadata": [{ "fileid": id, "name": stored, "size": bytes.len(), "isfolder": false }] }))
            }
            "/checksumfile" => {
                let id: u64 = q.get("fileid").and_then(|v| v.parse().ok()).unwrap_or(0);
                let Some((_, name, bytes)) = s.ext.pc_files.get(&id).cloned() else { return err(2009) };
                let size = bytes.len() as u64 + u64::from(std::mem::take(&mut s.lie_size));
                let mut hashed = bytes;
                if std::mem::take(&mut s.lie_hash) {
                    hashed.push(0);
                }
                let mut v = serde_json::json!({ "result": 0, "sha1": crate::hash::sha1(&hashed).hex(), "metadata": { "fileid": id, "name": name, "size": size } });
                if region == 1 {
                    v["sha256"] = serde_json::json!(sha256_hex(&hashed));
                } else {
                    v["md5"] = serde_json::json!(hex::encode(Md5::digest(&hashed)));
                }
                json(200, v)
            }
            _ => err(1000),
        }
    }

    // ── the build's token service (Box, pCloud) ──────────────────────────

    fn tokens(&self, s: &mut State, req: &CloudRequest) -> CloudResponse {
        let form = query(&format!("?{}", String::from_utf8_lossy(&req.body)));
        let path = path_of(&req.url);
        if form.contains_key("client_secret") {
            s.leaks.push("a client secret was sent by VoltGet".into());
        }
        let grant = form.get("grant_type").map(String::as_str).unwrap_or("");
        match (path.as_str(), grant) {
            ("/pcloud/token", "authorization_code") if form.get("code").map(String::as_str) == Some("good-code") => {
                let mut v = serde_json::json!({ "result": 0, "access_token": s.ext.pc_token, "token_type": "bearer", "uid": 7 });
                if s.ext.pc_name_region {
                    v["locationid"] = serde_json::json!(s.ext.pc_region + 1);
                }
                json(200, v)
            }
            ("/box/token", "authorization_code") if form.get("code").map(String::as_str) == Some("good-code") => {
                s.next_id += 1;
                s.access_token = format!("at-{}", s.next_id + 1000);
                json(200, serde_json::json!({ "access_token": s.access_token, "refresh_token": s.refresh_token, "expires_in": 3600, "token_type": "bearer" }))
            }
            ("/box/token", "refresh_token") if !s.revoked && form.get("refresh_token") == Some(&s.refresh_token) => {
                s.next_id += 1;
                s.access_token = format!("at-{}", s.next_id + 1000);
                json(200, serde_json::json!({ "access_token": s.access_token, "refresh_token": s.refresh_token, "expires_in": 3600 }))
            }
            _ => json(400, serde_json::json!({ "error": "invalid_grant" })),
        }
    }
}

/// The token service and the providers' fake addresses, for `endpoints()`.
pub(super) fn more_endpoints(e: &mut crate::upload::Endpoints) {
    e.mediafire = MF_BASE.into();
    e.box_api = "https://boxapi.fake/2.0".into();
    e.box_upload = "https://boxup.fake/api/2.0".into();
    e.box_oauth = crate::oauth::OAuthEndpoints { device: None, authorize: Some("https://box.fake/authorize".into()), token: "https://tokens.fake/box/token".into(), scope: String::new(), revoke: None };
    e.pcloud_hosts = vec!["https://pcus.fake".into(), "https://pceu.fake".into()];
    e.pcloud_oauth = crate::oauth::OAuthEndpoints { device: None, authorize: Some("https://pc.fake/authorize".into()), token: "https://tokens.fake/pcloud/token".into(), scope: String::new(), revoke: None };
}
