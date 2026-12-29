// SPDX-License-Identifier: AGPL-3.0-only
//! WebDAV (RFC 4918): Nextcloud, and any WebDAV server the user names.
//!
//! One core for both. A generic server is spoken to with the methods every
//! WebDAV server has: `PROPFIND` (what is there), `MKCOL` (a folder), `PUT`
//! to a temporary name, then `MOVE` to the file's name with
//! `Overwrite: F`, so a file already there is never replaced and a reader
//! never sees half a file. Nextcloud adds its own sign-in (Login Flow v2,
//! which makes an app password in the browser, so an account with two-factor
//! authentication signs in as it always does), its account API (OCS: who,
//! the files' user id, the quota), and chunked upload v2, which keeps an
//! upload's chunks for a day: an interrupted export goes on from the chunks
//! the server has.
//!
//! What it promises, and what it does not:
//!
//! * **The password goes to one origin.** HTTP Basic, over TLS, to the
//!   scheme, host and port the user typed, and only there: a request to any
//!   other origin carries no `Authorization`. Redirects are not followed;
//!   a server that answers with one is told to the user as "use that
//!   address" instead, naming it (scheme, host, port and path; never its
//!   query, fragment or a user name). `http://` is refused outright. One
//!   exception, for a connection test of a form not yet saved only
//!   ([`crate::connect::check_new`]): a same-origin `https` redirect, or a
//!   Nextcloud server's own WebDAV folder found from its public
//!   `status.php` (asked with no credentials), may be tested in place of
//!   the address typed and shown to the user, who saves it. A saved
//!   destination's address is never changed by what a server answers.
//! * **Size, not content.** A WebDAV server reports what it stored by size;
//!   a checksum one keeps is whatever a client told it, not something it
//!   computed. So the export is checked by size, and a local copy is never
//!   removed on a WebDAV server's word ([`crate::Verification::SizeOnly`]).
//! * **Restart, said so.** A generic server's upload cannot continue: an
//!   interrupted one starts again, and its temporary file is removed.
//! * **Safe XML.** Answers are parsed with `quick-xml`, which expands no
//!   entities beyond XML's own; a `DOCTYPE` is refused, so no external
//!   entity, and no entity expansion, is possible. Answers are bounded by
//!   the transport.

use std::time::Duration;

use bytes::Bytes;
use quick_xml::events::Event;
use quick_xml::Reader;

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method};
use crate::upload::{Export, Finished, Progress, RemoteHash};
use crate::{CloudError, Conflict, Credentials, RemoteFile, Target, UploadSession};

/// Nextcloud chunk size: the server takes 5 MiB to 5 GiB (the last may be
/// smaller), at most 10,000 of them.
pub const CHUNK: u64 = 10 * 1024 * 1024;
const MAX_CHUNKS: u64 = 10_000;
/// The most entries a folder listing is read for.
const MAX_ENTRIES: usize = 20_000;

/// The properties every `PROPFIND` asks for. `oc:` are Nextcloud's own; a
/// generic server answers them `404` in their own `propstat`, which is
/// ignored.
const PROPFIND_BODY: &str = concat!(
    r#"<?xml version="1.0" encoding="utf-8"?>"#,
    r#"<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop>"#,
    r#"<d:resourcetype/><d:getcontentlength/><d:getetag/><d:current-user-privilege-set/>"#,
    r#"<d:quota-available-bytes/><d:quota-used-bytes/><oc:fileid/><oc:permissions/>"#,
    r#"</d:prop></d:propfind>"#
);

/// Whether a server address can be used: `https`, a host, no user name in
/// it, no query or fragment.
pub fn check_address(address: &str) -> Result<(), &'static str> {
    let a = address.trim();
    let Ok(url) = a.parse::<::http::Uri>() else { return Err("the server is not an address") };
    if url.scheme_str() != Some("https") {
        return Err("the server must be an https:// address: a password is never sent unencrypted");
    }
    let Some(authority) = url.authority() else { return Err("the server is not an address") };
    if authority.as_str().contains('@') {
        return Err("put the user name in its own field, not in the address");
    }
    if url.host().is_none_or(str::is_empty) {
        return Err("the server is not an address");
    }
    if url.query().is_some() || a.contains('#') {
        return Err("the server's address has no query or fragment");
    }
    if a.len() > 2048 {
        return Err("the server's address is too long");
    }
    Ok(())
}

/// `scheme://host:port`, lower-cased, the port written out: what decides
/// whether a request may carry the password.
pub fn origin_of(url: &str) -> Option<String> {
    let u: ::http::Uri = url.trim().parse().ok()?;
    let scheme = u.scheme_str()?.to_ascii_lowercase();
    let host = u.host()?.to_ascii_lowercase();
    let port = u.port_u16().unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some(format!("{scheme}://{host}:{port}"))
}

pub(crate) fn same_origin(url: &str, origin: &str) -> bool {
    origin_of(url).is_some_and(|o| o == origin)
}

// ── Redirects: named, never followed by an export ───────────────────────

/// Whether `status` is a redirect.
pub fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Where a redirect sends VoltGet, as far as it may be shown: the scheme,
/// the host, the port and the path. Never the query or the fragment (a
/// signed link's token lives there), never a user name or password the
/// server wrote into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    /// `scheme://host`, lower-cased, with `:port` only when it is not the
    /// scheme's own. `None`: a path on the same server, where the request's
    /// own address was not known to place it.
    pub origin: Option<String>,
    /// The path as the server wrote it (percent-encoded), `/` at least.
    pub path: String,
    /// The same scheme, host and port as the request.
    pub same_origin: bool,
    /// `https`.
    pub https: bool,
    /// The server wrote a user name or password into it.
    pub userinfo: bool,
}

impl Redirect {
    /// `scheme://host[:port]/path`, when the origin is known.
    pub fn address(&self) -> Option<String> {
        self.origin.as_ref().map(|o| format!("{o}{}", self.path))
    }

    /// Whether a connection test of a form not yet saved may use it in
    /// place of the address typed: the same origin, over https, with no
    /// credentials of the server's own in it. Anything else is only named.
    pub fn adoptable(&self) -> bool {
        self.origin.is_some() && self.same_origin && self.https && !self.userinfo
    }

    /// The address in words every message's redaction keeps whole: the
    /// origin (which `redact` leaves as it is), and the path apart from it.
    fn said(&self) -> String {
        match &self.origin {
            Some(o) => format!("the path {} on {o}", self.path),
            None => format!("the path {} on the same server", self.path),
        }
    }
}

/// Where the `3xx` answer `r` to a request for `request_url` sends VoltGet.
/// `None` when it is no redirect, names no place, or names one that cannot
/// be read as an address. A relative `Location` is placed against
/// `request_url`; without it only an absolute or `/`-rooted one can be.
pub fn redirect_target(request_url: Option<&str>, r: &CloudResponse) -> Option<Redirect> {
    if !is_redirect(r.status) {
        return None;
    }
    let raw = r.header("location")?.trim();
    if raw.is_empty() || raw.len() > 2048 || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    // The query and the fragment go first, whatever is in them.
    let loc = &raw[..raw.find(['?', '#']).unwrap_or(raw.len())];
    let base: Option<::http::Uri> = request_url.and_then(|u| u.trim().parse().ok());
    let base_scheme = base.as_ref().and_then(|b| b.scheme_str()).map(str::to_ascii_lowercase);
    let base_authority = base.as_ref().and_then(|b| b.authority()).map(|a| a.as_str().to_string());
    let has_scheme = loc.find("://").is_some_and(|i| i > 0 && loc[..i].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')));
    let absolute = if has_scheme {
        loc.to_string()
    } else if let Some(rest) = loc.strip_prefix("//") {
        format!("{}://{rest}", base_scheme.clone().unwrap_or_else(|| "https".into()))
    } else {
        let path = if loc.starts_with('/') {
            loc.to_string()
        } else {
            // Relative to the request's own folder.
            let dir = base.as_ref().map(|b| b.path()).map(|p| &p[..p.rfind('/').map_or(0, |i| i + 1)]).unwrap_or("/");
            format!("{}{loc}", if dir.is_empty() { "/" } else { dir })
        };
        match (&base_scheme, &base_authority) {
            (Some(s), Some(a)) => format!("{s}://{a}{path}"),
            _ => {
                if !loc.starts_with('/') {
                    return None;
                }
                return Some(Redirect { origin: None, path, same_origin: true, https: true, userinfo: false });
            }
        }
    };
    let u: ::http::Uri = absolute.parse().ok()?;
    let scheme = u.scheme_str()?.to_ascii_lowercase();
    let authority = u.authority()?;
    let userinfo = authority.as_str().contains('@');
    let host = authority.host().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let default_port = match scheme.as_str() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    let origin = match u.port_u16() {
        Some(p) if Some(p) != default_port => format!("{scheme}://{host}:{p}"),
        _ => format!("{scheme}://{host}"),
    };
    let path = if u.path().is_empty() { "/".to_string() } else { u.path().to_string() };
    let same_origin = match (request_url.and_then(origin_of), origin_of(&format!("{origin}{path}"))) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    };
    Some(Redirect { origin: Some(origin), path, same_origin, https: scheme == "https", userinfo })
}

/// What a redirect answer means for the user: where the server sends
/// VoltGet, named, and that VoltGet did not go there. Said so that the
/// redaction every message passes through keeps it (the origin whole, the
/// path apart from it), with no query, fragment or user name in it.
pub fn moved_message(request_url: Option<&str>, r: &CloudResponse) -> String {
    let Some(to) = redirect_target(request_url, r) else {
        return "the server sends VoltGet to another address without saying which; ask its administrator for the WebDAV address".into();
    };
    let long = to.path.chars().count() > 160;
    let to = if long { Redirect { path: format!("{}…", to.path.chars().take(160).collect::<String>()), ..to } } else { to };
    if !to.https {
        format!("the server sends VoltGet to {}, which is not https://; a password is never sent unencrypted, so VoltGet did not go there", to.said())
    } else if to.userinfo {
        format!("the server sends VoltGet to {}, an address with a user name written into it, which VoltGet does not use; enter the server's WebDAV address instead", to.said())
    } else if request_url.is_some() && !to.same_origin {
        format!("the server sends VoltGet to another server, {}; the password was not sent there. If that is your server, enter that address instead", to.said())
    } else {
        format!("the server sends VoltGet to {}; enter that address instead", to.said())
    }
}

pub(crate) fn seg(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

/// A folder path as its segments: `/`- or `\`-separated, empty ones and `.`
/// dropped (`..` is refused when the target is checked).
pub(crate) fn folder_segments(folder: &str) -> Vec<String> {
    folder.split(['/', '\\']).map(str::trim).filter(|s| !s.is_empty() && *s != ".").map(str::to_string).collect()
}

/// Where a destination's WebDAV lives, and who signs in to it.
#[derive(Debug, Clone)]
pub(crate) struct Dav {
    /// The collection files go under, ending in `/`.
    pub root: String,
    /// The only origin the password goes to.
    pub origin: String,
    /// Nextcloud: its address (no trailing `/`) and the account's user id.
    pub nextcloud: Option<(String, String)>,
}

impl Dav {
    pub fn of(target: &Target, creds: &Credentials) -> Result<Self, CloudError> {
        let Credentials::WebDav { username, user_id, .. } = creds else { return Err(CloudError::AuthRequired) };
        let (base, nextcloud) = match target {
            Target::Nextcloud { server, .. } => {
                let server = server.trim().trim_end_matches('/').to_string();
                let user = user_id.clone().unwrap_or_else(|| username.clone());
                (format!("{server}/remote.php/dav/files/{}/", seg(&user)), Some((server, user)))
            }
            Target::WebDav { endpoint, .. } => (format!("{}/", endpoint.trim().trim_end_matches('/')), None),
            _ => return Err(CloudError::NotConfigured("not a WebDAV destination".into())),
        };
        check_address(&base).map_err(|why| CloudError::InvalidDestination(why.into()))?;
        let origin = origin_of(&base).ok_or_else(|| CloudError::InvalidDestination("the server is not an address".into()))?;
        Ok(Self { root: base, origin, nextcloud })
    }

    /// The URL of `segs` under the root; a folder's ends in `/`.
    pub fn url(&self, segs: &[String], folder: bool) -> String {
        let mut u = self.root.clone();
        u.push_str(&segs.iter().map(|s| seg(s)).collect::<Vec<_>>().join("/"));
        if folder && !segs.is_empty() {
            u.push('/');
        }
        u
    }

    /// A request to `url`, signed in only if `url` is the server's own.
    pub fn req(&self, c: &Credentials, method: Method, url: &str) -> CloudRequest {
        let r = CloudRequest::new(method, url);
        match c {
            Credentials::WebDav { username, password, .. } if same_origin(url, &self.origin) => r.basic(username, password),
            _ => r,
        }
    }

    pub fn propfind(&self, c: &Credentials, url: &str, depth: u8) -> CloudRequest {
        self.propfind_with(c, url, depth, PROPFIND_BODY)
    }

    /// A `PROPFIND` asking for the properties in `body`.
    pub fn propfind_with(&self, c: &Credentials, url: &str, depth: u8, body: &'static str) -> CloudRequest {
        self.req(c, Method::Propfind, url)
            .header("Depth", depth.to_string())
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(Bytes::from_static(body.as_bytes()))
            .timeout(Duration::from_secs(60))
    }
}

/// What a WebDAV answer means, where the caller has nothing more specific.
pub(crate) fn classify(what: &'static str) -> impl Fn(&CloudResponse) -> Option<CloudError> + Send + Sync {
    move |r| status(what, r)
}

pub(crate) fn status(what: &str, r: &CloudResponse) -> Option<CloudError> {
    status_at(what, None, r)
}

/// [`status`], with the address the request went to, so a redirect is
/// named against it.
pub(crate) fn status_at(what: &str, url: Option<&str>, r: &CloudResponse) -> Option<CloudError> {
    Some(match r.status {
        200..=299 => return None,
        301 | 302 | 303 | 307 | 308 => CloudError::InvalidDestination(format!("{what}: {}", moved_message(url, r))),
        401 => CloudError::AuthRequired,
        403 => CloudError::InvalidDestination(format!("{what}: the server does not allow it for this account")),
        404 | 409 => CloudError::InvalidDestination(format!("{what}: the folder is not there")),
        405 | 501 => CloudError::Permanent(format!("{what}: the server does not offer this (is it a WebDAV address?)")),
        412 => CloudError::AlreadyExists,
        423 => CloudError::Temporary(format!("{what}: the file is locked on the server")),
        507 => CloudError::QuotaExceeded,
        _ => return crate::http::status_error(what, r),
    })
}

// ── PROPFIND answers ────────────────────────────────────────────────────

/// One `response` of a `207 Multi-Status`, with what its `200` propstat said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Entry {
    pub href: String,
    pub collection: bool,
    pub size: Option<u64>,
    pub etag: Option<String>,
    pub fileid: Option<String>,
    /// Nextcloud's `oc:permissions` (`C`: may create files in it, `K`:
    /// folders, `W`: may write it).
    pub permissions: Option<String>,
    /// `DAV:current-user-privilege-set` (RFC 3744), when the server reports it.
    pub privileges: Option<Vec<String>>,
    pub quota_available: Option<i64>,
    pub quota_used: Option<u64>,
    /// `DAV:getlastmodified`, as the server wrote it (an HTTP date).
    pub modified: Option<String>,
    pub content_type: Option<String>,
    /// Nextcloud's `oc:size`: a folder's size, with everything in it.
    pub tree_size: Option<u64>,
    /// Nextcloud's `oc:checksums` (`SHA1:… MD5:… SHA256:…`), when a client
    /// that uploaded the file gave them.
    pub checksums: Option<String>,
    /// A `response`'s own `status` (a `207` to a `DELETE` names the members
    /// that could not be removed this way), as its code.
    pub status: Option<u16>,
}

impl Entry {
    /// Whether this account may add files to this folder, as the server
    /// says; `None` when it says nothing either way.
    pub fn may_add(&self) -> Option<bool> {
        if let Some(p) = &self.permissions {
            return Some(p.contains('C') || p.contains('K'));
        }
        self.privileges.as_ref().map(|ps| ps.iter().any(|p| matches!(p.as_str(), "all" | "write" | "bind" | "write-content")))
    }
}

fn bad_answer() -> CloudError {
    CloudError::Permanent("the server's WebDAV answer was not understood".into())
}

/// The entries of a `207 Multi-Status` body.
pub(crate) fn parse_multistatus(body: &[u8]) -> Result<Vec<Entry>, CloudError> {
    parse_multistatus_max(body, MAX_ENTRIES)
}

/// [`parse_multistatus`], reading at most `max` entries: more is
/// [`CloudError::TooLarge`].
pub(crate) fn parse_multistatus_max(body: &[u8], max: usize) -> Result<Vec<Entry>, CloudError> {
    let text = std::str::from_utf8(body).map_err(|_| bad_answer())?;
    let mut reader = Reader::from_str(text);
    reader.config_mut().trim_text(true);
    let mut path: Vec<String> = Vec::new();
    let mut out = Vec::new();
    let mut entry: Option<Entry> = None;
    // The current propstat's properties, applied when its status is 200.
    let mut props = Entry::default();
    let mut privileges: Vec<String> = Vec::new();
    let mut saw_privileges = false;
    let mut propstat_status = String::new();
    loop {
        let event = reader.read_event().map_err(|_| bad_answer())?;
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
                let parent = path.last().map(String::as_str);
                match (parent, name.as_str()) {
                    (_, "response") => {
                        entry = Some(Entry::default());
                    }
                    (_, "propstat") => {
                        props = Entry::default();
                        privileges.clear();
                        saw_privileges = false;
                        propstat_status.clear();
                    }
                    (Some("resourcetype"), "collection") => props.collection = true,
                    (Some("current-user-privilege-set"), _) => saw_privileges = true,
                    (Some("privilege"), p) => {
                        saw_privileges = true;
                        privileges.push(p.to_string());
                    }
                    (Some("prop"), "current-user-privilege-set") => saw_privileges = true,
                    _ => {}
                }
                if matches!(event, Event::Start(_)) {
                    if path.len() > 32 {
                        return Err(bad_answer());
                    }
                    path.push(name);
                }
            }
            Event::End(_) => {
                let name = path.pop().ok_or_else(bad_answer)?;
                match name.as_str() {
                    "propstat" => {
                        if propstat_status.split_whitespace().nth(1) == Some("200") {
                            if let Some(e) = entry.as_mut() {
                                e.collection |= props.collection;
                                e.size = e.size.or(props.size);
                                e.etag = e.etag.take().or(props.etag.take());
                                e.fileid = e.fileid.take().or(props.fileid.take());
                                e.permissions = e.permissions.take().or(props.permissions.take());
                                e.quota_available = e.quota_available.or(props.quota_available);
                                e.quota_used = e.quota_used.or(props.quota_used);
                                e.modified = e.modified.take().or(props.modified.take());
                                e.content_type = e.content_type.take().or(props.content_type.take());
                                e.tree_size = e.tree_size.or(props.tree_size);
                                e.checksums = e.checksums.take().or(props.checksums.take());
                                if saw_privileges {
                                    e.privileges = Some(std::mem::take(&mut privileges));
                                }
                            }
                        }
                    }
                    "response" => {
                        if let Some(e) = entry.take() {
                            out.push(e);
                            if out.len() > max {
                                return Err(CloudError::TooLarge { provider: "webdav", limit: max as u64 });
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(t) => {
                let s = t.unescape().map_err(|_| bad_answer())?.trim().to_string();
                let parent = path.get(path.len().wrapping_sub(2)).map(String::as_str);
                match (parent, path.last().map(String::as_str)) {
                    (Some("response"), Some("href")) => {
                        if let Some(e) = entry.as_mut() {
                            e.href = s;
                        }
                    }
                    (Some("response"), Some("status")) => {
                        if let Some(e) = entry.as_mut() {
                            e.status = s.split_whitespace().nth(1).and_then(|c| c.parse().ok());
                        }
                    }
                    (Some("propstat"), Some("status")) => propstat_status = s,
                    (Some("prop"), Some("getcontentlength")) => props.size = s.parse().ok(),
                    (Some("prop"), Some("getetag")) => props.etag = Some(s),
                    (Some("prop"), Some("fileid")) => props.fileid = Some(s),
                    (Some("prop"), Some("permissions")) => props.permissions = Some(s),
                    (Some("prop"), Some("quota-available-bytes")) => props.quota_available = s.parse().ok(),
                    (Some("prop"), Some("quota-used-bytes")) => props.quota_used = s.parse().ok(),
                    (Some("prop"), Some("getlastmodified")) => props.modified = Some(s),
                    (Some("prop"), Some("getcontenttype")) => props.content_type = Some(s),
                    (Some("prop"), Some("size")) => props.tree_size = s.parse().ok(),
                    (Some("checksums"), Some("checksum")) => {
                        let mut all = props.checksums.take().unwrap_or_default();
                        if !all.is_empty() {
                            all.push(' ');
                        }
                        all.push_str(&s);
                        props.checksums = Some(all);
                    }
                    _ => {}
                }
            }
            Event::CData(_) => {}
            Event::DocType(_) => return Err(CloudError::Permanent("the server's answer declared a DOCTYPE, which VoltGet does not read".into())),
            Event::Eof => break,
            _ => {}
        }
    }
    if !path.is_empty() {
        return Err(bad_answer());
    }
    Ok(out)
}

/// A `href`'s path, percent-decoded, without a trailing `/`.
pub(crate) fn href_path(href: &str) -> String {
    let path = match href.split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("/", |i| &rest[i..]),
        None => href,
    };
    urlencoding::decode(path).map(|c| c.into_owned()).unwrap_or_else(|_| path.to_string()).trim_end_matches('/').to_string()
}

/// The entry for `url` itself in a listing (a `Depth: 1` answer lists the
/// folder too).
fn entry_for<'a>(entries: &'a [Entry], url: &str) -> Option<&'a Entry> {
    let want = href_path(url);
    entries.iter().find(|e| href_path(&e.href) == want).or_else(|| (entries.len() == 1).then(|| &entries[0]))
}

/// What is at `url`: `Ok(None)` when nothing is.
pub(crate) async fn stat(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, dav: &Dav, url: &str) -> Result<Option<Entry>, CloudError> {
    let r = x.call(t, p, &|c| dav.propfind(c, url, 0), &|r: &CloudResponse| if r.status == 404 { None } else { status("looking at the folder", r) }).await?;
    if r.status == 404 {
        return Ok(None);
    }
    let entries = parse_multistatus(&r.body)?;
    Ok(entry_for(&entries, url).cloned())
}

/// What is at `url`, asked once (a connection test: no retries, no export).
pub(crate) async fn stat_once(t: &dyn CloudTransport, dav: &Dav, creds: &Credentials, url: &str) -> Result<Option<Entry>, CloudError> {
    let r = t.send(dav.propfind(creds, url, 0).timeout(Duration::from_secs(20))).await?;
    stat_answer(url, &r)
}

/// What the answer `r` to a `PROPFIND` of `url` (`Depth: 0`) says is there.
pub(crate) fn stat_answer(url: &str, r: &CloudResponse) -> Result<Option<Entry>, CloudError> {
    if r.status == 404 {
        return Ok(None);
    }
    if let Some(e) = status_at("looking at the folder", Some(url), r) {
        return Err(e);
    }
    if r.status != 207 {
        return Err(CloudError::Permanent("the address did not answer as a WebDAV server".into()));
    }
    let entries = parse_multistatus(&r.body)?;
    Ok(entry_for(&entries, url).cloned())
}

/// Make the folder and every folder above it that is missing.
async fn ensure_folder(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, dav: &Dav, segs: &[String]) -> Result<(), CloudError> {
    if segs.is_empty() {
        return Ok(());
    }
    if let Some(e) = stat(x, t, p, dav, &dav.url(segs, true)).await? {
        return if e.collection { Ok(()) } else { Err(CloudError::InvalidDestination("the folder's name is taken by a file".into())) };
    }
    for n in 1..=segs.len() {
        let url = dav.url(&segs[..n], true);
        // 405: it is there already.
        x.call(t, p, &|c| dav.req(c, Method::Mkcol, &url).timeout(Duration::from_secs(60)), &|r: &CloudResponse| if r.status == 405 { None } else { status("making the folder", r) })
            .await?;
    }
    Ok(())
}

/// `name` with ` (n)` before its extension.
pub(crate) fn numbered(name: &str, n: u32) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{} ({n}){}", &name[..i], &name[i..]),
        _ => format!("{name} ({n})"),
    }
}

/// The name the file gets: its own when free; with "keep both" the first
/// free ` (n)` one; with "fail" none, if its own is taken.
async fn free_name(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, dav: &Dav, segs: &[String], skip: u32) -> Result<String, CloudError> {
    let base = x.name.clone();
    for n in (1 + skip)..=100u32 {
        let candidate = if n == 1 { base.clone() } else { numbered(&base, n) };
        let mut path = segs.to_vec();
        path.push(candidate.clone());
        if stat(x, t, p, dav, &dav.url(&path, false)).await?.is_none() {
            return Ok(candidate);
        }
        if x.conflict == Conflict::Fail {
            return Err(CloudError::AlreadyExists);
        }
    }
    Err(CloudError::Permanent("a hundred files of that name are already there".into()))
}

/// How long one request carrying `len` bytes may take: generous, so a slow
/// link is not cut off, but bounded.
fn upload_timeout(len: u64) -> Duration {
    Duration::from_secs(120 + len / (128 * 1024))
}

pub(crate) async fn upload(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress) -> Result<Finished, CloudError> {
    // Nextcloud keeps an account's files under its user id, which need not
    // be the name signed in with (an email): asked once, and kept.
    if let (Target::Nextcloud { server, .. }, Credentials::WebDav { user_id: None, .. }) = (&x.target, &x.credentials) {
        let server = server.clone();
        let user = nextcloud_user(t, &server, &x.credentials).await?;
        let mut creds = x.credentials.clone();
        if let Credentials::WebDav { user_id, .. } = &mut creds {
            *user_id = Some(user.id);
        }
        x.renewed(p, creds);
    }
    let dav = Dav::of(&x.target, &x.credentials)?;
    let segs = folder_segments(x.target.folder().unwrap_or(""));
    ensure_folder(x, t, p, &dav, &segs).await?;
    let total = x.identity.size;
    let chunk = x.chunk(CHUNK.max(total.div_ceil(MAX_CHUNKS)));
    let (url, name) = if dav.nextcloud.is_some() && (total > chunk || matches!(x.session, UploadSession::Nextcloud { .. })) {
        chunked(x, t, p, &dav, &segs, chunk).await?
    } else {
        whole(x, t, p, &dav, &segs).await?
    };
    let e = stat(x, t, p, &dav, &url).await?.ok_or_else(|| CloudError::Mismatch("the server does not show the file it accepted".into()))?;
    let size = e.size.ok_or_else(|| CloudError::Mismatch("the server reported no size".into()))?;
    Ok(Finished { remote: RemoteFile { id: e.fileid.unwrap_or_else(|| href_path(&url)), name, size, checked_by: None }, hash: RemoteHash::None })
}

/// Best-effort removal of something VoltGet left on the server.
async fn remove(t: &dyn CloudTransport, dav: &Dav, c: &Credentials, url: &str) {
    match t.send(dav.req(c, Method::Delete, url).timeout(Duration::from_secs(30))).await {
        Ok(r) if r.ok() || r.status == 404 => {}
        Ok(r) => tracing::info!(status = r.status, "a temporary upload could not be removed from the WebDAV server"),
        Err(e) => tracing::info!(error = %crate::redact(&e.to_string()), "a temporary upload could not be removed from the WebDAV server"),
    }
}

/// The whole file to a temporary name, then moved to its own name.
async fn whole(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, dav: &Dav, segs: &[String]) -> Result<(String, String), CloudError> {
    let total = x.identity.size;
    // A generic server cannot continue an upload: whatever an earlier
    // attempt left goes, and this one starts again.
    if let UploadSession::WebDav { temp_url } = &x.session {
        let old = temp_url.clone();
        remove(t, dav, &x.credentials, &old).await;
    }
    let mut temp_segs = segs.to_vec();
    temp_segs.push(format!(".voltget-{:016x}.part", rand::random::<u64>()));
    let temp_url = dav.url(&temp_segs, false);
    x.session = UploadSession::WebDav { temp_url: temp_url.clone() };
    x.committed = 0;
    p.committed(0, &x.session);
    let path = x.path.clone();
    let sent = x
        .call(
            t,
            p,
            &|c| dav.req(c, Method::Put, &temp_url).header("Content-Type", "application/octet-stream").file_part(&path, 0, total).timeout(upload_timeout(total)),
            &classify("sending the file"),
        )
        .await;
    if let Err(e) = sent {
        remove(t, dav, &x.credentials, &temp_url).await;
        x.session = UploadSession::None;
        return Err(e);
    }
    x.pace(total).await?;
    let mut skip = 0;
    if x.overwrite {
        // The user chose to replace a file of that name: one MOVE with
        // `Overwrite: T`, which the server does as one step.
        let name = x.name.clone();
        let mut final_segs = segs.to_vec();
        final_segs.push(name.clone());
        let dest = dav.url(&final_segs, false);
        let moved = x
            .call(t, p, &|c| dav.req(c, Method::Move, &temp_url).header("Destination", dest.clone()).header("Overwrite", "T").timeout(Duration::from_secs(300)), &classify("naming the file"))
            .await;
        if let Err(e) = moved {
            remove(t, dav, &x.credentials, &temp_url).await;
            x.session = UploadSession::None;
            return Err(e);
        }
        x.session = UploadSession::None;
        x.committed = total;
        p.committed(total, &x.session);
        return Ok((dest, name));
    }
    loop {
        let name = match free_name(x, t, p, dav, segs, skip).await {
            Ok(n) => n,
            Err(e) => {
                remove(t, dav, &x.credentials, &temp_url).await;
                x.session = UploadSession::None;
                return Err(e);
            }
        };
        let mut final_segs = segs.to_vec();
        final_segs.push(name.clone());
        let dest = dav.url(&final_segs, false);
        let r = x
            .call(
                t,
                p,
                &|c| dav.req(c, Method::Move, &temp_url).header("Destination", dest.clone()).header("Overwrite", "F").timeout(Duration::from_secs(300)),
                &|r: &CloudResponse| if r.status == 412 { None } else { status("naming the file", r) },
            )
            .await?;
        if r.status == 412 && x.conflict == Conflict::KeepBoth && skip < 5 {
            // Someone else took the name since it was looked at.
            skip += 1;
            continue;
        }
        if r.status == 412 {
            remove(t, dav, &x.credentials, &temp_url).await;
            x.session = UploadSession::None;
            return Err(CloudError::AlreadyExists);
        }
        x.session = UploadSession::None;
        x.committed = total;
        p.committed(total, &x.session);
        return Ok((dest, name));
    }
}

/// Nextcloud's chunked upload (v2), continued from the chunks the server has.
async fn chunked(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, dav: &Dav, segs: &[String], chunk: u64) -> Result<(String, String), CloudError> {
    let (server, user) = dav.nextcloud.clone().ok_or_else(|| CloudError::NotConfigured("not a Nextcloud server".into()))?;
    let total = x.identity.size;
    // Where an earlier attempt got to, as the server sees it.
    let mut resumed = None;
    if let UploadSession::Nextcloud { upload_dir, destination, chunk_size } = x.session.clone() {
        if same_origin(&upload_dir, &dav.origin) && same_origin(&destination, &dav.origin) {
            let r = x.call(t, p, &|c| dav.propfind(c, &format!("{upload_dir}/"), 1), &|r: &CloudResponse| if r.status == 404 { None } else { status("looking at the upload", r) }).await?;
            if r.status == 404 {
                tracing::info!("Nextcloud no longer has the upload's chunks (they are kept a day); starting again");
            } else {
                let entries = parse_multistatus(&r.body)?;
                let have = contiguous(&entries, chunk_size, total);
                resumed = Some((upload_dir, destination, chunk_size, have));
            }
        }
    }
    let (upload_dir, destination, chunk, have) = match resumed {
        Some(r) => r,
        None => {
            let name = if x.overwrite { x.name.clone() } else { free_name(x, t, p, dav, segs, 0).await? };
            let mut final_segs = segs.to_vec();
            final_segs.push(name);
            let destination = dav.url(&final_segs, false);
            let upload_dir = format!("{server}/remote.php/dav/uploads/{}/voltget-{:016x}{:08x}", seg(&user), rand::random::<u64>(), rand::random::<u32>());
            x.call(t, p, &|c| dav.req(c, Method::Mkcol, &format!("{upload_dir}/")).header("Destination", destination.clone()).timeout(Duration::from_secs(60)), &classify("starting the upload"))
                .await?;
            x.session = UploadSession::Nextcloud { upload_dir: upload_dir.clone(), destination: destination.clone(), chunk_size: chunk };
            x.committed = 0;
            p.committed(0, &x.session);
            (upload_dir, destination, chunk, 0)
        }
    };
    x.session = UploadSession::Nextcloud { upload_dir: upload_dir.clone(), destination: destination.clone(), chunk_size: chunk };
    let mut offset = have.min(total);
    x.committed = offset;
    p.committed(offset, &x.session);
    let path = x.path.clone();
    while offset < total {
        let len = chunk.min(total - offset);
        let n = offset / chunk + 1;
        let url = format!("{upload_dir}/{n:05}");
        let dest = destination.clone();
        x.call(
            t,
            p,
            &|c| {
                dav.req(c, Method::Put, &url)
                    .header("Destination", dest.clone())
                    .header("OC-Total-Length", total.to_string())
                    .header("Content-Type", "application/octet-stream")
                    .file_part(&path, offset, len)
                    .timeout(upload_timeout(len))
            },
            &|r: &CloudResponse| {
                if r.status == 404 {
                    return Some(CloudError::Temporary("the upload's chunks expired on the server".into()));
                }
                status("sending a chunk", r)
            },
        )
        .await?;
        offset += len;
        x.committed = offset;
        p.committed(offset, &x.session);
        x.pace(len).await?;
    }
    // Assemble. The file's name was free when the upload began; if it has
    // been taken since, "keep both" moves it to the next free one.
    let mut dest = destination;
    let overwrite = if x.overwrite { "T" } else { "F" };
    for attempt in 0..5u32 {
        let target = dest.clone();
        let r = x
            .call(
                t,
                p,
                &|c| {
                    dav.req(c, Method::Move, &format!("{upload_dir}/.file"))
                        .header("Destination", target.clone())
                        .header("OC-Total-Length", total.to_string())
                        .header("Overwrite", overwrite)
                        .timeout(Duration::from_secs(600) + upload_timeout(total) / 8)
                },
                &|r: &CloudResponse| if r.status == 412 { None } else { status("finishing the upload", r) },
            )
            .await?;
        if r.status != 412 {
            x.session = UploadSession::None;
            x.committed = total;
            p.committed(total, &x.session);
            let name = urlencoding::decode(dest.rsplit('/').next().unwrap_or_default()).map(|c| c.into_owned()).unwrap_or_default();
            return Ok((dest, name));
        }
        if x.conflict == Conflict::Fail {
            remove(t, dav, &x.credentials, &format!("{upload_dir}/")).await;
            x.session = UploadSession::None;
            return Err(CloudError::AlreadyExists);
        }
        let name = free_name(x, t, p, dav, segs, attempt + 1).await?;
        let mut final_segs = segs.to_vec();
        final_segs.push(name);
        dest = dav.url(&final_segs, false);
    }
    Err(CloudError::Permanent("the server kept refusing the file's name".into()))
}

/// Bytes held by the chunks `1, 2, …` that are all there and whole: where
/// the upload goes on from. A chunk of the wrong size is sent again.
fn contiguous(entries: &[Entry], chunk: u64, total: u64) -> u64 {
    let mut sizes = std::collections::BTreeMap::new();
    for e in entries.iter().filter(|e| !e.collection) {
        let name = href_path(&e.href);
        if let Some(n) = name.rsplit('/').next().and_then(|n| n.parse::<u64>().ok()) {
            sizes.insert(n, e.size.unwrap_or(0));
        }
    }
    let mut have = 0u64;
    for n in 1.. {
        let want = chunk.min(total.saturating_sub(have));
        if want == 0 || sizes.get(&n) != Some(&want) {
            break;
        }
        have += want;
    }
    have
}

/// Give up an upload that will not be finished: its chunks (Nextcloud) or
/// its temporary file (generic WebDAV). Best effort.
pub async fn abort(t: &dyn CloudTransport, target: &Target, creds: &Credentials, session: &UploadSession) -> Result<(), CloudError> {
    let dav = Dav::of(target, creds)?;
    let url = match session {
        UploadSession::Nextcloud { upload_dir, .. } => format!("{upload_dir}/"),
        UploadSession::WebDav { temp_url } => temp_url.clone(),
        _ => return Ok(()),
    };
    if !same_origin(&url, &dav.origin) {
        return Ok(());
    }
    let r = t.send(dav.req(creds, Method::Delete, &url).timeout(Duration::from_secs(30))).await?;
    match status("removing the unfinished upload", &r) {
        None => Ok(()),
        Some(CloudError::InvalidDestination(_)) => Ok(()),
        Some(e) => Err(e),
    }
}

// ── Nextcloud: sign-in and account ──────────────────────────────────────

/// A Nextcloud Login Flow v2 under way. `poll_token` lets whoever holds it
/// collect the app password, so it is never shown or logged.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginFlow {
    /// The page the user signs in on, in their browser.
    pub login: String,
    pub poll_endpoint: String,
    pub poll_token: String,
}

impl std::fmt::Debug for LoginFlow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginFlow").field("login", &crate::redact(&self.login)).finish_non_exhaustive()
    }
}

/// What a poll of a Login Flow found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginPoll {
    Pending,
    /// Signed in: an app password made for VoltGet.
    Done(Credentials),
}

/// Start Nextcloud's Login Flow v2 on `server`. The pages it names must be
/// the server's own: a poll token sent anywhere else could be used to
/// collect the app password.
pub async fn login_start(t: &dyn CloudTransport, server: &str) -> Result<LoginFlow, CloudError> {
    check_address(server).map_err(|why| CloudError::InvalidDestination(why.into()))?;
    let server = server.trim().trim_end_matches('/');
    let origin = origin_of(server).ok_or_else(|| CloudError::InvalidDestination("the server is not an address".into()))?;
    let r = t.send(CloudRequest::new(Method::Post, format!("{server}/index.php/login/v2")).header("Accept", "application/json").timeout(Duration::from_secs(30))).await?;
    if let Some(e) = status("starting the sign-in", &r) {
        return Err(match e {
            CloudError::InvalidDestination(_) => CloudError::InvalidDestination("this address is not a Nextcloud server (it offers no sign-in there)".into()),
            e => e,
        });
    }
    let v: serde_json::Value = r.json("the sign-in")?;
    let s = |p: &str| v.pointer(p).and_then(|x| x.as_str()).map(str::to_string);
    let (Some(login), Some(poll_endpoint), Some(poll_token)) = (s("/login"), s("/poll/endpoint"), s("/poll/token")) else {
        return Err(CloudError::Permanent("this address did not answer as a Nextcloud server".into()));
    };
    if !same_origin(&poll_endpoint, &origin) || !login.starts_with("https://") {
        return Err(CloudError::Permanent("the server named a sign-in page at another address; VoltGet does not follow it".into()));
    }
    if !openable_page(&login) {
        return Err(CloudError::Permanent("the server named a sign-in page VoltGet cannot open safely".into()));
    }
    Ok(LoginFlow { login, poll_endpoint, poll_token })
}

/// Whether a server-named page may be handed to Windows' shell to open in
/// the browser: `https://`, a host, no login in it, and nothing that could
/// end the address on the browser's command line (a space, a quote, a
/// control character, any character outside printable ASCII or one an
/// address never holds unescaped). A real page's address is already
/// percent-escaped (audit run 3).
pub fn openable_page(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    url.len() <= 4096
        && !authority.is_empty()
        && !authority.contains('@')
        && url.chars().all(|c| c.is_ascii_graphic() && !"\"<>\\^`{|}".contains(c))
        && url.parse::<http::Uri>().is_ok_and(|u| u.host().is_some_and(|h| !h.is_empty()))
}

/// Ask once whether the user finished signing in.
pub async fn login_poll(t: &dyn CloudTransport, server: &str, flow: &LoginFlow) -> Result<LoginPoll, CloudError> {
    let origin = origin_of(server).ok_or_else(|| CloudError::InvalidDestination("the server is not an address".into()))?;
    if !same_origin(&flow.poll_endpoint, &origin) {
        return Err(CloudError::Permanent("the sign-in's address is not the server's".into()));
    }
    let r = t.send(CloudRequest::new(Method::Post, &flow.poll_endpoint).form(&[("token", flow.poll_token.as_str())]).timeout(Duration::from_secs(30))).await?;
    if r.status == 404 {
        return Ok(LoginPoll::Pending);
    }
    if let Some(e) = status("the sign-in", &r) {
        return Err(e);
    }
    let v: serde_json::Value = r.json("the sign-in")?;
    let s = |p: &str| v.pointer(p).and_then(|x| x.as_str()).map(str::to_string);
    let (Some(answered), Some(username), Some(password)) = (s("/server"), s("/loginName"), s("/appPassword")) else {
        return Err(CloudError::Permanent("the server's sign-in answer was not understood".into()));
    };
    if origin_of(&answered).as_deref() != Some(origin.as_str()) {
        return Err(CloudError::Permanent("the server said it lives at another address; enter that address and sign in again".into()));
    }
    Ok(LoginPoll::Done(Credentials::WebDav { username, password, user_id: None, issued: true }))
}

/// Who signs in, as Nextcloud's account API says (OCS): the user id its
/// files live under, a name to show, and the quota.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextcloudUser {
    pub id: String,
    pub display: Option<String>,
    pub email: Option<String>,
    pub quota_used: Option<u64>,
    /// Negative or absent: unlimited.
    pub quota_total: Option<u64>,
}

pub async fn nextcloud_user(t: &dyn CloudTransport, server: &str, creds: &Credentials) -> Result<NextcloudUser, CloudError> {
    let Credentials::WebDav { username, password, .. } = creds else { return Err(CloudError::AuthRequired) };
    let server = server.trim().trim_end_matches('/');
    let r = t
        .send(CloudRequest::new(Method::Get, format!("{server}/ocs/v2.php/cloud/user?format=json")).header("OCS-APIRequest", "true").header("Accept", "application/json").basic(username, password).timeout(Duration::from_secs(30)))
        .await?;
    if let Some(e) = status("reading the account", &r) {
        return Err(match e {
            CloudError::InvalidDestination(_) if r.status == 404 => CloudError::InvalidDestination("this address is not a Nextcloud server".into()),
            e => e,
        });
    }
    let v: serde_json::Value = r.json("the account")?;
    let d = v.pointer("/ocs/data").ok_or_else(|| CloudError::Permanent("the server's account answer was not understood".into()))?;
    let id = d.get("id").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).ok_or_else(|| CloudError::Permanent("the server named no account".into()))?.to_string();
    let text = |k: &str| d.get(k).and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let num = |k: &str| d.pointer(&format!("/quota/{k}")).and_then(|x| x.as_i64()).filter(|n| *n >= 0).map(|n| n as u64);
    Ok(NextcloudUser { id, display: text("display-name").or_else(|| text("displayname")), email: text("email"), quota_used: num("used"), quota_total: num("total") })
}

/// The path segments that begin Nextcloud's own pages and APIs, never part
/// of where it is installed.
const NEXTCLOUD_PAGES: [&str; 8] = ["index.php", "remote.php", "public.php", "status.php", "ocs", "apps", "login", "settings"];

/// The address of the Nextcloud an address in it belongs to: `https`, the
/// host and port as typed, and the folder it is installed under, with no
/// page, query or fragment (`https://h/nc/index.php/apps/files/?dir=/` →
/// `https://h/nc`), so an address copied from the browser can be used.
/// `None` for anything that is not an `https` address, or holds a user
/// name (refused by [`check_address`] with its own reason).
pub fn nextcloud_base(address: &str) -> Option<String> {
    let a = address.trim();
    let a = &a[..a.find(['?', '#']).unwrap_or(a.len())];
    let u: ::http::Uri = a.parse().ok()?;
    if u.scheme_str() != Some("https") {
        return None;
    }
    let authority = u.authority()?;
    if authority.as_str().contains('@') || authority.host().is_empty() {
        return None;
    }
    let mut base = format!("https://{}", authority.as_str());
    for s in u.path().split('/').filter(|s| !s.is_empty()) {
        if NEXTCLOUD_PAGES.contains(&s.to_ascii_lowercase().as_str()) {
            break;
        }
        base.push('/');
        base.push_str(s);
    }
    Some(base)
}

/// A Nextcloud address typed for a destination not yet saved, as it is to
/// be used: its [`nextcloud_base`] when what was typed holds one of
/// Nextcloud's pages, a query or a fragment (none of which could ever have
/// worked); `None` when it is to be kept exactly as typed.
pub fn nextcloud_server(address: &str) -> Option<String> {
    let base = nextcloud_base(address)?;
    (base != address.trim().trim_end_matches('/')).then_some(base)
}

/// Whether `base` is a Nextcloud (or ownCloud) server, as its public
/// `status.php` says. Asked with no credentials, at `base`'s own origin,
/// following nothing, with a small answer and a short time; anything else
/// than its answer is "no".
pub async fn is_nextcloud(t: &dyn CloudTransport, base: &str) -> bool {
    let url = format!("{}/status.php", base.trim().trim_end_matches('/'));
    if check_address(&url).is_err() {
        return false;
    }
    let req = CloudRequest::new(Method::Get, url).header("Accept", "application/json").timeout(Duration::from_secs(10)).answer_limit(16 * 1024);
    let Ok(r) = t.send(req).await else { return false };
    if r.status != 200 || r.body.len() > 16 * 1024 {
        return false;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&r.body) else { return false };
    let product = v.get("productname").and_then(|p| p.as_str()).unwrap_or_default().to_ascii_lowercase();
    v.get("installed").and_then(|i| i.as_bool()) == Some(true) && (product.contains("nextcloud") || product.contains("owncloud"))
}

/// The WebDAV folder of this account on the Nextcloud an address belongs
/// to (`https://h/nc/remote.php/dav/files/{user id}/`), when that address
/// is in a Nextcloud: its `status.php` says so (no credentials), then its
/// account API names the user id (the password goes to the same origin it
/// was typed for, and nowhere else). `Ok(None)`: not a Nextcloud, or it
/// would not say; a refused password is [`CloudError::AuthRequired`].
pub async fn nextcloud_folder(t: &dyn CloudTransport, address: &str, creds: &Credentials) -> Result<Option<String>, CloudError> {
    let Some(base) = nextcloud_base(address) else { return Ok(None) };
    if origin_of(&base).is_none() || origin_of(&base) != origin_of(address) {
        return Ok(None);
    }
    if !is_nextcloud(t, &base).await {
        return Ok(None);
    }
    let user = match nextcloud_user(t, &base, creds).await {
        Ok(u) => u,
        Err(CloudError::AuthRequired) => return Err(CloudError::AuthRequired),
        Err(_) => return Ok(None),
    };
    let folder = format!("{base}/remote.php/dav/files/{}/", seg(&user.id));
    Ok(check_address(&folder).is_ok().then_some(folder))
}

/// Delete the app password VoltGet's sign-in made, when a destination goes.
/// `Ok(false)`: the password was the user's own, so it is left alone.
pub async fn revoke_app_password(t: &dyn CloudTransport, server: &str, creds: &Credentials) -> Result<bool, CloudError> {
    let Credentials::WebDav { username, password, issued: true, .. } = creds else { return Ok(false) };
    let server = server.trim().trim_end_matches('/');
    let r = t.send(CloudRequest::new(Method::Delete, format!("{server}/ocs/v2.php/core/apppassword")).header("OCS-APIRequest", "true").basic(username, password).timeout(Duration::from_secs(30))).await?;
    match r.status {
        s if (200..300).contains(&s) => Ok(true),
        // Already gone.
        401 => Ok(true),
        s if s >= 500 => Err(CloudError::Temporary(format!("removing the app password: the server answered {s}"))),
        s => Err(CloudError::Permanent(format!("removing the app password: the server answered {s}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_must_be_https_with_no_user_name_query_or_fragment() {
        assert!(check_address("https://cloud.example.com").is_ok());
        assert!(check_address("https://nas.local:8443/remote.php/webdav/").is_ok());
        assert!(check_address("http://cloud.example.com").is_err());
        assert!(check_address("https://ana:pw@cloud.example.com").is_err());
        assert!(check_address("https://cloud.example.com/?x=1").is_err());
        assert!(check_address("https://cloud.example.com/#x").is_err());
        assert!(check_address("cloud.example.com").is_err());
        assert!(check_address("ftp://cloud.example.com").is_err());
    }

    #[test]
    fn the_password_goes_only_to_the_servers_own_origin() {
        let target = Target::WebDav { endpoint: "https://Dav.Example.com/files".into(), folder: String::new(), private_network: false };
        let creds = Credentials::WebDav { username: "ana".into(), password: "SECRET".into(), user_id: None, issued: false };
        let dav = Dav::of(&target, &creds).unwrap();
        assert_eq!(dav.root, "https://Dav.Example.com/files/");
        let signed = |url: &str| dav.req(&creds, Method::Get, url).headers.iter().any(|(k, _)| k == "Authorization");
        assert!(signed("https://dav.example.com/files/a.bin"));
        assert!(signed("https://dav.example.com:443/other"), "same origin, port written out");
        assert!(!signed("https://dav.example.com:8443/files/a.bin"), "another port");
        assert!(!signed("https://evil.example/files/a.bin"), "another host");
        assert!(!signed("http://dav.example.com/files/a.bin"), "plain http");
        assert!(!format!("{:?}", dav.req(&creds, Method::Get, "https://dav.example.com/files/a")).contains("SECRET"));
    }

    #[test]
    fn nextcloud_paths_use_the_user_id_and_encode_every_segment() {
        let target = Target::Nextcloud { server: "https://cloud.example.com/nc/".into(), folder: "Exports".into(), private_network: false };
        let creds = Credentials::WebDav { username: "ana@example.org".into(), password: "p".into(), user_id: Some("ana id".into()), issued: true };
        let dav = Dav::of(&target, &creds).unwrap();
        assert_eq!(dav.root, "https://cloud.example.com/nc/remote.php/dav/files/ana%20id/");
        assert_eq!(dav.url(&["Résumé #1".into(), "a?b.zip".into()], false), "https://cloud.example.com/nc/remote.php/dav/files/ana%20id/R%C3%A9sum%C3%A9%20%231/a%3Fb.zip");
        assert_eq!(folder_segments("/a\\b/./c/"), vec!["a", "b", "c"]);
    }

    #[test]
    fn a_multistatus_is_read_for_what_each_propstat_vouched_for() {
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns" xmlns:s="http://sabredav.org/ns">
 <d:response><d:href>/remote.php/dav/files/ana/Exports/</d:href>
  <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><oc:permissions>RGDNVCK</oc:permissions><d:quota-available-bytes>1073741824</d:quota-available-bytes></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  <d:propstat><d:prop><d:getcontentlength/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat>
 </d:response>
 <d:response><d:href>/remote.php/dav/files/ana/Exports/R%C3%A9sum%C3%A9.pdf</d:href>
  <d:propstat><d:prop><d:resourcetype/><d:getcontentlength>12345</d:getcontentlength><d:getetag>&quot;abc&quot;</d:getetag><oc:fileid>42</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
 </d:response>
 <d:response><d:href>/dav/shared/</d:href>
  <d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:current-user-privilege-set><d:privilege><d:read/></d:privilege></d:current-user-privilege-set></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
 </d:response>
</d:multistatus>"#;
        let e = parse_multistatus(xml.as_bytes()).unwrap();
        assert_eq!(e.len(), 3);
        assert!(e[0].collection && e[0].size.is_none() && e[0].may_add() == Some(true) && e[0].quota_available == Some(1 << 30));
        assert_eq!((e[1].size, e[1].etag.as_deref(), e[1].fileid.as_deref(), e[1].collection), (Some(12345), Some("\"abc\""), Some("42"), false));
        assert_eq!(href_path(&e[1].href), "/remote.php/dav/files/ana/Exports/Résumé.pdf");
        assert_eq!(e[2].privileges.as_deref(), Some(&["read".to_string()][..]));
        assert_eq!(e[2].may_add(), Some(false), "read only");
        assert_eq!(Entry::default().may_add(), None, "nothing said either way");
    }

    #[test]
    fn a_doctype_or_an_unknown_entity_is_refused() {
        let xxe = r#"<?xml version="1.0"?><!DOCTYPE d [<!ENTITY x SYSTEM "file:///C:/Windows/win.ini">]><d:multistatus xmlns:d="DAV:"><d:response><d:href>&x;</d:href></d:response></d:multistatus>"#;
        assert!(parse_multistatus(xxe.as_bytes()).is_err());
        let unknown = r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>&x;</d:href></d:response></d:multistatus>"#;
        assert!(parse_multistatus(unknown.as_bytes()).is_err());
        assert!(parse_multistatus(b"<d:multistatus xmlns:d=\"DAV:\"><d:response>").is_err(), "unclosed");
    }

    #[test]
    fn the_chunks_the_server_has_are_counted_only_while_whole_and_in_order() {
        let chunk = |n: u64, size: u64| Entry { href: format!("/remote.php/dav/uploads/ana/voltget-1/{n:05}"), size: Some(size), ..Default::default() };
        let dir = Entry { href: "/remote.php/dav/uploads/ana/voltget-1/".into(), collection: true, ..Default::default() };
        let c = 10;
        assert_eq!(contiguous(&[dir.clone(), chunk(1, 10), chunk(2, 10), chunk(4, 10)], c, 45), 20, "a gap stops it");
        assert_eq!(contiguous(&[dir.clone(), chunk(1, 10), chunk(2, 7)], c, 45), 10, "a short chunk is sent again");
        assert_eq!(contiguous(&[dir.clone(), chunk(1, 10), chunk(2, 10), chunk(3, 10), chunk(4, 10), chunk(5, 5)], c, 45), 45, "all there");
        assert_eq!(contiguous(&[dir], c, 45), 0);
    }

    fn moved(status: u16, location: Option<&str>) -> CloudResponse {
        let mut r = CloudResponse { status, ..Default::default() };
        if let Some(l) = location {
            r.headers.insert("location".into(), l.into());
        }
        r
    }

    #[test]
    fn a_redirect_is_placed_and_classified_without_its_query_fragment_or_user_name() {
        let at = Some("https://dav.example.com/files/");
        let to = |loc: &str| redirect_target(at, &moved(302, Some(loc))).unwrap_or_else(|| panic!("{loc}"));
        let r = to("/remote.php/dav/?token=abc#x");
        assert_eq!(r.address().as_deref(), Some("https://dav.example.com/remote.php/dav/"), "rooted, the query and fragment dropped");
        assert!(r.same_origin && r.https && r.adoptable());
        assert_eq!(to("sub/").address().as_deref(), Some("https://dav.example.com/files/sub/"), "relative to the request's folder");
        let r = to("https://DAV.Example.com:443/files");
        assert_eq!(r.address().as_deref(), Some("https://dav.example.com/files"), "the host's case and the scheme's own port");
        assert!(r.adoptable());
        let r = to("https://dav.example.com:8443/files/");
        assert_eq!(r.origin.as_deref(), Some("https://dav.example.com:8443"));
        assert!(!r.same_origin && !r.adoptable(), "another port is another origin");
        let r = to("https://evil.example/files/?sig=1");
        assert_eq!(r.address().as_deref(), Some("https://evil.example/files/"));
        assert!(!r.same_origin && !r.adoptable());
        let r = to("http://dav.example.com/files/");
        assert!(!r.https && !r.same_origin && !r.adoptable(), "plain HTTP is never used");
        let r = to("//evil.example/x");
        assert_eq!(r.origin.as_deref(), Some("https://evil.example"), "protocol-relative, placed on the request's scheme");
        assert!(!r.adoptable());
        let r = to("https://ana:pw@dav.example.com/files/");
        assert!(r.userinfo && !r.adoptable());
        assert!(!r.address().unwrap().contains("ana") && !r.address().unwrap().contains("pw"), "the server's user name is never shown");
        assert_eq!(redirect_target(at, &moved(302, None)), None, "no Location");
        assert_eq!(redirect_target(at, &moved(302, Some("  "))), None);
        assert_eq!(redirect_target(at, &moved(200, Some("/x"))), None, "not a redirect");
        // Without the request's address only a rooted path can be placed.
        let r = redirect_target(None, &moved(301, Some("/dav/"))).unwrap();
        assert!(!r.adoptable(), "not placed, so never used");
        assert_eq!((r.origin.as_deref(), r.path.as_str()), (None, "/dav/"));
        assert_eq!(redirect_target(None, &moved(301, Some("dav/"))), None);
    }

    #[test]
    fn a_redirect_message_names_the_place_and_survives_redaction() {
        let at = Some("https://dav.example.com/files/");
        let m = moved_message(at, &moved(302, Some("https://evil.example/remote/dav/?token=SECRET#frag")));
        let shown = crate::redact(&format!("asking the server: {m}"));
        assert!(shown.contains("https://evil.example") && shown.contains("/remote/dav/"), "{shown}");
        assert!(!shown.contains("SECRET") && !shown.contains("frag"), "{shown}");
        assert!(shown.contains("another server") && shown.contains("password was not sent there"), "{shown}");
        let m = crate::redact(&moved_message(at, &moved(301, Some("/remote.php/dav/"))));
        assert!(m.contains("the path /remote.php/dav/ on https://dav.example.com;") && m.contains("enter that address instead"), "{m}");
        let m = moved_message(at, &moved(301, Some("http://dav.example.com/files/")));
        assert!(m.contains("not https://") && m.contains("did not go there"), "{m}");
        let m = moved_message(at, &moved(301, Some("https://ana:pw@dav.example.com/x")));
        assert!(!m.contains("ana") && !m.contains("pw@"), "{m}");
        assert!(moved_message(at, &moved(302, None)).contains("without saying which"));
        // Every WebDAV status says the same, named.
        let Some(CloudError::InvalidDestination(m)) = status("sending the file", &moved(308, Some("https://other.example/dav/?x=1"))) else { panic!("a redirect is an unusable destination") };
        let m = crate::redact(&m);
        assert!(m.starts_with("sending the file: ") && m.contains("https://other.example") && m.contains("/dav/") && !m.contains("x=1"), "{m}");
    }

    #[test]
    fn a_nextcloud_address_from_the_browser_is_cut_to_the_server() {
        assert_eq!(nextcloud_base("https://h.example/nextcloud/index.php/apps/files/?dir=/").as_deref(), Some("https://h.example/nextcloud"));
        assert_eq!(nextcloud_base("https://h.example/nc/remote.php/dav/files/ana/").as_deref(), Some("https://h.example/nc"));
        assert_eq!(nextcloud_base("https://h.example:8443/apps/files/#x").as_deref(), Some("https://h.example:8443"));
        assert_eq!(nextcloud_base(" https://h.example/ ").as_deref(), Some("https://h.example"));
        assert_eq!(nextcloud_base("http://h.example/nextcloud"), None, "plain HTTP stays refused");
        assert_eq!(nextcloud_base("https://ana:pw@h.example/"), None, "a user name in the address stays refused");
        // Only an address that could never have worked is changed.
        assert_eq!(nextcloud_server("https://h.example/nextcloud/"), None);
        assert_eq!(nextcloud_server("https://h.example"), None);
        assert_eq!(nextcloud_server("https://h.example/nextcloud/index.php/login").as_deref(), Some("https://h.example/nextcloud"));
        assert_eq!(nextcloud_server("https://h.example/?x=1").as_deref(), Some("https://h.example"));
    }

    #[test]
    fn a_taken_name_is_numbered_before_its_extension() {
        assert_eq!(numbered("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(numbered("video.mp4", 3), "video (3).mp4");
        assert_eq!(numbered(".hidden", 2), ".hidden (2)");
        assert_eq!(numbered("README", 2), "README (2)");
    }
}
