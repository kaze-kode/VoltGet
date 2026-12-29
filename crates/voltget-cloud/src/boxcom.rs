// SPDX-License-Identifier: AGPL-3.0-only
//! Box (Content API 2.0): a file in a folder path from the account's root
//! ("All Files", folder `0`), made as needed.
//!
//! * **Small files** (under Box's 20 MB minimum for chunked uploads) go in
//!   one `multipart/form-data` request, read from the file as it is sent.
//! * **Large files** go through an upload session: Box names the part size;
//!   each part is sent with its SHA-1 (`Digest: sha=`), and the session is
//!   committed with the whole file's SHA-1 and the parts Box accepted. An
//!   interrupted export asks Box which parts it has (sessions live a week)
//!   and sends the rest; a session Box no longer has starts again, once.
//! * **Before the bytes go**, Box's preflight check (`OPTIONS
//!   /files/content`) says whether the name is free and the account can take
//!   the file (its size limit, its storage).
//! * **Never replaced**: Box refuses a name in use (`item_name_in_use`);
//!   "keep both" then takes the next free ` (n)` name, "fail" stops.
//! * **Done means verified**: Box's SHA-1 of the stored file is compared
//!   with the local file's.
//!
//! Sign-in is OAuth 2.0 with the authorization code; the exchange and every
//! refresh go through the build's token service, which holds the app's
//! client secret (see `oauth`). The access token goes only to Box's API and
//! upload hosts.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method};
use crate::upload::{bearer, Export, Finished, Progress, RemoteHash};
use crate::{CloudError, Conflict, RemoteFile, UploadSession};

/// Box's smallest file for a chunked upload.
pub const CHUNKED_FROM: u64 = 20_000_000;

/// A part Box accepted, as it described it (and as the commit repeats it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub part_id: String,
    pub offset: u64,
    pub size: u64,
    pub sha1: String,
}

/// What a Box error answer says.
fn code_of(r: &CloudResponse) -> String {
    serde_json::from_slice::<Value>(&r.body).ok().and_then(|v| v.get("code").and_then(Value::as_str).map(str::to_string)).unwrap_or_default()
}

pub(crate) fn classify(what: &'static str) -> impl Fn(&CloudResponse) -> Option<CloudError> + Send + Sync {
    move |r| status(what, r)
}

pub(crate) fn status(what: &str, r: &CloudResponse) -> Option<CloudError> {
    if r.ok() {
        return None;
    }
    let code = code_of(r);
    Some(match (r.status, code.as_str()) {
        (401, _) => CloudError::AuthRequired,
        (403, "storage_limit_exceeded") | (507, _) => CloudError::QuotaExceeded,
        (413, _) | (403, "file_size_limit_exceeded") => CloudError::Permanent(format!("{what}: the file is bigger than this Box account accepts")),
        (403, _) => CloudError::InvalidDestination(format!("{what}: this account may not add files there")),
        (404, _) => CloudError::InvalidDestination(format!("{what}: the folder is not there")),
        (409, "item_name_in_use") => CloudError::AlreadyExists,
        (429, _) => CloudError::RateLimited { retry_after_secs: r.retry_after() },
        _ => return crate::http::status_error(what, r),
    })
}

/// The folder id for a path from the root, made as needed.
pub(crate) async fn folder_id(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<String, CloudError> {
    let api = x.endpoints.box_api.trim_end_matches('/').to_string();
    let mut parent = "0".to_string();
    for name in crate::webdav::folder_segments(folder) {
        let mut found = None;
        let mut offset = 0u64;
        while found.is_none() && offset < 100_000 {
            let url = format!("{api}/folders/{parent}/items?fields=id,type,name&limit=1000&offset={offset}");
            let r = x.call(t, p, &|c| CloudRequest::new(Method::Get, &url).bearer(bearer(c)), &classify("looking for the folder")).await?;
            let v: Value = r.json("the folder's contents")?;
            let entries = v.get("entries").and_then(Value::as_array).cloned().unwrap_or_default();
            found = entries.iter().find(|e| e.get("type").and_then(Value::as_str) == Some("folder") && e.get("name").and_then(Value::as_str) == Some(name.as_str())).and_then(|e| e.get("id").and_then(Value::as_str)).map(str::to_string);
            let total = v.get("total_count").and_then(Value::as_u64).unwrap_or(0);
            offset += 1000;
            if offset >= total {
                break;
            }
        }
        let id = match found {
            Some(id) => id,
            None => {
                let body = json!({ "name": name, "parent": { "id": parent } });
                let url = format!("{api}/folders");
                let r = x
                    .call(t, p, &|c| CloudRequest::new(Method::Post, &url).bearer(bearer(c)).json(&body), &|r: &CloudResponse| if r.status == 409 { None } else { status("making the folder", r) })
                    .await?;
                let v: Value = r.json("the new folder")?;
                if r.status == 409 {
                    // Made meanwhile (by another export): use it.
                    v.pointer("/context_info/conflicts/0/id").or_else(|| v.pointer("/context_info/conflicts/id")).and_then(Value::as_str).map(str::to_string).ok_or_else(|| CloudError::InvalidDestination("the folder's name is taken by a file".into()))?
                } else {
                    v.get("id").and_then(Value::as_str).map(str::to_string).ok_or_else(|| CloudError::Permanent("Box made the folder but did not say which it is".into()))?
                }
            }
        };
        parent = id;
    }
    Ok(parent)
}

/// Box's preflight: may a file of this name and size go into this folder?
/// `Ok(false)`: the name is in use.
async fn preflight(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, parent: &str, name: &str) -> Result<bool, CloudError> {
    let url = format!("{}/files/content", x.endpoints.box_api.trim_end_matches('/'));
    let body = json!({ "name": name, "size": x.identity.size, "parent": { "id": parent } });
    let r = x.call(t, p, &|c| CloudRequest::new(Method::Options, &url).bearer(bearer(c)).json(&body), &|r: &CloudResponse| if r.status == 409 { None } else { status("checking the upload", r) }).await?;
    Ok(r.status != 409)
}

/// The name to upload as: its own, or with "keep both" the first free
/// numbered one.
async fn free_name(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, parent: &str, skip: u32) -> Result<String, CloudError> {
    for n in (1 + skip)..=100u32 {
        let name = if n == 1 { x.name.clone() } else { crate::webdav::numbered(&x.name, n) };
        if preflight(x, t, p, parent, &name).await? {
            return Ok(name);
        }
        if x.conflict == Conflict::Fail {
            return Err(CloudError::AlreadyExists);
        }
    }
    Err(CloudError::Permanent("a hundred files of that name are already there".into()))
}

fn finished(v: &Value) -> Result<Finished, CloudError> {
    let e = v.pointer("/entries/0").cloned().ok_or_else(|| CloudError::Permanent("Box did not describe the uploaded file".into()))?;
    let size = e.get("size").and_then(Value::as_u64).ok_or_else(|| CloudError::Mismatch("Box reported no size".into()))?;
    Ok(Finished {
        remote: RemoteFile { id: e.get("id").and_then(Value::as_str).unwrap_or_default().to_string(), name: e.get("name").and_then(Value::as_str).unwrap_or_default().to_string(), size, checked_by: None },
        hash: e.get("sha1").and_then(Value::as_str).filter(|h| h.len() == 40).map_or(RemoteHash::None, |h| RemoteHash::Sha1(h.to_ascii_lowercase())),
    })
}

pub(crate) async fn upload(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<Finished, CloudError> {
    let parent = folder_id(x, t, p, folder).await?;
    if x.identity.size >= CHUNKED_FROM || matches!(x.session, UploadSession::Box { .. }) {
        let resumed = matches!(x.session, UploadSession::Box { .. });
        let gone = || CloudError::Temporary("the upload session expired".into());
        match chunked(x, t, p, &parent).await {
            Ok(f) => Ok(f),
            Err(Stop::Error(e)) => Err(e),
            Err(Stop::Gone) if resumed => {
                tracing::info!("Box no longer has the upload session; starting it again");
                x.session = UploadSession::None;
                x.committed = 0;
                p.committed(0, &x.session);
                match chunked(x, t, p, &parent).await {
                    Ok(f) => Ok(f),
                    Err(Stop::Error(e)) => Err(e),
                    Err(Stop::Gone) => Err(gone()),
                }
            }
            Err(Stop::Gone) => Err(gone()),
        }
    } else {
        small(x, t, p, &parent).await
    }
}

async fn small(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, parent: &str) -> Result<Finished, CloudError> {
    let total = x.identity.size;
    let url = format!("{}/files/content?fields=id,name,size,sha1", x.endpoints.box_upload.trim_end_matches('/'));
    let path = x.path.clone();
    for skip in 0..5u32 {
        let name = free_name(x, t, p, parent, skip).await?;
        let attributes = json!({ "name": name, "parent": { "id": parent } }).to_string();
        let r = x
            .call(
                t,
                p,
                &|c| CloudRequest::new(Method::Post, &url).bearer(bearer(c)).multipart_file(&[("attributes", attributes.as_str())], &name, &path, total).timeout(Duration::from_secs(120 + total / (128 * 1024))),
                &|r: &CloudResponse| if r.status == 409 { None } else { status("sending the file", r) },
            )
            .await?;
        if r.status == 409 {
            if x.conflict == Conflict::Fail {
                return Err(CloudError::AlreadyExists);
            }
            continue;
        }
        x.committed = total;
        p.committed(total, &x.session);
        x.pace(total).await?;
        return finished(&r.json("the uploaded file")?);
    }
    Err(CloudError::Permanent("Box kept refusing the file's name".into()))
}

/// Why a chunked pass stopped without a file.
enum Stop {
    /// Box no longer has the session.
    Gone,
    Error(CloudError),
}

impl From<CloudError> for Stop {
    fn from(e: CloudError) -> Self {
        Stop::Error(e)
    }
}

async fn chunked(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, parent: &str) -> Result<Finished, Stop> {
    let total = x.identity.size;
    let up = x.endpoints.box_upload.trim_end_matches('/').to_string();
    let (session_id, part_size, mut parts) = match x.session.clone() {
        UploadSession::Box { session_id, part_size, .. } => {
            // Box's own list of the parts it has.
            let url = format!("{up}/files/upload_sessions/{session_id}/parts?limit=1000");
            let r = x.call(t, p, &|c| CloudRequest::new(Method::Get, &url).bearer(bearer(c)), &|r: &CloudResponse| if r.status == 404 { None } else { status("looking at the upload", r) }).await?;
            if r.status == 404 {
                return Err(Stop::Gone);
            }
            let v: Value = r.json("the upload's parts")?;
            let parts: Vec<Part> = v.get("entries").cloned().and_then(|e| serde_json::from_value(e).ok()).unwrap_or_default();
            (session_id, part_size, parts)
        }
        _ => {
            let mut opened = None;
            for skip in 0..5u32 {
                let name = free_name(x, t, p, parent, skip).await?;
                let body = json!({ "folder_id": parent, "file_size": total, "file_name": name });
                let url = format!("{up}/files/upload_sessions");
                let r = x.call(t, p, &|c| CloudRequest::new(Method::Post, &url).bearer(bearer(c)).json(&body), &|r: &CloudResponse| if r.status == 409 { None } else { status("starting the upload", r) }).await?;
                if r.status == 409 {
                    if x.conflict == Conflict::Fail {
                        return Err(CloudError::AlreadyExists.into());
                    }
                    continue;
                }
                let v: Value = r.json("the new upload session")?;
                let id = v.get("id").and_then(Value::as_str).map(str::to_string).ok_or_else(|| CloudError::Permanent("Box opened no upload session".into()))?;
                let size = v.get("part_size").and_then(Value::as_u64).filter(|s| *s > 0).ok_or_else(|| CloudError::Permanent("Box named no part size".into()))?;
                opened = Some((id, size));
                break;
            }
            let (id, size) = opened.ok_or_else(|| CloudError::Permanent("Box kept refusing the file's name".into()))?;
            x.session = UploadSession::Box { session_id: id.clone(), part_size: size, parts: Vec::new() };
            x.committed = 0;
            p.committed(0, &x.session);
            (id, size, Vec::new())
        }
    };
    let part_size = x.chunk(part_size);
    parts.retain(|q| q.offset % part_size == 0 && q.size == part_size.min(total - q.offset.min(total)));
    parts.sort_by_key(|q| q.offset);
    parts.dedup_by_key(|q| q.offset);
    let url = format!("{up}/files/upload_sessions/{session_id}");
    let have = |parts: &[Part]| parts.iter().map(|q| q.size).sum::<u64>();
    x.session = UploadSession::Box { session_id: session_id.clone(), part_size, parts: parts.clone() };
    x.committed = have(&parts);
    p.committed(x.committed, &x.session);
    let mut offset = 0u64;
    while offset < total {
        let len = part_size.min(total - offset);
        if parts.iter().any(|q| q.offset == offset) {
            offset += len;
            continue;
        }
        let data = x.read_chunk(offset, len).await?;
        let digest = crate::hash::sha1(&data).base64();
        let range = format!("bytes {}-{}/{total}", offset, offset + len - 1);
        let r = x
            .call(
                t,
                p,
                &|c| {
                    CloudRequest::new(Method::Put, &url)
                        .bearer(bearer(c))
                        .header("Content-Type", "application/octet-stream")
                        .header("Digest", format!("sha={digest}"))
                        .header("Content-Range", range.clone())
                        .body(data.clone())
                        .timeout(Duration::from_secs(300))
                },
                &|r: &CloudResponse| if r.status == 404 { None } else { status("sending a part", r) },
            )
            .await?;
        if r.status == 404 {
            return Err(Stop::Gone);
        }
        let v: Value = r.json("the sent part")?;
        let part: Part = v.get("part").cloned().and_then(|q| serde_json::from_value(q).ok()).ok_or_else(|| CloudError::Permanent("Box did not describe the part it took".into()))?;
        if part.offset != offset || part.size != len {
            return Err(CloudError::Mismatch("Box recorded a part other than the one sent".into()).into());
        }
        parts.push(part);
        offset += len;
        x.committed = have(&parts);
        x.session = UploadSession::Box { session_id: session_id.clone(), part_size, parts: parts.clone() };
        p.committed(x.committed, &x.session);
        x.pace(len).await?;
    }
    // The whole file's SHA-1, read once more: a resumed session's earlier
    // parts were not read in this run.
    let cancelled = x.cancelled.clone();
    let stop = move || cancelled.load(std::sync::atomic::Ordering::Relaxed);
    let whole = crate::hash::sha1_file(&x.path, &stop).await.map_err(|e| if e.kind() == std::io::ErrorKind::Interrupted { CloudError::Cancelled } else { CloudError::LocalFile(e.to_string()) })?;
    let whole = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hex::decode(&whole).unwrap_or_default());
    let body = json!({ "parts": parts });
    let commit = format!("{url}/commit?fields=id,name,size,sha1");
    // Box may answer `202` while it assembles: ask again after the wait it
    // names.
    for _ in 0..60 {
        let r = x
            .call(
                t,
                p,
                &|c| CloudRequest::new(Method::Post, &commit).bearer(bearer(c)).header("Digest", format!("sha={whole}")).json(&body).timeout(Duration::from_secs(300)),
                &|r: &CloudResponse| if r.status == 404 { None } else { status("finishing the upload", r) },
            )
            .await?;
        if r.status == 404 {
            return Err(Stop::Gone);
        }
        if r.status == 202 {
            x.sleep(Duration::from_secs(r.retry_after().unwrap_or(2).clamp(1, 30))).await?;
            continue;
        }
        x.session = UploadSession::None;
        return Ok(finished(&r.json("the uploaded file")?)?);
    }
    Err(CloudError::Temporary("Box is still assembling the file; it will be checked again".into()).into())
}

/// Give up an upload session that will not be finished. Best effort.
pub async fn abort(t: &dyn CloudTransport, upload_base: &str, creds: &crate::Credentials, session: &UploadSession) -> Result<(), CloudError> {
    let UploadSession::Box { session_id, .. } = session else { return Ok(()) };
    let r = t.send(CloudRequest::new(Method::Delete, format!("{}/files/upload_sessions/{session_id}", upload_base.trim_end_matches('/'))).bearer(bearer(creds)).timeout(Duration::from_secs(30))).await?;
    match r.status {
        200..=299 | 404 => Ok(()),
        _ => Err(status("abandoning the upload", &r).unwrap_or_else(|| CloudError::Permanent("Box did not abandon the upload".into()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_refusals_mean_what_the_user_can_do() {
        let r = |status: u16, code: &str| CloudResponse { status, body: bytes::Bytes::from(format!(r#"{{"type":"error","code":"{code}"}}"#)), ..Default::default() };
        assert_eq!(status("x", &r(409, "item_name_in_use")), Some(CloudError::AlreadyExists));
        assert_eq!(status("x", &r(403, "storage_limit_exceeded")), Some(CloudError::QuotaExceeded));
        assert!(matches!(status("x", &r(403, "access_denied_insufficient_permissions")), Some(CloudError::InvalidDestination(_))));
        assert!(matches!(status("x", &r(403, "file_size_limit_exceeded")), Some(CloudError::Permanent(_))));
        assert_eq!(status("x", &r(401, "unauthorized")), Some(CloudError::AuthRequired));
        assert_eq!(status("x", &r(201, "")), None);
    }
}
