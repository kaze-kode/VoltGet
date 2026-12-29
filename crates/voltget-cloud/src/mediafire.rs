// SPDX-License-Identifier: AGPL-3.0-only
//! MediaFire, through its documented Core API (1.5).
//!
//! * **Sign-in**: `user/get_session_token` with the account's email and
//!   password, once, and `token_version=2`: a long-lived session token with
//!   a secret key that signs every later call. The password is used for that
//!   one request and never kept. The app's id comes from the build (an app
//!   registered with MediaFire); its API key is used only if the build has
//!   one (an app can be registered not to need it). Nothing here reads
//!   MediaFire's web pages or its browser sign-in.
//! * **Signing**: each call carries `signature = MD5((secret_key mod 256) +
//!   time + URI)`, the URI being the call's path and query. When MediaFire
//!   answers `new_key: yes`, the key becomes `(key × 16807) mod 2147483647`,
//!   and the new key is kept (sealed) at once. Calls on one session must
//!   therefore go one at a time: the Core runs one MediaFire export or check
//!   per destination at once. A call whose answer was lost may have turned
//!   the key: a signature refused right after is tried once with the next
//!   key.
//! * **Upload**: `upload/check` first (is the name taken, is there room, does
//!   MediaFire already have this content, which units of a resumable upload
//!   it has), then `upload/instant` when it has the content, else
//!   `upload/resumable` unit by unit (each with its SHA-256), then
//!   `upload/poll_upload` until the file exists. An interrupted export goes
//!   on from MediaFire's own bitmap of the units it holds.
//! * **Done means verified**: `file/get_info` gives the stored file's size
//!   and SHA-256, compared with the local file's.
//!
//! What has not been shown against the live service is said so in the
//! Cloud ledger: this module is checked against a faithful model of the
//! documented API (`testing`), not against MediaFire itself.

use std::time::Duration;

use md5::{Digest as _, Md5};
use serde_json::Value;
use sha2::Sha256;

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method};
use crate::upload::{Export, Finished, Progress, RemoteHash};
use crate::{CloudError, Conflict, Credentials, RemoteFile, UploadSession};

/// The app this build signs in as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFireApp {
    pub application_id: String,
    /// Only when the app was registered to require it. Not a user's secret.
    pub api_key: Option<String>,
}

/// The account, as `user/get_info` describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFireUser {
    pub email: Option<String>,
    pub display: Option<String>,
    pub used: Option<u64>,
    pub limit: Option<u64>,
}

const KEY_MODULUS: u64 = 2_147_483_647;

/// The next signing key, as MediaFire turns it.
pub fn next_key(key: u64) -> u64 {
    (key % KEY_MODULUS) * 16807 % KEY_MODULUS
}

fn md5_hex(s: &str) -> String {
    hex::encode(Md5::digest(s.as_bytes()))
}

fn sha256_hex(b: &[u8]) -> String {
    hex::encode(<Sha256 as sha2::Digest>::digest(b))
}

/// The path part of the API's base (`/api/1.5`).
fn base_path(base: &str) -> &str {
    let rest = base.split_once("://").map_or(base, |(_, r)| r);
    rest.find('/').map_or("", |i| rest[i..].trim_end_matches('/'))
}

fn query(params: &[(&str, String)]) -> String {
    params.iter().map(|(k, v)| format!("{k}={}", urlencoding::encode(v))).collect::<Vec<_>>().join("&")
}

/// A signed call's URL: the parameters, the session token, JSON, then the
/// signature over all of it.
pub(crate) fn signed_url(base: &str, call: &str, params: &[(&str, String)], creds: &Credentials) -> Result<String, CloudError> {
    let Credentials::MediaFire { session_token, secret_key, time } = creds else { return Err(CloudError::AuthRequired) };
    let mut all: Vec<(&str, String)> = params.to_vec();
    all.push(("session_token", session_token.clone()));
    all.push(("response_format", "json".into()));
    let uri = format!("{}/{call}?{}", base_path(base), query(&all));
    let signature = md5_hex(&format!("{}{time}{uri}", secret_key % 256));
    let origin = base.trim_end_matches('/').strip_suffix(base_path(base)).unwrap_or(base);
    Ok(format!("{origin}{uri}&signature={signature}"))
}

/// The `response` object of an answer, or what its error means.
fn answer(r: &CloudResponse, what: &str) -> Result<Value, CloudError> {
    let v: Value = serde_json::from_slice(&r.body).map_err(|_| match r.status {
        s if s >= 500 => CloudError::Temporary(format!("{what}: MediaFire answered {s}")),
        429 => CloudError::RateLimited { retry_after_secs: r.retry_after() },
        _ => CloudError::Permanent(format!("{what}: MediaFire's answer was not understood")),
    })?;
    let resp = v.get("response").cloned().unwrap_or(Value::Null);
    if resp.get("result").and_then(Value::as_str) == Some("Success") && r.ok() {
        return Ok(resp);
    }
    let code = resp.get("error").and_then(|e| e.as_u64().or_else(|| e.as_str().and_then(|s| s.parse().ok()))).unwrap_or(0);
    Err(error_for(code, r.status, what))
}

/// MediaFire's error codes, as the user can act on them.
pub(crate) fn error_for(code: u64, status: u16, what: &str) -> CloudError {
    match code {
        // The session token is missing, expired or invalid; the signature is
        // missing or invalid (a key out of step).
        104 | 105 | 127 | 215 => CloudError::AuthRequired,
        110 | 111 => CloudError::Mismatch(format!("{what}: MediaFire does not know the file")),
        112 | 113 | 259 => CloudError::InvalidDestination(format!("{what}: the folder is not there")),
        162 | 176 => CloudError::QuotaExceeded,
        _ if status == 429 => CloudError::RateLimited { retry_after_secs: None },
        _ if status >= 500 || code == 100 => CloudError::Temporary(format!("{what}: MediaFire answered {status}")),
        _ => CloudError::Permanent(format!("{what}: MediaFire refused it (error {code})")),
    }
}

fn s(v: &Value, p: &str) -> Option<String> {
    v.pointer(p).and_then(|x| match x {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

fn n(v: &Value, p: &str) -> Option<u64> {
    s(v, p).and_then(|x| x.trim().parse().ok())
}

/// Sign in: the email and password go to MediaFire once, for a session
/// token. They are not kept.
pub async fn sign_in(t: &dyn CloudTransport, base: &str, app: &MediaFireApp, email: &str, password: &str) -> Result<Credentials, CloudError> {
    let (email, password) = (email.trim(), password);
    if email.is_empty() || password.is_empty() {
        return Err(CloudError::Permanent("an email and a password are needed".into()));
    }
    let signature = crate::hash::sha1(format!("{email}{password}{}{}", app.application_id, app.api_key.as_deref().unwrap_or("")).as_bytes()).hex();
    let form = [
        ("email", email),
        ("password", password),
        ("application_id", app.application_id.as_str()),
        ("signature", signature.as_str()),
        ("token_version", "2"),
        ("response_format", "json"),
    ];
    let r = t.send(CloudRequest::new(Method::Post, format!("{}/user/get_session_token.php", base.trim_end_matches('/'))).form(&form).timeout(Duration::from_secs(30))).await?;
    // MediaFire answers a wrong password and an app it does not accept with
    // numbered errors; both are said as a refusal of the sign-in, with the
    // number, never with what was typed.
    let resp = answer(&r, "signing in").map_err(|e| match e {
        CloudError::AuthRequired => CloudError::Permanent("MediaFire did not accept the sign-in".into()),
        CloudError::Permanent(m) => CloudError::Permanent(m.replace("signing in: MediaFire refused it", "MediaFire did not accept the sign-in")),
        e => e,
    })?;
    let (Some(session_token), Some(secret_key), Some(time)) = (s(&resp, "/session_token"), n(&resp, "/secret_key"), s(&resp, "/time")) else {
        return Err(CloudError::Permanent("MediaFire's sign-in answer was not understood".into()));
    };
    Ok(Credentials::MediaFire { session_token, secret_key, time })
}

/// One signed call, on its own (a connection test): the credentials as they
/// are after it (the key may have turned).
pub async fn call_once(t: &dyn CloudTransport, base: &str, creds: &Credentials, call: &str, params: &[(&str, String)]) -> Result<(Value, Credentials), CloudError> {
    let mut creds = creds.clone();
    for second_key in [false, true] {
        let url = signed_url(base, call, params, &creds)?;
        let r = t.send(CloudRequest::new(Method::Get, url).timeout(Duration::from_secs(30))).await?;
        let out = answer(&r, call);
        let turned = out.as_ref().ok().and_then(|v| s(v, "/new_key")).as_deref() == Some("yes");
        match out {
            Ok(v) => {
                if turned {
                    rotate(&mut creds);
                }
                return Ok((v, creds));
            }
            Err(CloudError::AuthRequired) if !second_key && signature_refused(&r) => rotate(&mut creds),
            Err(e) => return Err(e),
        }
    }
    Err(CloudError::AuthRequired)
}

fn signature_refused(r: &CloudResponse) -> bool {
    let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
    n(&v, "/response/error") == Some(127)
}

fn rotate(c: &mut Credentials) {
    if let Credentials::MediaFire { secret_key, .. } = c {
        *secret_key = next_key(*secret_key);
    }
}

pub async fn user(t: &dyn CloudTransport, base: &str, creds: &Credentials) -> Result<(MediaFireUser, Credentials), CloudError> {
    let (v, creds) = call_once(t, base, creds, "user/get_info.php", &[]).await?;
    let clean = |x: Option<String>| x.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    Ok((
        MediaFireUser { email: clean(s(&v, "/user_info/email")), display: clean(s(&v, "/user_info/display_name")), used: n(&v, "/user_info/used_storage_size"), limit: n(&v, "/user_info/storage_limit") },
        creds,
    ))
}

/// A signed call during an export: retried by the driver's policy, the key
/// turned and kept when MediaFire says so.
async fn api(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, call: &'static str, params: &[(&str, String)], body: Option<(bytes::Bytes, Vec<(&'static str, String)>)>) -> Result<Value, CloudError> {
    let base = x.endpoints.mediafire.clone();
    let mut tried_next_key = false;
    loop {
        let url_for = |c: &Credentials| signed_url(&base, call, params, c);
        // Built before sending: a signature for the key as it is now.
        let url = url_for(&x.credentials)?;
        let request = {
            let body = body.clone();
            move |_: &Credentials| {
                let mut r = CloudRequest::new(if body.is_some() { Method::Post } else { Method::Get }, url.clone()).timeout(Duration::from_secs(if body.is_some() { 300 } else { 60 }));
                if let Some((bytes, headers)) = &body {
                    for (k, v) in headers {
                        r = r.header(k, v.clone());
                    }
                    r = r.header("Content-Type", "application/octet-stream").body(bytes.clone());
                }
                r
            }
        };
        // Errors are read from the body below, so a refusal is not retried as
        // a transport failure.
        let r = x.call(t, p, &request, &|r: &CloudResponse| if r.status >= 500 || r.status == 429 { crate::http::status_error(call, r) } else { None }).await?;
        match answer(&r, call) {
            Ok(v) => {
                if s(&v, "/new_key").as_deref() == Some("yes") {
                    let mut c = x.credentials.clone();
                    rotate(&mut c);
                    x.renewed(p, c);
                }
                return Ok(v);
            }
            Err(CloudError::AuthRequired) if !tried_next_key && signature_refused(&r) => {
                // An earlier answer that never arrived may have turned the key.
                tried_next_key = true;
                let mut c = x.credentials.clone();
                rotate(&mut c);
                x.credentials = c;
            }
            Err(e) => return Err(e),
        }
    }
}

/// The folder key for a path from the root, made as needed (`None`: the
/// root).
async fn folder_key(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<Option<String>, CloudError> {
    let mut parent: Option<String> = None;
    for name in crate::webdav::folder_segments(folder) {
        let mut found = None;
        for chunk in 1..=50u32 {
            let mut params = vec![("content_type", "folders".to_string()), ("chunk", chunk.to_string())];
            if let Some(k) = &parent {
                params.push(("folder_key", k.clone()));
            }
            let v = api(x, t, p, "folder/get_content.php", &params, None).await?;
            let folders = v.pointer("/folder_content/folders").and_then(Value::as_array).cloned().unwrap_or_default();
            found = folders.iter().find(|f| s(f, "/name").is_some_and(|n| n == name)).and_then(|f| s(f, "/folderkey"));
            if found.is_some() || s(&v, "/folder_content/more_chunks").as_deref() != Some("yes") {
                break;
            }
        }
        let key = match found {
            Some(k) => k,
            None => {
                let mut params = vec![("foldername", name.clone()), ("action_on_duplicate", "skip".to_string())];
                if let Some(k) = &parent {
                    params.push(("parent_key", k.clone()));
                }
                let v = api(x, t, p, "folder/create.php", &params, None).await?;
                s(&v, "/folder_key").or_else(|| s(&v, "/folderkey")).ok_or_else(|| CloudError::Permanent("MediaFire made the folder but did not say which it is".into()))?
            }
        };
        parent = Some(key);
    }
    Ok(parent)
}

/// Units the bitmap says MediaFire has (16 to a word, lowest bit first).
pub(crate) fn has_unit(words: &[u64], unit: u64) -> bool {
    words.get((unit / 16) as usize).is_some_and(|w| (w >> (unit % 16)) & 1 == 1)
}

fn bitmap(v: &Value) -> Vec<u64> {
    v.pointer("/resumable_upload/bitmap/words").and_then(Value::as_array).map(|a| a.iter().filter_map(|w| w.as_u64().or_else(|| w.as_str().and_then(|s| s.parse().ok()))).collect()).unwrap_or_default()
}

async fn local_sha256(x: &Export) -> Result<String, CloudError> {
    if let Some(h) = &x.identity.sha256 {
        return Ok(h.to_ascii_lowercase());
    }
    let cancelled = x.cancelled.clone();
    let stop = move || cancelled.load(std::sync::atomic::Ordering::Relaxed);
    crate::hash::hash_file(&x.path, &stop).await.map(|h| h.sha256).map_err(|e| if e.kind() == std::io::ErrorKind::Interrupted { CloudError::Cancelled } else { CloudError::LocalFile(e.to_string()) })
}

pub(crate) async fn upload(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<Finished, CloudError> {
    let total = x.identity.size;
    let hash = local_sha256(x).await?;
    let key = folder_key(x, t, p, folder).await?;
    let name = x.name.clone();
    let mut place = vec![("filename", name.clone()), ("size", total.to_string()), ("hash", hash.clone())];
    if let Some(k) = &key {
        place.push(("folder_key", k.clone()));
    }
    // A poll key from an earlier attempt: its units were all sent.
    let quickkey = if let UploadSession::MediaFire { poll_key } = x.session.clone() {
        poll(x, t, p, &poll_key).await?
    } else {
        let mut check = place.clone();
        check.push(("resumable", "yes".into()));
        let v = api(x, t, p, "upload/check.php", &check, None).await?;
        if s(&v, "/storage_limit_exceeded").as_deref() == Some("yes") {
            return Err(CloudError::QuotaExceeded);
        }
        if s(&v, "/file_exists").as_deref() == Some("yes") && x.conflict == Conflict::Fail {
            return Err(CloudError::AlreadyExists);
        }
        if s(&v, "/hash_exists").as_deref() == Some("yes") {
            // MediaFire holds these bytes already: the file is made from them,
            // and nothing is sent.
            let mut instant = place.clone();
            instant.push(("action_on_duplicate", "keep".into()));
            let v = api(x, t, p, "upload/instant.php", &instant, None).await?;
            x.committed = total;
            p.committed(total, &x.session);
            s(&v, "/quickkey").ok_or_else(|| CloudError::Permanent("MediaFire made the file but did not say which it is".into()))?
        } else {
            units(x, t, p, &v, &key, &hash).await?
        }
    };
    x.session = UploadSession::None;
    x.committed = total;
    p.committed(total, &x.session);
    let info = api(x, t, p, "file/get_info.php", &[("quick_key", quickkey.clone())], None).await?;
    let size = n(&info, "/file_info/size").ok_or_else(|| CloudError::Mismatch("MediaFire reported no size".into()))?;
    let stored_name = s(&info, "/file_info/filename").unwrap_or(name);
    let hash = s(&info, "/file_info/hash").filter(|h| h.len() == 64).map_or(RemoteHash::None, RemoteHash::Sha256);
    Ok(Finished { remote: RemoteFile { id: quickkey, name: stored_name, size, checked_by: None }, hash })
}

/// Send the units MediaFire lacks, then wait for the file.
async fn units(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, check: &Value, key: &Option<String>, hash: &str) -> Result<String, CloudError> {
    let total = x.identity.size;
    let unit_size = n(check, "/resumable_upload/unit_size").filter(|u| *u > 0).ok_or_else(|| CloudError::Permanent("MediaFire offered no resumable upload".into()))?;
    let count = n(check, "/resumable_upload/number_of_units").unwrap_or_else(|| total.div_ceil(unit_size).max(1));
    let mut words = bitmap(check);
    let mut poll_key = None;
    let have = (0..count).filter(|u| has_unit(&words, *u)).map(|u| unit_size.min(total.saturating_sub(u * unit_size))).sum::<u64>();
    x.committed = have;
    p.committed(have, &x.session);
    let mut params = vec![("action_on_duplicate", "keep".to_string())];
    if let Some(k) = key {
        params.push(("folder_key", k.clone()));
    }
    let all_there = count > 0 && (0..count).all(|u| has_unit(&words, u));
    for unit in 0..count {
        // Every unit is there but the file is not: the last one is sent
        // again, which is what makes MediaFire assemble it.
        if has_unit(&words, unit) && !(all_there && unit == count - 1) {
            continue;
        }
        let offset = unit * unit_size;
        let len = unit_size.min(total.saturating_sub(offset));
        let data = x.read_chunk(offset, len).await?;
        let headers = vec![
            ("x-filename", urlencoding::encode(&x.name).into_owned()),
            ("x-filesize", total.to_string()),
            ("x-filehash", hash.to_string()),
            ("x-unit-hash", sha256_hex(&data)),
            ("x-unit-id", unit.to_string()),
            ("x-unit-size", len.to_string()),
        ];
        let v = api(x, t, p, "upload/resumable.php", &params, Some((data, headers))).await?;
        if let Some(code) = n(&v, "/doupload/result").filter(|c| *c != 0) {
            return Err(upload_error(code));
        }
        if let Some(k) = s(&v, "/doupload/key").filter(|k| !k.is_empty()) {
            poll_key = Some(k);
        }
        let now = bitmap(&v);
        if !now.is_empty() {
            words = now;
        }
        if !has_unit(&words, unit) {
            // Not recorded as there: counted as sent (MediaFire's next check
            // is the judge), so progress moves.
            if let Some(w) = words.get_mut((unit / 16) as usize) {
                *w |= 1 << (unit % 16);
            } else {
                words.resize((unit / 16) as usize + 1, 0);
                words[(unit / 16) as usize] |= 1 << (unit % 16);
            }
        }
        x.committed = (x.committed + len).min(total);
        // Until every unit is there, MediaFire's own bitmap is what an
        // interrupted export goes on from; the poll key is kept only after.
        p.committed(x.committed, &x.session);
        x.pace(len).await?;
    }
    let poll_key = poll_key.ok_or_else(|| CloudError::Temporary("MediaFire did not say where the upload went; it will be checked again".into()))?;
    x.session = UploadSession::MediaFire { poll_key: poll_key.clone() };
    p.committed(total, &x.session);
    poll(x, t, p, &poll_key).await
}

/// `upload/resumable`'s and `poll_upload`'s numbered refusals.
fn upload_error(code: u64) -> CloudError {
    match code {
        13 => CloudError::AlreadyExists,
        14 => CloudError::InvalidDestination("the folder is not there".into()),
        15 => CloudError::QuotaExceeded,
        7 => CloudError::Mismatch("MediaFire found the file's checksum differs from what was sent".into()),
        c => CloudError::Permanent(format!("MediaFire refused the upload (code {c})")),
    }
}

/// Ask until the upload is a file (`status 99`), or refused.
async fn poll(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, poll_key: &str) -> Result<String, CloudError> {
    let mut wait = Duration::from_millis(500);
    for _ in 0..120 {
        let v = api(x, t, p, "upload/poll_upload.php", &[("key", poll_key.to_string())], None).await?;
        let result: i64 = s(&v, "/doupload/result").and_then(|r| r.trim().parse().ok()).unwrap_or(0);
        if result != 0 {
            // -20: the key is unknown (it expired); the upload starts again.
            x.session = UploadSession::None;
            return Err(if result == -20 { CloudError::Temporary("MediaFire no longer knows the upload; it starts again".into()) } else { upload_error(result.unsigned_abs()) });
        }
        if let Some(e) = n(&v, "/doupload/fileerror").filter(|e| *e != 0) {
            x.session = UploadSession::None;
            return Err(upload_error(e));
        }
        if n(&v, "/doupload/status") == Some(99) {
            return s(&v, "/doupload/quickkey").filter(|q| !q.is_empty()).ok_or_else(|| CloudError::Permanent("MediaFire finished the upload but did not say which file it is".into()));
        }
        x.sleep(wait).await?;
        wait = (wait * 2).min(Duration::from_secs(5));
    }
    Err(CloudError::Temporary("MediaFire is still processing the upload; it will be checked again".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_turns_as_mediafire_documents() {
        assert_eq!(next_key(1), 16807);
        assert_eq!(next_key(16807), 282_475_249);
        assert_eq!(next_key(2_147_483_646), (2_147_483_646u64 * 16807) % 2_147_483_647);
    }

    #[test]
    fn a_call_is_signed_over_its_path_and_query() {
        let creds = Credentials::MediaFire { session_token: "tok en".into(), secret_key: 9_316_931, time: "1359061000.8125".into() };
        let url = signed_url("https://www.mediafire.com/api/1.5", "user/get_info.php", &[], &creds).unwrap();
        let uri = "/api/1.5/user/get_info.php?session_token=tok%20en&response_format=json";
        assert!(url.starts_with(&format!("https://www.mediafire.com{uri}&signature=")), "{url}");
        // 9316931 mod 256 = 67, as MediaFire's own worked example.
        let expect = md5_hex(&format!("671359061000.8125{uri}"));
        assert!(url.ends_with(&expect));
    }

    #[test]
    fn the_bitmap_says_which_units_are_there() {
        let words = vec![0b1011u64, 1];
        assert!(has_unit(&words, 0) && has_unit(&words, 1) && !has_unit(&words, 2) && has_unit(&words, 3));
        assert!(has_unit(&words, 16) && !has_unit(&words, 17) && !has_unit(&words, 40));
    }

    #[test]
    fn errors_mean_what_the_user_can_do() {
        assert_eq!(error_for(105, 400, "x"), CloudError::AuthRequired);
        assert_eq!(error_for(127, 400, "x"), CloudError::AuthRequired);
        assert_eq!(error_for(162, 400, "x"), CloudError::QuotaExceeded);
        assert!(matches!(error_for(112, 400, "x"), CloudError::InvalidDestination(_)));
        assert!(error_for(100, 500, "x").is_transient());
    }
}
