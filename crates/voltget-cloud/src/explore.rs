// SPDX-License-Identifier: AGPL-3.0-only
//! The File Explorer's WebDAV: what is in a Nextcloud or WebDAV account,
//! and the changes a person makes to it from VoltGet.
//!
//! Built on [`crate::webdav`]: every request is made by its `Dav`, so the
//! password goes over TLS to the origin the user typed and nowhere else, no
//! redirect is followed (one is named to the user: its scheme, host, port and
//! path, never its query), and answers are read with the same safe XML
//! reader (no `DOCTYPE`, no entities, bounded depth and size).
//!
//! What it adds, and the rules it keeps:
//!
//! * **Paths are segments.** An item is named by its segments under the
//!   account's WebDAV root (a generic server's collection; Nextcloud's
//!   `remote.php/dav/files/{user id}/`). Nothing goes above that root. Every
//!   segment is checked ([`check_name`]): never empty, `.` or `..`, never a
//!   `/`, `\` or control character, at most 255 bytes.
//! * **The server's answer is confined.** A listing shows only what is the
//!   folder asked for plus one segment; an `href` anywhere else (another
//!   folder, a climb out with `..`, a name VoltGet cannot use) is dropped and
//!   counted ([`Listing::hidden`]), never shown or acted on.
//! * **Nothing is overwritten unasked.** `MKCOL` fails on a taken name and
//!   `MOVE` is sent with `Overwrite: F`; a `412` is "the name is taken".
//! * **A partial delete is told as one.** A `207` to a `DELETE` names the
//!   members the server would not remove; they are reported, not hidden.
//! * **One request per change, no silent retries.** A change whose answer
//!   was lost is not sent again behind the user's back (a `MOVE` sent twice
//!   would report "not found" for a move that worked); reads are retried
//!   once after a network failure.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method, TransportError};
use crate::webdav::{self, href_path, parse_multistatus_max, Dav, Entry};
use crate::{CloudError, Credentials, Target};

/// The longest name a segment may have, in bytes (what common file systems
/// and Nextcloud take).
pub const MAX_NAME_BYTES: usize = 255;
/// The deepest a path may go.
pub const MAX_DEPTH: usize = 64;
/// The most entries a folder listing is read for.
pub const MAX_LISTING: usize = 50_000;
/// The most bytes of a folder listing read: about 600 bytes an entry.
pub const LISTING_BYTES: u64 = 32 * 1024 * 1024;
/// The most results a search returns.
pub const MAX_SEARCH: usize = 500;

/// What a listing asks for: the export's properties, and what a person
/// browsing wants to see (when changed, its type, a folder's size, the
/// checksums a client recorded).
const LIST_BODY: &str = concat!(
    r#"<?xml version="1.0" encoding="utf-8"?>"#,
    r#"<d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop>"#,
    r#"<d:resourcetype/><d:getcontentlength/><d:getetag/><d:getlastmodified/><d:getcontenttype/>"#,
    r#"<d:current-user-privilege-set/><d:quota-available-bytes/><d:quota-used-bytes/>"#,
    r#"<oc:fileid/><oc:permissions/><oc:size/><oc:checksums/>"#,
    r#"</d:prop></d:propfind>"#
);

/// Why an explorer action did not happen, as the window says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The server refused the account: sign in again.
    AuthRequired,
    /// It is not there (any more).
    NotFound,
    /// The server does not allow this account to do it.
    Forbidden,
    /// Something of that name is already there.
    AlreadyExists,
    /// The folder it would go in is not there.
    ParentMissing,
    /// The server holds a lock on it.
    Locked,
    QuotaExceeded,
    /// Not a name VoltGet can use there.
    InvalidName,
    /// The server does not offer this.
    Unsupported,
    /// The server could not be reached, or answered with an error that may
    /// pass.
    Offline,
    RateLimited,
    /// The server's certificate was refused.
    Untrusted,
    /// More than VoltGet reads at once (a folder of too many items).
    TooLarge,
    Cancelled,
    /// Anything else, with the server's reason.
    Failed,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::AuthRequired => "auth_required",
            ErrorCode::NotFound => "not_found",
            ErrorCode::Forbidden => "forbidden",
            ErrorCode::AlreadyExists => "already_exists",
            ErrorCode::ParentMissing => "parent_missing",
            ErrorCode::Locked => "locked",
            ErrorCode::QuotaExceeded => "quota_exceeded",
            ErrorCode::InvalidName => "invalid_name",
            ErrorCode::Unsupported => "unsupported",
            ErrorCode::Offline => "offline",
            ErrorCode::RateLimited => "rate_limited",
            ErrorCode::Untrusted => "untrusted",
            ErrorCode::TooLarge => "too_large",
            ErrorCode::Cancelled => "cancelled",
            ErrorCode::Failed => "failed",
        }
    }
}

/// An explorer action that did not happen, and why. The message is
/// redacted: it never holds a credential or a full URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct ExploreError {
    pub code: ErrorCode,
    pub message: String,
}

impl ExploreError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: crate::redact(&message.into()) }
    }
}

impl From<CloudError> for ExploreError {
    fn from(e: CloudError) -> Self {
        let code = match &e {
            CloudError::AuthRequired => ErrorCode::AuthRequired,
            CloudError::QuotaExceeded => ErrorCode::QuotaExceeded,
            CloudError::RateLimited { .. } => ErrorCode::RateLimited,
            CloudError::AlreadyExists => ErrorCode::AlreadyExists,
            CloudError::Untrusted(_) => ErrorCode::Untrusted,
            CloudError::Cancelled => ErrorCode::Cancelled,
            CloudError::Temporary(_) => ErrorCode::Offline,
            CloudError::TooLarge { .. } => ErrorCode::TooLarge,
            // `webdav::status`'s own words for a 403: refused, not missing.
            CloudError::InvalidDestination(m) if m.contains("does not allow") => ErrorCode::Forbidden,
            CloudError::InvalidDestination(_) => ErrorCode::NotFound,
            _ => ErrorCode::Failed,
        };
        ExploreError::new(code, e.to_string())
    }
}

type Result<T> = std::result::Result<T, ExploreError>;

/// Whether `name` can be one segment of a remote path.
pub fn check_name(name: &str) -> Result<()> {
    let bad = |why: &str| Err(ExploreError::new(ErrorCode::InvalidName, why));
    if name.is_empty() || name.trim().is_empty() {
        return bad("a name cannot be empty");
    }
    if name == "." || name == ".." {
        return bad("a name cannot be \".\" or \"..\"");
    }
    if name.contains(['/', '\\']) {
        return bad("a name cannot contain / or \\");
    }
    if name.chars().any(char::is_control) {
        return bad("a name cannot contain control characters");
    }
    if name.len() > MAX_NAME_BYTES {
        return bad("the name is too long");
    }
    Ok(())
}

/// Whether every segment of `path` can be used, and it is not too deep.
pub fn check_path(path: &[String]) -> Result<()> {
    if path.len() > MAX_DEPTH {
        return Err(ExploreError::new(ErrorCode::InvalidName, "the path is too deep"));
    }
    path.iter().try_for_each(|s| check_name(s))
}

/// What the account may do with an item, as the server says. `known: false`
/// when it says nothing: everything is offered and the server decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions {
    pub known: bool,
    pub rename: bool,
    #[serde(rename = "move")]
    pub move_: bool,
    pub delete: bool,
    /// A file: change its content (upload over it).
    pub write: bool,
    /// A folder: add files in it.
    pub add_files: bool,
    /// A folder: add folders in it.
    pub add_folders: bool,
}

impl Permissions {
    const UNKNOWN: Permissions = Permissions { known: false, rename: true, move_: true, delete: true, write: true, add_files: true, add_folders: true };

    fn of(e: &Entry) -> Self {
        // Nextcloud's own letters: D delete, N rename, V move, W write,
        // C add files, K add folders (S shared, M mounted, R re-share, G read).
        if let Some(p) = &e.permissions {
            let has = |c: char| p.contains(c);
            return Permissions { known: true, rename: has('N'), move_: has('V'), delete: has('D'), write: has('W'), add_files: has('C'), add_folders: has('K') };
        }
        // RFC 3744 privileges, which name what this account may do here.
        if let Some(ps) = &e.privileges {
            let any = |names: &[&str]| ps.iter().any(|p| p == "all" || names.contains(&p.as_str()));
            let write = any(&["write", "write-content"]);
            let bind = any(&["write", "bind"]);
            let unbind = any(&["write", "unbind"]);
            return Permissions { known: true, rename: unbind, move_: unbind, delete: unbind, write, add_files: bind, add_folders: bind };
        }
        Permissions::UNKNOWN
    }
}

/// Checksums a client recorded with the file on the server (Nextcloud's
/// `oc:checksums`). Lower-case hex. What a client said, not what the server
/// computed: a download checks its bytes against them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checksums {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha1: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
}

impl Checksums {
    fn parse(s: Option<&str>) -> Self {
        let mut c = Checksums::default();
        for part in s.unwrap_or_default().split_whitespace() {
            let Some((kind, hex)) = part.split_once(':') else { continue };
            let hex = hex.to_ascii_lowercase();
            let ok = |len: usize| hex.len() == len && hex.bytes().all(|b| b.is_ascii_hexdigit());
            match kind.to_ascii_uppercase().as_str() {
                "SHA256" if ok(64) => c.sha256 = Some(hex),
                "SHA1" if ok(40) => c.sha1 = Some(hex),
                "MD5" if ok(32) => c.md5 = Some(hex),
                _ => {}
            }
        }
        c
    }
}

/// One file or folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub name: String,
    /// Its segments under the account's root; empty for the root.
    pub path: Vec<String>,
    pub folder: bool,
    /// A file's length; a folder's size where the server tells it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Last changed, Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(default)]
    pub checksums: Checksums,
    pub permissions: Permissions,
    /// Nextcloud: shared with others (`S`), or a mount of another storage (`M`).
    #[serde(default)]
    pub shared: bool,
    #[serde(default)]
    pub mounted: bool,
}

impl Item {
    fn from_entry(e: &Entry, path: Vec<String>) -> Self {
        let name = path.last().cloned().unwrap_or_default();
        let flags = e.permissions.as_deref().unwrap_or_default();
        Item {
            name,
            path,
            folder: e.collection,
            size: if e.collection { e.tree_size } else { e.size },
            modified_unix: e.modified.as_deref().and_then(crate::http::http_date),
            etag: e.etag.clone(),
            content_type: if e.collection { None } else { e.content_type.clone() },
            file_id: e.fileid.clone(),
            checksums: Checksums::parse(e.checksums.as_deref()),
            permissions: Permissions::of(e),
            shared: flags.contains('S'),
            mounted: flags.contains('M'),
        }
    }
}

/// A folder and what is in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub folder: Item,
    pub items: Vec<Item>,
    /// Entries the server answered that are not this folder's own (or whose
    /// names VoltGet cannot use), left out.
    pub hidden: u32,
    /// The account's storage, when the server tells it with the folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_available: Option<u64>,
}

/// Which kind of server it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerKind {
    Nextcloud,
    #[serde(rename = "webdav")]
    WebDav,
}

/// What the server offers the explorer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub kind: ServerKind,
    /// Searching below a folder on the server (Nextcloud's `SEARCH`).
    pub search: bool,
    /// Deleted files go to a trash bin they can be restored from.
    /// `None`: the server does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash: Option<bool>,
    /// `MOVE` is offered (rename and move).
    pub moves: bool,
    /// Its WebDAV compliance classes (`1`, `2`, `3`).
    pub dav: Vec<String>,
    /// An interrupted upload continues where it stopped (Nextcloud chunked
    /// upload) rather than starting again.
    pub resumable_uploads: bool,
}

/// What a `DELETE` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deleted {
    /// It is gone (or was already).
    pub removed: bool,
    /// It was gone before VoltGet asked.
    #[serde(default)]
    pub already_gone: bool,
    /// Members of a folder the server would not remove, with its status for
    /// each; the folder is then still there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<(Vec<String>, u16)>,
}

/// The status of an explorer request, where the operation has nothing more
/// specific to say.
fn status(what: &str, r: &CloudResponse) -> Option<ExploreError> {
    let e = |code: ErrorCode, m: &str| Some(ExploreError::new(code, format!("{what}: {m}")));
    match r.status {
        200..=299 => None,
        301 | 302 | 303 | 307 | 308 => e(ErrorCode::Failed, &crate::webdav::moved_message(None, r)),
        401 => Some(ExploreError::new(ErrorCode::AuthRequired, "the server no longer accepts this account's password: sign in again")),
        403 => e(ErrorCode::Forbidden, "the server does not allow this account to do it"),
        404 => e(ErrorCode::NotFound, "it is no longer there"),
        405 | 501 => e(ErrorCode::Unsupported, "the server does not offer this"),
        409 => e(ErrorCode::ParentMissing, "the folder it belongs in is not there"),
        412 => e(ErrorCode::AlreadyExists, "something of that name is already there"),
        414 => e(ErrorCode::InvalidName, "the path is too long for the server"),
        423 => e(ErrorCode::Locked, "the server holds a lock on it"),
        429 => Some(ExploreError::new(ErrorCode::RateLimited, format!("{what}: the server asked VoltGet to slow down"))),
        502 => e(ErrorCode::Unsupported, "the server cannot do this between these places"),
        507 => e(ErrorCode::QuotaExceeded, "the account's storage is full"),
        500..=599 => e(ErrorCode::Offline, &format!("the server answered {}", r.status)),
        s => e(ErrorCode::Failed, &format!("the server answered {s}")),
    }
}

/// An account's WebDAV, opened for browsing and changes.
pub struct Remote<'a> {
    t: &'a dyn CloudTransport,
    dav: Dav,
    creds: Credentials,
    /// The decoded path of the root (`/remote.php/dav/files/ana`), no
    /// trailing `/`: every answer is placed against it.
    root_path: String,
    /// Set to stop the request in flight.
    abort: Option<Arc<AtomicBool>>,
}

impl<'a> Remote<'a> {
    /// Open the account at `target`. Nextcloud keeps a user's files under
    /// their user id, which may differ from the name signed in with: when it
    /// is not known yet it is asked, and the credentials that carry it come
    /// back to be sealed.
    pub async fn open(t: &'a dyn CloudTransport, target: &Target, creds: Credentials) -> Result<(Remote<'a>, Option<Credentials>)> {
        if !matches!(target, Target::Nextcloud { .. } | Target::WebDav { .. }) {
            return Err(ExploreError::new(ErrorCode::Unsupported, "only Nextcloud and WebDAV accounts can be browsed"));
        }
        let mut creds = creds;
        let mut renewed = None;
        if let (Target::Nextcloud { server, .. }, Credentials::WebDav { user_id: None, .. }) = (target, &creds) {
            let user = webdav::nextcloud_user(t, server, &creds).await?;
            if let Credentials::WebDav { user_id, .. } = &mut creds {
                *user_id = Some(user.id);
            }
            renewed = Some(creds.clone());
        }
        let dav = Dav::of(target, &creds)?;
        let root_path = href_path(&dav.root);
        Ok((Remote { t, dav, creds, root_path, abort: None }, renewed))
    }

    /// Stop each request when `flag` is set.
    pub fn abort_with(mut self, flag: Arc<AtomicBool>) -> Self {
        self.abort = Some(flag);
        self
    }

    pub fn kind(&self) -> ServerKind {
        if self.dav.nextcloud.is_some() {
            ServerKind::Nextcloud
        } else {
            ServerKind::WebDav
        }
    }

    /// The address of `path` (a folder's ends in `/`). Not secret, but only
    /// ever used with this account's own requests.
    pub fn url(&self, path: &[String], folder: bool) -> String {
        self.dav.url(path, folder)
    }

    /// The `Authorization` a download of this account's files carries, sent
    /// by the engine to [`Remote::url`]'s origin only.
    pub fn authorization(&self) -> Option<String> {
        let probe = self.dav.req(&self.creds, Method::Get, &self.dav.root);
        probe.headers.into_iter().find(|(k, _)| k == "Authorization").map(|(_, v)| v)
    }

    async fn send(&self, mut request: CloudRequest, read: bool) -> Result<CloudResponse> {
        request.abort = self.abort.clone();
        let mut tries = if read { 2 } else { 1 };
        loop {
            tries -= 1;
            match self.t.send(request.clone()).await {
                Ok(r) => return Ok(r),
                Err(TransportError::AnswerTooLarge) => return Err(ExploreError::new(ErrorCode::TooLarge, "the server's answer is larger than VoltGet reads at once")),
                Err(e @ (TransportError::Timeout | TransportError::Network(_))) if tries > 0 => {
                    tracing::info!(error = %crate::redact(&e.to_string()), "an explorer read will be tried once more");
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                Err(e) => return Err(CloudError::from(e).into()),
            }
        }
    }

    /// Where `href` is, as segments under the root; `None` when it is not
    /// under the root, or a segment is not a usable name.
    fn place(&self, href: &str) -> Option<Vec<String>> {
        let p = href_path(href);
        let rest = if p == self.root_path {
            ""
        } else {
            p.strip_prefix(&self.root_path)?.strip_prefix('/')?
        };
        let segs: Vec<String> = if rest.is_empty() { Vec::new() } else { rest.split('/').map(str::to_string).collect() };
        check_path(&segs).ok()?;
        Some(segs)
    }

    /// What is in the folder at `path`.
    pub async fn list(&self, path: &[String]) -> Result<Listing> {
        check_path(path)?;
        let url = self.dav.url(path, true);
        let r = self.send(self.dav.propfind_with(&self.creds, &url, 1, LIST_BODY).answer_limit(LISTING_BYTES).timeout(Duration::from_secs(120)), true).await?;
        if r.status == 404 {
            return Err(ExploreError::new(ErrorCode::NotFound, "the folder is no longer there"));
        }
        if let Some(e) = status("opening the folder", &r) {
            return Err(e);
        }
        if r.status != 207 {
            return Err(ExploreError::new(ErrorCode::Unsupported, "the server did not answer as a WebDAV server"));
        }
        let entries = parse_multistatus_max(&r.body, MAX_LISTING + 1).map_err(|e| match e {
            CloudError::TooLarge { .. } => ExploreError::new(ErrorCode::TooLarge, format!("the folder holds more than {MAX_LISTING} items, more than VoltGet lists at once")),
            e => e.into(),
        })?;
        let mut folder: Option<Item> = None;
        let mut quota = (None, None);
        let mut items = Vec::with_capacity(entries.len());
        let mut hidden = 0u32;
        let mut seen = std::collections::BTreeSet::new();
        for e in &entries {
            match self.place(&e.href) {
                Some(segs) if segs == path => {
                    let mut f = Item::from_entry(e, segs);
                    f.folder = true;
                    quota = (e.quota_used, e.quota_available.and_then(|a| u64::try_from(a).ok()));
                    folder = Some(f);
                }
                Some(segs) if segs.len() == path.len() + 1 && segs[..path.len()] == *path => {
                    // A name answered twice is shown once.
                    if seen.insert(segs.last().cloned().unwrap_or_default()) {
                        items.push(Item::from_entry(e, segs));
                    } else {
                        hidden += 1;
                    }
                }
                _ => hidden += 1,
            }
        }
        if hidden > 0 {
            tracing::info!(hidden, "a folder listing named entries outside the folder or with unusable names; they were left out");
        }
        let folder = folder.ok_or_else(|| ExploreError::new(ErrorCode::Unsupported, "the server's answer did not describe the folder"))?;
        if !folder.folder {
            return Err(ExploreError::new(ErrorCode::NotFound, "that is a file, not a folder"));
        }
        Ok(Listing { folder, items, hidden, quota_used: quota.0, quota_available: quota.1 })
    }

    /// The item at `path`, or `None` when nothing is there.
    pub async fn stat(&self, path: &[String]) -> Result<Option<Item>> {
        check_path(path)?;
        let url = self.dav.url(path, false);
        let r = self.send(self.dav.propfind_with(&self.creds, &url, 0, LIST_BODY).timeout(Duration::from_secs(60)), true).await?;
        if r.status == 404 {
            return Ok(None);
        }
        if let Some(e) = status("looking at it", &r) {
            return Err(e);
        }
        let entries = parse_multistatus_max(&r.body, 4)?;
        Ok(entries.iter().find_map(|e| self.place(&e.href).filter(|s| s == path).map(|s| Item::from_entry(e, s))))
    }

    /// Make the folder `name` in `parent`.
    pub async fn mkdir(&self, parent: &[String], name: &str) -> Result<Vec<String>> {
        check_path(parent)?;
        check_name(name)?;
        let mut path = parent.to_vec();
        path.push(name.to_string());
        let url = self.dav.url(&path, true);
        let r = self.send(self.dav.req(&self.creds, Method::Mkcol, &url).timeout(Duration::from_secs(60)), false).await?;
        match r.status {
            405 => Err(ExploreError::new(ErrorCode::AlreadyExists, "something of that name is already there")),
            409 => Err(ExploreError::new(ErrorCode::ParentMissing, "the folder it belongs in is no longer there")),
            _ => match status("making the folder", &r) {
                Some(e) => Err(e),
                None => Ok(path),
            },
        }
    }

    /// Move `path` (a folder when `folder`) to `to`, never over anything.
    async fn move_one(&self, path: &[String], folder: bool, to: &[String], what: &str) -> Result<Vec<String>> {
        let from = self.dav.url(path, folder);
        let dest = self.dav.url(to, folder);
        let r = self.send(self.dav.req(&self.creds, Method::Move, &from).header("Destination", dest).header("Overwrite", "F").timeout(Duration::from_secs(300)), false).await?;
        match status(what, &r) {
            Some(e) => Err(e),
            None => Ok(to.to_vec()),
        }
    }

    /// Give `path` the name `name`, in the same folder.
    pub async fn rename(&self, path: &[String], folder: bool, name: &str) -> Result<Vec<String>> {
        check_path(path)?;
        check_name(name)?;
        let Some((old, parent)) = path.split_last() else { return Err(ExploreError::new(ErrorCode::Forbidden, "the account's top folder cannot be renamed")) };
        if old == name {
            return Ok(path.to_vec());
        }
        let mut to = parent.to_vec();
        to.push(name.to_string());
        self.move_one(path, folder, &to, "renaming").await
    }

    /// Move `path` into the folder `into`, keeping its name.
    pub async fn move_into(&self, path: &[String], folder: bool, into: &[String]) -> Result<Vec<String>> {
        check_path(path)?;
        check_path(into)?;
        let Some((name, parent)) = path.split_last() else { return Err(ExploreError::new(ErrorCode::Forbidden, "the account's top folder cannot be moved")) };
        if parent == into {
            return Ok(path.to_vec());
        }
        if folder && into.len() >= path.len() && into[..path.len()] == *path {
            return Err(ExploreError::new(ErrorCode::Forbidden, "a folder cannot be moved into itself"));
        }
        let mut to = into.to_vec();
        to.push(name.clone());
        check_path(&to)?;
        self.move_one(path, folder, &to, "moving").await
    }

    /// Delete `path` (a folder with everything in it when `folder`).
    pub async fn delete(&self, path: &[String], folder: bool) -> Result<Deleted> {
        check_path(path)?;
        if path.is_empty() {
            return Err(ExploreError::new(ErrorCode::Forbidden, "the account's top folder cannot be deleted"));
        }
        let url = self.dav.url(path, folder);
        let r = self.send(self.dav.req(&self.creds, Method::Delete, &url).timeout(Duration::from_secs(300)), false).await?;
        if r.status == 404 {
            return Ok(Deleted { removed: true, already_gone: true, refused: Vec::new() });
        }
        if r.status == 207 {
            // Some members could not be removed: the folder stays, and they
            // are named.
            let entries = parse_multistatus_max(&r.body, MAX_LISTING)?;
            let failed: Vec<&Entry> = entries.iter().filter(|e| e.status.is_some_and(|s| !(200..300).contains(&s))).collect();
            if failed.is_empty() {
                return Ok(Deleted { removed: true, already_gone: false, refused: Vec::new() });
            }
            // Members outside this folder are not named (the server's to
            // explain), but still mean it was not all removed.
            let refused = failed.iter().filter_map(|e| Some((self.place(&e.href)?, e.status.unwrap_or(0)))).collect();
            return Ok(Deleted { removed: false, already_gone: false, refused });
        }
        match status("deleting", &r) {
            Some(e) => Err(e),
            None => Ok(Deleted { removed: true, already_gone: false, refused: Vec::new() }),
        }
    }

    /// Files and folders below `under` whose names contain `query`
    /// (Nextcloud's `SEARCH`), at most [`MAX_SEARCH`] of them.
    pub async fn search(&self, under: &[String], query: &str) -> Result<Vec<Item>> {
        check_path(under)?;
        let Some((server, user)) = self.dav.nextcloud.clone() else {
            return Err(ExploreError::new(ErrorCode::Unsupported, "this server offers no search; the open folder can be filtered instead"));
        };
        let q: String = query.chars().filter(|c| !c.is_control() && *c != '%').collect();
        let q = q.trim();
        if q.is_empty() || q.len() > 200 {
            return Err(ExploreError::new(ErrorCode::InvalidName, "type what to search for"));
        }
        let mut scope = format!("/files/{}", webdav::seg(&user));
        for s in under {
            scope.push('/');
            scope.push_str(&webdav::seg(s));
        }
        let body = format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<d:searchrequest xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:basicsearch>"#,
                r#"<d:select><d:prop><d:resourcetype/><d:getcontentlength/><d:getetag/><d:getlastmodified/><d:getcontenttype/><oc:fileid/><oc:permissions/><oc:size/></d:prop></d:select>"#,
                r#"<d:from><d:scope><d:href>{scope}</d:href><d:depth>infinity</d:depth></d:scope></d:from>"#,
                r#"<d:where><d:like><d:prop><d:displayname/></d:prop><d:literal>%{q}%</d:literal></d:like></d:where>"#,
                r#"<d:orderby/><d:limit><d:nresults>{n}</d:nresults></d:limit>"#,
                r#"</d:basicsearch></d:searchrequest>"#
            ),
            scope = xml_text(&scope),
            q = xml_text(q),
            n = MAX_SEARCH
        );
        let url = format!("{server}/remote.php/dav/");
        let request = self.dav.req(&self.creds, Method::Search, &url).header("Content-Type", "text/xml; charset=utf-8").body(Bytes::from(body)).answer_limit(LISTING_BYTES / 4).timeout(Duration::from_secs(120));
        let r = self.send(request, true).await?;
        if let Some(e) = status("searching", &r) {
            return Err(e);
        }
        let entries = parse_multistatus_max(&r.body, MAX_SEARCH * 2)?;
        let mut out: Vec<Item> = entries
            .iter()
            .filter_map(|e| {
                let segs = self.place(&e.href)?;
                (segs.len() > under.len() && segs[..under.len()] == *under).then(|| Item::from_entry(e, segs))
            })
            .collect();
        out.truncate(MAX_SEARCH);
        Ok(out)
    }

    /// What the server offers: its WebDAV classes and methods (`OPTIONS`),
    /// and for Nextcloud whether deleted files go to its trash bin.
    pub async fn capabilities(&self) -> Result<Capabilities> {
        let r = self.send(self.dav.req(&self.creds, Method::Options, &self.dav.root).timeout(Duration::from_secs(30)), true).await?;
        if let Some(e) = status("asking the server", &r) {
            return Err(e);
        }
        let dav: Vec<String> = r.header("dav").unwrap_or_default().split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        let allow = r.header("allow").unwrap_or_default().to_ascii_uppercase();
        let moves = allow.is_empty() || allow.split(',').any(|m| m.trim() == "MOVE");
        let mut caps = Capabilities { kind: self.kind(), search: false, trash: None, moves, dav, resumable_uploads: false };
        if let Some((server, _)) = &self.dav.nextcloud {
            caps.search = true;
            caps.resumable_uploads = true;
            let url = format!("{server}/ocs/v1.php/cloud/capabilities?format=json");
            let req = self.dav.req(&self.creds, Method::Get, &url).header("OCS-APIRequest", "true").header("Accept", "application/json").timeout(Duration::from_secs(30));
            if let Ok(r) = self.send(req, true).await {
                if r.ok() {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&r.body) {
                        caps.trash = v.pointer("/ocs/data/capabilities/files/undelete").and_then(serde_json::Value::as_bool).or(Some(false));
                    }
                }
            }
        }
        Ok(caps)
    }

    /// The target an upload into `folder` goes to: this account's, with
    /// `folder` as its folder.
    pub fn upload_target(target: &Target, folder: &[String]) -> Result<Target> {
        check_path(folder)?;
        let joined = folder.join("/");
        Ok(match target.clone() {
            Target::Nextcloud { server, private_network, .. } => Target::Nextcloud { server, folder: joined, private_network },
            Target::WebDav { endpoint, private_network, .. } => Target::WebDav { endpoint, folder: joined, private_network },
            _ => return Err(ExploreError::new(ErrorCode::Unsupported, "only Nextcloud and WebDAV accounts can be browsed")),
        })
    }
}

/// Text for an XML element's content.
fn xml_text(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// The folder an export goes to, as segments, when every segment is usable.
pub fn folder_path(target: &Target) -> Vec<String> {
    let segs = webdav::folder_segments(target.folder().unwrap_or_default());
    if check_path(&segs).is_ok() {
        segs
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_usable_segment() {
        for ok in ["a.txt", "Résumé 2026.pdf", "日本語", ".hidden", "a b", "x?y*z", "emoji 🎉"] {
            assert!(check_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", " ", ".", "..", "a/b", "a\\b", "a\nb", "a\u{0}b", &"x".repeat(256)] {
            assert_eq!(check_name(bad).unwrap_err().code, ErrorCode::InvalidName, "{bad:?}");
        }
        assert!(check_path(&vec!["a".to_string(); MAX_DEPTH]).is_ok());
        assert!(check_path(&vec!["a".to_string(); MAX_DEPTH + 1]).is_err());
        assert!(check_path(&["ok".into(), "..".into()]).is_err());
    }

    #[test]
    fn permissions_follow_nextcloud_letters_and_rfc_3744() {
        let nc = |p: &str| Permissions::of(&Entry { permissions: Some(p.into()), ..Default::default() });
        let full = nc("RGDNVCK");
        assert!(full.known && full.rename && full.move_ && full.delete && full.add_files && full.add_folders);
        let ro = nc("G");
        assert!(ro.known && !ro.rename && !ro.delete && !ro.add_files && !ro.write);
        let file = nc("RGDNVW");
        assert!(file.write && !file.add_files);
        let dav = |ps: &[&str]| Permissions::of(&Entry { privileges: Some(ps.iter().map(|s| s.to_string()).collect()), ..Default::default() });
        assert!(!dav(&["read"]).delete && !dav(&["read"]).add_files);
        assert!(dav(&["read", "write"]).delete && dav(&["all"]).add_folders);
        assert!(dav(&["read", "bind"]).add_files && !dav(&["read", "bind"]).delete);
        let unknown = Permissions::of(&Entry::default());
        assert!(!unknown.known && unknown.delete, "nothing said: offered, and the server decides");
    }

    #[test]
    fn checksums_keep_only_well_formed_hex() {
        let c = Checksums::parse(Some("SHA1:da39a3ee5e6b4b0d3255bfef95601890afd80709 MD5:D41D8CD98F00B204E9800998ECF8427E ADLER32:00000001 SHA256:short"));
        assert_eq!(c.sha1.as_deref(), Some("da39a3ee5e6b4b0d3255bfef95601890afd80709"));
        assert_eq!(c.md5.as_deref(), Some("d41d8cd98f00b204e9800998ecf8427e"));
        assert_eq!(c.sha256, None, "a malformed one is dropped, not trusted");
        assert_eq!(Checksums::parse(None), Checksums::default());
    }

    #[test]
    fn statuses_say_what_happened() {
        let r = |s: u16| CloudResponse { status: s, ..Default::default() };
        assert_eq!(status("x", &r(201)), None);
        for (s, code) in [
            (401, ErrorCode::AuthRequired),
            (403, ErrorCode::Forbidden),
            (404, ErrorCode::NotFound),
            (409, ErrorCode::ParentMissing),
            (412, ErrorCode::AlreadyExists),
            (423, ErrorCode::Locked),
            (502, ErrorCode::Unsupported),
            (507, ErrorCode::QuotaExceeded),
            (503, ErrorCode::Offline),
            (302, ErrorCode::Failed),
        ] {
            assert_eq!(status("x", &r(s)).map(|e| e.code), Some(code), "{s}");
        }
        // A redirect names where it sends VoltGet: the origin and the path,
        // never its query.
        let mut moved = r(302);
        moved.headers.insert("location".into(), "https://other.example/remote.php/dav/?token=SECRET".into());
        let m = crate::redact(&status("opening the folder", &moved).unwrap().message);
        assert!(m.contains("https://other.example") && m.contains("/remote.php/dav/") && !m.contains("SECRET"), "{m}");
    }

    #[test]
    fn a_search_literal_cannot_break_out_of_its_element() {
        assert_eq!(xml_text("a</d:literal><x>&'\""), "a&lt;/d:literal&gt;&lt;x&gt;&amp;&apos;&quot;");
    }

    #[test]
    fn an_upload_target_is_the_account_with_the_chosen_folder() {
        let t = Target::Nextcloud { server: "https://nc.example".into(), folder: "Exports".into(), private_network: true };
        let u = Remote::upload_target(&t, &["Photos".into(), "2026 – été".into()]).unwrap();
        assert_eq!(u, Target::Nextcloud { server: "https://nc.example".into(), folder: "Photos/2026 – été".into(), private_network: true });
        assert!(Remote::upload_target(&t, &["..".into()]).is_err());
        assert!(Remote::upload_target(&Target::Dropbox { folder: String::new() }, &[]).is_err());
        assert_eq!(folder_path(&t), vec!["Exports".to_string()]);
    }
}
