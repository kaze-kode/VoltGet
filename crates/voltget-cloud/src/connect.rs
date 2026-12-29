// SPDX-License-Identifier: AGPL-3.0-only
//! Test Connection: is this account accepted, who is it, and can the place
//! files go to be used, asked of the provider itself, for every provider.
//!
//! One contract ([`check`] → [`Report`]), one adapter per provider, each
//! using the provider's own read-only calls. Nothing here uploads, replaces,
//! moves or deletes anything: when write access cannot be shown without
//! writing, the report says so ([`Access::Exists`], [`Access::WillBeCreated`])
//! rather than claim it.
//!
//! * `Err(_)` is about the account or the server: refused credentials
//!   ([`CloudError::AuthRequired`]), a server that cannot be reached
//!   ([`CloudError::is_transient`]), one that is not what it was said to be.
//! * `Ok(report)` means the provider accepted the account, and names it; the
//!   place may still be unusable ([`Access::Unavailable`]): a provider can be
//!   connected while one destination in it is not.
//!
//! An OAuth token past its life is refreshed first, and one the provider
//! refuses is refreshed once; MediaFire's signing key may turn; Nextcloud
//! names the account's user id. Credentials that changed come back in
//! [`Report::renewed`] for the caller to seal.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method};
use crate::oauth::{self, OAuthEndpoints};
use crate::upload::Endpoints;
use crate::{CloudError, Credentials, Target};

/// How long one request of a test may take.
pub const STEP: Duration = Duration::from_secs(20);

/// What the account may do with the place files go to, as far as could be
/// shown without writing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Access {
    /// The provider says this account may add files there.
    Writable,
    /// The place is there; whether files may be added was not shown.
    Exists,
    /// It is not there yet; the first export makes it.
    WillBeCreated,
    /// The account works; this place cannot be used, and why.
    Unavailable { reason: String },
}

/// Storage, as the provider reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quota {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

/// A successful connection test.
#[derive(Clone, PartialEq, Eq)]
pub struct Report {
    /// The account, as the provider names it (an email, a login, `@bot`).
    pub account: Option<String>,
    /// The server or region it lives at, where that is the user's to know.
    pub server: Option<String>,
    pub access: Access,
    pub quota: Option<Quota>,
    /// The credentials, when the test changed them (a refreshed token, a
    /// turned key, a user id learned).
    pub renewed: Option<Credentials>,
}

impl std::fmt::Debug for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Report").field("account", &self.account).field("server", &self.server).field("access", &self.access).field("quota", &self.quota).field("renewed", &self.renewed.is_some()).finish()
    }
}

fn report(account: Option<String>, access: Access) -> Report {
    Report { account, server: None, access, quota: None, renewed: None }
}

fn clean(s: Option<&str>) -> Option<String> {
    s.map(|v| v.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(120).collect::<String>()).filter(|v| !v.is_empty())
}

fn host_of(url: &str) -> Option<String> {
    url.parse::<::http::Uri>().ok().and_then(|u| u.host().map(str::to_string))
}

/// Test the account and the place for `target`.
pub async fn check(t: &dyn CloudTransport, e: &Endpoints, target: &Target, creds: &Credentials) -> Result<Report, CloudError> {
    match target {
        Target::GoogleDrive { folder } => oauth_check(t, &e.google_oauth, creds, |c| google(t, e, c, folder)).await,
        Target::OneDrive { folder } => oauth_check(t, &e.microsoft_oauth, creds, |c| onedrive(t, e, c, folder)).await,
        Target::Dropbox { folder } => oauth_check(t, &e.dropbox_oauth, creds, |c| dropbox(t, e, c, folder)).await,
        Target::Box { folder } => oauth_check(t, &e.box_oauth, creds, |c| box_com(t, e, c, folder)).await,
        Target::S3 { .. } => s3(t, target, creds).await,
        Target::Telegram { chat_id, api_base } => telegram(t, api_base.as_deref().unwrap_or(&e.telegram), creds, chat_id).await,
        Target::Nextcloud { server, folder, .. } => nextcloud(t, target, server, folder, creds).await,
        Target::WebDav { endpoint, folder, .. } => webdav(t, target, endpoint, folder, creds).await,
        Target::MediaFire { folder } => mediafire(t, &e.mediafire, creds, folder).await,
        Target::PCloud { folder } => pcloud(t, &e.pcloud_hosts, creds, folder).await,
        Target::Mega { .. } => Err(CloudError::NotConfigured("MEGA is not available in this version of VoltGet".into())),
    }
}

/// An OAuth provider's test: the token refreshed first if it is past its
/// life, and once more if the provider refuses it.
async fn oauth_check<F, Fut>(t: &dyn CloudTransport, ep: &OAuthEndpoints, creds: &Credentials, run: F) -> Result<Report, CloudError>
where
    F: Fn(Credentials) -> Fut,
    Fut: std::future::Future<Output = Result<Report, CloudError>>,
{
    let mut creds = creds.clone();
    let mut renewed = false;
    if oauth::expired(&creds) {
        creds = oauth::refresh(t, ep, &creds).await?;
        renewed = true;
    }
    let first = run(creds.clone()).await;
    let out = match first {
        Err(CloudError::AuthRequired) if !renewed && matches!(&creds, Credentials::OAuth { refresh_token: Some(_), .. }) => {
            creds = oauth::refresh(t, ep, &creds).await?;
            renewed = true;
            run(creds.clone()).await
        }
        other => other,
    };
    out.map(|mut r| {
        if renewed {
            r.renewed = Some(creds);
        }
        r
    })
}

fn token(c: &Credentials) -> &str {
    crate::upload::bearer(c)
}

/// The answer, or what its status means.
fn ok(what: &str, r: CloudResponse) -> Result<CloudResponse, CloudError> {
    match crate::http::status_error(what, &r) {
        None => Ok(r),
        Some(CloudError::InvalidDestination(_)) if r.status == 404 => Err(CloudError::Permanent(format!("{what}: the provider does not know this address"))),
        Some(e) => Err(e),
    }
}

async fn google(t: &dyn CloudTransport, e: &Endpoints, c: Credentials, folder: &str) -> Result<Report, CloudError> {
    let api = e.google_api.trim_end_matches('/');
    let r = ok("reading the account", t.send(CloudRequest::new(Method::Get, format!("{api}/drive/v3/about?fields=user(emailAddress,displayName),storageQuota(limit,usage)")).bearer(token(&c)).timeout(STEP)).await?)?;
    let v: Value = r.json("the account")?;
    let account = clean(v.pointer("/user/emailAddress").and_then(Value::as_str)).or_else(|| clean(v.pointer("/user/displayName").and_then(Value::as_str)));
    let num = |p: &str| v.pointer(p).and_then(|x| x.as_str().and_then(|s| s.parse().ok()).or_else(|| x.as_u64()));
    let quota = Some(Quota { used: num("/storageQuota/usage"), total: num("/storageQuota/limit") });
    let name = folder.trim().trim_matches('/');
    let access = if name.is_empty() {
        Access::Exists
    } else {
        // Only folders VoltGet made are visible to it (drive.file).
        let q = format!("name = '{}' and mimeType = 'application/vnd.google-apps.folder' and trashed = false", name.replace('\\', "\\\\").replace('\'', "\\'"));
        let url = format!("{api}/drive/v3/files?q={}&spaces=drive&fields=files(id,capabilities/canAddChildren)&pageSize=1", urlencoding::encode(&q));
        let r = ok("looking for the folder", t.send(CloudRequest::new(Method::Get, url).bearer(token(&c)).timeout(STEP)).await?)?;
        let v: Value = r.json("the folder search")?;
        match v.pointer("/files/0") {
            None => Access::WillBeCreated,
            Some(f) => match f.pointer("/capabilities/canAddChildren").and_then(Value::as_bool) {
                Some(true) => Access::Writable,
                Some(false) => Access::Unavailable { reason: "this account may not add files to the folder".into() },
                None => Access::Exists,
            },
        }
    };
    Ok(Report { quota, ..report(account, access) })
}

async fn onedrive(t: &dyn CloudTransport, e: &Endpoints, c: Credentials, folder: &str) -> Result<Report, CloudError> {
    let graph = e.graph.trim_end_matches('/');
    let r = ok("reading the account", t.send(CloudRequest::new(Method::Get, format!("{graph}/me/drive?$select=owner,quota")).bearer(token(&c)).timeout(STEP)).await?)?;
    let v: Value = r.json("the account")?;
    let account = clean(v.pointer("/owner/user/email").and_then(Value::as_str)).or_else(|| clean(v.pointer("/owner/user/displayName").and_then(Value::as_str)));
    let quota = Some(Quota { used: v.pointer("/quota/used").and_then(Value::as_u64), total: v.pointer("/quota/total").and_then(Value::as_u64) });
    let segs = crate::webdav::folder_segments(folder);
    let access = if segs.is_empty() {
        Access::Exists
    } else {
        let path = segs.iter().map(|s| urlencoding::encode(s).into_owned()).collect::<Vec<_>>().join("/");
        let r = t.send(CloudRequest::new(Method::Get, format!("{graph}/me/drive/root:/{path}?$select=id,folder,file")).bearer(token(&c)).timeout(STEP)).await?;
        match r.status {
            404 => Access::WillBeCreated,
            _ => {
                let v: Value = ok("looking for the folder", r)?.json("the folder")?;
                if v.get("folder").is_some() {
                    Access::Exists
                } else {
                    Access::Unavailable { reason: "the folder's name is taken by a file".into() }
                }
            }
        }
    };
    Ok(Report { quota, ..report(account, access) })
}

async fn dropbox(t: &dyn CloudTransport, e: &Endpoints, c: Credentials, folder: &str) -> Result<Report, CloudError> {
    let api = e.dropbox_api.trim_end_matches('/');
    let r = ok("reading the account", t.send(CloudRequest::new(Method::Post, format!("{api}/2/users/get_current_account")).bearer(token(&c)).json(&Value::Null).timeout(STEP)).await?)?;
    let v: Value = r.json("the account")?;
    let account = clean(v.get("email").and_then(Value::as_str)).or_else(|| clean(v.pointer("/name/display_name").and_then(Value::as_str)));
    let segs = crate::webdav::folder_segments(folder);
    let access = if segs.is_empty() {
        Access::Exists
    } else {
        let r = t.send(CloudRequest::new(Method::Post, format!("{api}/2/files/get_metadata")).bearer(token(&c)).json(&json!({ "path": format!("/{}", segs.join("/")) })).timeout(STEP)).await?;
        if r.status == 409 && String::from_utf8_lossy(&r.body).contains("not_found") {
            Access::WillBeCreated
        } else {
            let v: Value = ok("looking for the folder", r)?.json("the folder")?;
            if v.get(".tag").and_then(Value::as_str) == Some("folder") {
                Access::Exists
            } else {
                Access::Unavailable { reason: "the folder's name is taken by a file".into() }
            }
        }
    };
    Ok(report(account, access))
}

async fn box_com(t: &dyn CloudTransport, e: &Endpoints, c: Credentials, folder: &str) -> Result<Report, CloudError> {
    let api = e.box_api.trim_end_matches('/');
    let get = |url: String| CloudRequest::new(Method::Get, url).bearer(token(&c)).timeout(STEP);
    let r = t.send(get(format!("{api}/users/me?fields=login,name,space_amount,space_used"))).await?;
    if let Some(err) = crate::boxcom::status("reading the account", &r) {
        return Err(err);
    }
    let v: Value = r.json("the account")?;
    let account = clean(v.get("login").and_then(Value::as_str)).or_else(|| clean(v.get("name").and_then(Value::as_str)));
    let quota = Some(Quota { used: v.get("space_used").and_then(Value::as_u64), total: v.get("space_amount").and_then(Value::as_u64) });
    // Walk the path read-only; the deepest folder that is there says
    // whether files (or the rest of the path) may be added.
    let mut id = "0".to_string();
    let mut missing = false;
    for name in crate::webdav::folder_segments(folder) {
        let r = t.send(get(format!("{api}/folders/{id}/items?fields=id,type,name&limit=1000"))).await?;
        if let Some(err) = crate::boxcom::status("looking for the folder", &r) {
            return Ok(Report { quota, ..report(account, Access::Unavailable { reason: err.to_string() }) });
        }
        let v: Value = r.json("the folder's contents")?;
        let next = v.get("entries").and_then(Value::as_array).and_then(|es| es.iter().find(|x| x.get("type").and_then(Value::as_str) == Some("folder") && x.get("name").and_then(Value::as_str) == Some(name.as_str())).and_then(|x| x.get("id").and_then(Value::as_str)).map(str::to_string));
        match next {
            Some(n) => id = n,
            None => {
                missing = true;
                break;
            }
        }
    }
    let r = t.send(get(format!("{api}/folders/{id}?fields=id,permissions"))).await?;
    let can = if r.ok() { r.json::<Value>("the folder")?.pointer("/permissions/can_upload").and_then(Value::as_bool) } else { None };
    let access = match (missing, can) {
        (_, Some(false)) => Access::Unavailable { reason: "this account may not add files there".into() },
        (true, _) => Access::WillBeCreated,
        (false, Some(true)) => Access::Writable,
        (false, None) => Access::Exists,
    };
    Ok(Report { quota, ..report(account, access) })
}

async fn s3(t: &dyn CloudTransport, target: &Target, creds: &Credentials) -> Result<Report, CloudError> {
    let Credentials::S3 { access_key_id, .. } = creds else { return Err(CloudError::AuthRequired) };
    let account = Some(format!("{}…", access_key_id.chars().take(8).collect::<String>()));
    let server = match target {
        Target::S3 { endpoint, .. } => host_of(endpoint),
        _ => None,
    };
    // A signed read of a name that is not there: the keys, the bucket, the
    // region, and the right to look names up. Nothing is written, and no
    // list of buckets is asked for (keys limited to one bucket or prefix
    // pass).
    let access = match crate::s3::check_access(t, target, creds).await {
        Ok(()) => Access::Exists,
        Err(CloudError::InvalidDestination(reason)) => Access::Unavailable { reason },
        Err(e) => return Err(e),
    };
    Ok(Report { server, ..report(account, access) })
}

async fn telegram(t: &dyn CloudTransport, base: &str, creds: &Credentials, chat_id: &str) -> Result<Report, CloudError> {
    let Credentials::Telegram { bot_token } = creds else { return Err(CloudError::AuthRequired) };
    let base = base.trim_end_matches('/');
    let call = |m: &str| format!("{base}/bot{bot_token}/{m}");
    let r = t.send(CloudRequest::new(Method::Get, call("getMe")).timeout(STEP)).await?;
    if matches!(r.status, 401 | 404) {
        return Err(CloudError::AuthRequired);
    }
    let me: Value = ok("reading the bot", r)?.json("the bot")?;
    let bot_id = me.pointer("/result/id").and_then(Value::as_i64);
    let account = me.pointer("/result/username").and_then(Value::as_str).map(|u| format!("@{u}"));
    let chat = t.send(CloudRequest::new(Method::Post, call("getChat")).json(&json!({ "chat_id": chat_id.trim() })).timeout(STEP)).await?;
    if !chat.ok() {
        return Ok(report(account, Access::Unavailable { reason: "the chat was not found, or the bot is not in it".into() }));
    }
    let kind = chat.json::<Value>("the chat")?.pointer("/result/type").and_then(Value::as_str).unwrap_or_default().to_string();
    if kind == "private" {
        // A person who started the bot: it may write to them.
        return Ok(report(account, Access::Writable));
    }
    let Some(bot_id) = bot_id else { return Ok(report(account, Access::Exists)) };
    let m = t.send(CloudRequest::new(Method::Post, call("getChatMember")).json(&json!({ "chat_id": chat_id.trim(), "user_id": bot_id })).timeout(STEP)).await?;
    if !m.ok() {
        return Ok(report(account, Access::Exists));
    }
    let v: Value = m.json("the bot's membership")?;
    let status = v.pointer("/result/status").and_then(Value::as_str).unwrap_or_default();
    let flag = |k: &str| v.pointer(&format!("/result/{k}")).and_then(Value::as_bool);
    let access = match (kind.as_str(), status) {
        (_, "left" | "kicked") => Access::Unavailable { reason: "the bot is not in that chat".into() },
        ("channel", "administrator" | "creator") if flag("can_post_messages") != Some(false) => Access::Writable,
        ("channel", _) => Access::Unavailable { reason: "the bot may not post in that channel (make it an administrator who can post)".into() },
        (_, "restricted") if flag("can_send_documents") == Some(false) => Access::Unavailable { reason: "the bot may not send files in that chat".into() },
        (_, "member" | "administrator" | "creator" | "restricted") => Access::Writable,
        _ => Access::Exists,
    };
    Ok(report(account, access))
}

/// The folder at a WebDAV server: there and writable, there, to be made, or
/// not usable.
async fn dav_access(t: &dyn CloudTransport, dav: &crate::webdav::Dav, creds: &Credentials, folder: &str) -> Result<Access, CloudError> {
    let root = crate::webdav::stat_once(t, dav, creds, &dav.root).await?.ok_or_else(no_dav_folder)?;
    access_below(t, dav, creds, folder, root).await
}

fn no_dav_folder() -> CloudError {
    CloudError::InvalidDestination("the server has no WebDAV folder at this address".into())
}

/// [`dav_access`], the root already looked at.
async fn access_below(t: &dyn CloudTransport, dav: &crate::webdav::Dav, creds: &Credentials, folder: &str, root: crate::webdav::Entry) -> Result<Access, CloudError> {
    let segs = crate::webdav::folder_segments(folder);
    if segs.is_empty() {
        return Ok(match root.may_add() {
            Some(true) => Access::Writable,
            Some(false) => Access::Unavailable { reason: "this account may only read there".into() },
            None => Access::Exists,
        });
    }
    // The deepest part of the path that is there decides.
    let mut deepest = root;
    for n in 1..=segs.len() {
        match crate::webdav::stat_once(t, dav, creds, &dav.url(&segs[..n], true)).await {
            Ok(Some(e)) if e.collection => deepest = e,
            Ok(Some(_)) => return Ok(Access::Unavailable { reason: "the folder's name is taken by a file".into() }),
            Ok(None) => {
                return Ok(match deepest.may_add() {
                    Some(false) => Access::Unavailable { reason: "the folder is not there, and this account may not make it".into() },
                    _ => Access::WillBeCreated,
                })
            }
            Err(CloudError::InvalidDestination(reason)) => return Ok(Access::Unavailable { reason }),
            Err(e) => return Err(e),
        }
    }
    Ok(match deepest.may_add() {
        Some(true) => Access::Writable,
        Some(false) => Access::Unavailable { reason: "this account may only read the folder".into() },
        None => Access::Exists,
    })
}

async fn nextcloud(t: &dyn CloudTransport, target: &Target, server: &str, folder: &str, creds: &Credentials) -> Result<Report, CloudError> {
    let user = crate::webdav::nextcloud_user(t, server, creds).await?;
    let mut renewed = None;
    let mut creds = creds.clone();
    if let Credentials::WebDav { user_id, .. } = &mut creds {
        if user_id.as_deref() != Some(user.id.as_str()) {
            *user_id = Some(user.id.clone());
            renewed = Some(creds.clone());
        }
    }
    let dav = crate::webdav::Dav::of(target, &creds)?;
    let access = dav_access(t, &dav, &creds, folder).await?;
    let account = user.email.clone().or(user.display.clone()).or(Some(user.id.clone()));
    Ok(Report { account, server: host_of(server), access, quota: Some(Quota { used: user.quota_used, total: user.quota_total }), renewed })
}

async fn webdav(t: &dyn CloudTransport, target: &Target, endpoint: &str, folder: &str, creds: &Credentials) -> Result<Report, CloudError> {
    webdav_once(t, target, endpoint, folder, creds).await.map_err(Probe::error)
}

/// Why a WebDAV address's test did not pass, as far as finding the address
/// meant goes.
enum Probe {
    /// The server sends VoltGet elsewhere: where, and the error naming it.
    Moved(Option<crate::webdav::Redirect>, CloudError),
    /// Nothing WebDAV at this address: no folder, or no WebDAV answer.
    NotDav(CloudError),
    /// Anything else: the account, the network, the folder below.
    Failed(CloudError),
}

impl Probe {
    fn error(self) -> CloudError {
        match self {
            Probe::Moved(_, e) | Probe::NotDav(e) | Probe::Failed(e) => e,
        }
    }
}

impl From<CloudError> for Probe {
    fn from(e: CloudError) -> Self {
        Probe::Failed(e)
    }
}

impl From<crate::http::TransportError> for Probe {
    fn from(e: crate::http::TransportError) -> Self {
        Probe::Failed(e.into())
    }
}

/// One WebDAV address, tested as it is: nothing followed.
async fn webdav_once(t: &dyn CloudTransport, target: &Target, endpoint: &str, folder: &str, creds: &Credentials) -> Result<Report, Probe> {
    let Credentials::WebDav { username, .. } = creds else { return Err(Probe::Failed(CloudError::AuthRequired)) };
    let dav = crate::webdav::Dav::of(target, creds)?;
    let moved = |what: &str, r: &CloudResponse| {
        let named = CloudError::InvalidDestination(format!("{what}: {}", crate::webdav::moved_message(Some(&dav.root), r)));
        Probe::Moved(crate::webdav::redirect_target(Some(&dav.root), r), named)
    };
    // A WebDAV server says so in `DAV:` on OPTIONS (RFC 4918 §10.1).
    let r = t.send(dav.req(creds, Method::Options, &dav.root).timeout(STEP)).await?;
    if r.status == 401 {
        return Err(Probe::Failed(CloudError::AuthRequired));
    }
    if crate::webdav::is_redirect(r.status) {
        return Err(moved("asking the server", &r));
    }
    if let Some(e) = crate::webdav::status("asking the server", &r) {
        if !matches!(r.status, 404 | 405 | 501) {
            return Err(Probe::Failed(e));
        }
    }
    let speaks_dav = r.header("dav").is_some_and(|v| v.split(',').any(|c| c.trim() == "1"));
    let not_dav = || CloudError::InvalidDestination("this address is not a WebDAV server".into());
    // The folder itself, once: a server that moved it says so here.
    let r = t.send(dav.propfind(creds, &dav.root, 0).timeout(STEP)).await?;
    if crate::webdav::is_redirect(r.status) {
        return Err(moved("looking at the folder", &r));
    }
    let root = match crate::webdav::stat_answer(&dav.root, &r) {
        Ok(Some(e)) => e,
        Ok(None) => return Err(Probe::NotDav(no_dav_folder())),
        Err(CloudError::Permanent(_)) if !speaks_dav => return Err(Probe::NotDav(not_dav())),
        Err(e @ CloudError::Permanent(_)) => return Err(Probe::NotDav(e)),
        Err(e) => return Err(Probe::Failed(e)),
    };
    let quota = match (root.quota_used, root.quota_available) {
        (None, None) => None,
        (used, avail) => Some(Quota { used, total: avail.filter(|a| *a >= 0).map(|a| a as u64 + used.unwrap_or(0)) }),
    };
    let access = match access_below(t, &dav, creds, folder, root).await {
        Ok(a) => a,
        Err(CloudError::Permanent(_)) if !speaks_dav => return Err(Probe::Failed(not_dav())),
        Err(e) => return Err(Probe::Failed(e)),
    };
    Ok(Report { account: clean(Some(username)), server: host_of(endpoint), access, quota, renewed: None })
}

/// A test of a destination's form before it is saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCheck {
    pub report: Report,
    /// The destination as it was tested, when that is not as it was typed:
    /// the WebDAV address a same-origin `https` redirect named, or the
    /// WebDAV folder of this account on the Nextcloud the typed address
    /// belongs to. Tested in full, to be shown to the user and saved.
    pub adopted: Option<Target>,
}

/// The most addresses a test of a new form goes on to after the one typed.
const MAX_HOPS: usize = 3;

/// [`check`] for a form not yet saved. A generic WebDAV address that is not
/// a WebDAV folder itself may lead to the one meant, which is then tested
/// in its place, in full:
///
/// * the typed address belongs to a Nextcloud (its public `status.php`,
///   asked with no credentials, says so): its account API names the user
///   id, and `…/remote.php/dav/files/{id}/` is tested;
/// * the server answers with a redirect to the same scheme, host and port
///   (a trailing slash, a canonical path): that address is tested.
///
/// The password goes only to the typed origin, as always. A redirect to
/// another origin, or to plain HTTP, is never contacted: its error names it.
/// A saved destination is never checked this way ([`check`] follows nothing).
pub async fn check_new(t: &dyn CloudTransport, e: &Endpoints, target: &Target, creds: &Credentials) -> Result<NewCheck, CloudError> {
    let Target::WebDav { endpoint, folder, private_network } = target else {
        return Ok(NewCheck { report: check(t, e, target, creds).await?, adopted: None });
    };
    let typed_origin = crate::webdav::origin_of(endpoint);
    let key = |a: &str| a.trim().trim_end_matches('/').to_ascii_lowercase();
    let mut tried = vec![key(endpoint)];
    let mut asked_nextcloud = false;
    let mut current = target.clone();
    for _ in 0..=MAX_HOPS {
        let at = current.typed_server().unwrap_or_default().to_string();
        let (moved_to, err) = match webdav_once(t, &current, &at, folder, creds).await {
            Ok(report) => return Ok(NewCheck { report, adopted: (current != *target).then_some(current) }),
            Err(Probe::Failed(e)) => return Err(e),
            Err(Probe::NotDav(e)) => (None, e),
            Err(Probe::Moved(to, e)) => (to, e),
        };
        // A Nextcloud's own address typed for a generic server: asked once.
        let next = if asked_nextcloud {
            None
        } else {
            asked_nextcloud = true;
            crate::webdav::nextcloud_folder(t, endpoint, creds).await?
        };
        let next = next.filter(|n| !tried.contains(&key(n))).or_else(|| {
            moved_to
                .filter(crate::webdav::Redirect::adoptable)
                .and_then(|r| r.address())
                .filter(|n| typed_origin.is_some() && crate::webdav::origin_of(n) == typed_origin && crate::webdav::check_address(n).is_ok() && !tried.contains(&key(n)))
        });
        let Some(next) = next else { return Err(err) };
        tried.push(key(&next));
        current = Target::WebDav { endpoint: next, folder: folder.clone(), private_network: *private_network };
    }
    Err(CloudError::InvalidDestination("the server sends VoltGet from address to address; enter its WebDAV address".into()))
}

async fn mediafire(t: &dyn CloudTransport, base: &str, creds: &Credentials, folder: &str) -> Result<Report, CloudError> {
    let (user, mut creds) = crate::mediafire::user(t, base, creds).await?;
    let mut parent: Option<String> = None;
    let mut access = Access::Exists;
    for name in crate::webdav::folder_segments(folder) {
        let mut params = vec![("content_type", "folders".to_string()), ("chunk", "1".to_string())];
        if let Some(k) = &parent {
            params.push(("folder_key", k.clone()));
        }
        let (v, c) = crate::mediafire::call_once(t, base, &creds, "folder/get_content.php", &params).await?;
        creds = c;
        let found = v.pointer("/folder_content/folders").and_then(Value::as_array).and_then(|fs| fs.iter().find(|f| f.get("name").and_then(Value::as_str) == Some(name.as_str())).and_then(|f| f.get("folderkey").and_then(Value::as_str)).map(str::to_string));
        match found {
            Some(k) => parent = Some(k),
            None => {
                access = Access::WillBeCreated;
                break;
            }
        }
    }
    Ok(Report { account: user.email.or(user.display), server: None, access, quota: Some(Quota { used: user.used, total: user.limit }), renewed: Some(creds) })
}

async fn pcloud(t: &dyn CloudTransport, hosts: &[String], creds: &Credentials, folder: &str) -> Result<Report, CloudError> {
    let (host, token) = crate::pcloud::api_host(hosts, creds)?;
    let user = crate::pcloud::user_at(t, host, &token).await?;
    let segs = crate::webdav::folder_segments(folder);
    let access = if segs.is_empty() {
        Access::Writable
    } else {
        let path = format!("/{}", segs.join("/"));
        let r = t.send(CloudRequest::new(Method::Get, format!("{host}/listfolder?path={}&nofiles=1&noshares=1", urlencoding::encode(&path))).bearer(&token).timeout(STEP)).await?;
        let v: Value = ok("looking for the folder", r)?.json("the folder")?;
        match v.get("result").and_then(Value::as_u64) {
            Some(0) => {
                let m = v.get("metadata").cloned().unwrap_or_default();
                let flag = |k: &str| m.get(k).and_then(Value::as_bool);
                match (flag("ismine"), flag("cancreate")) {
                    (_, Some(false)) => Access::Unavailable { reason: "this account may not add files to the folder".into() },
                    (Some(true), _) | (_, Some(true)) => Access::Writable,
                    _ => Access::Exists,
                }
            }
            Some(2005) => Access::WillBeCreated,
            Some(code) => match crate::pcloud::error_for(code, "looking for the folder") {
                CloudError::InvalidDestination(reason) => Access::Unavailable { reason },
                e => return Err(e),
            },
            None => return Err(CloudError::Permanent("pCloud's answer was not understood".into())),
        }
    };
    // pCloud's hosts are listed United States first, then Europe.
    let region = if hosts.iter().position(|h| h.trim_end_matches('/') == host) == Some(1) { "Europe" } else { "United States" };
    Ok(Report { account: user.email, server: Some(region.to_string()), access, quota: Some(Quota { used: user.used, total: user.quota }), renewed: None })
}
