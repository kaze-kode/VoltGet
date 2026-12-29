// SPDX-License-Identifier: AGPL-3.0-only
//! Google Drive (API v3): a resumable upload session, filled in 8 MiB
//! chunks, into a folder VoltGet creates in My Drive.
//!
//! VoltGet asks only for `drive.file`: it sees the files and folders it
//! created and nothing else in the Drive. So the destination is a folder it
//! owns, found by name (created the first time). An interrupted upload asks
//! the session how much it has (`Content-Range: bytes */total`) and goes on
//! from there; a session Google has forgotten starts again. Done means
//! Google's own `size` and `sha256Checksum` for the file match the local
//! file.
//!
//! Drive holds two files of one name side by side and never overwrites, so
//! "keep both" needs nothing. "Fail" looks in the folder first and stops if
//! a file of that name is there; `drive.file` lets VoltGet see only what it
//! created, so a file the user put in that folder by other means is not
//! seen, and both are then kept (nothing is ever overwritten).

use serde::Deserialize;

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method};
use crate::upload::{bearer, Export, Finished, Progress, RemoteHash};
use crate::{CloudError, Conflict, RemoteFile, UploadSession};

/// A multiple of 256 KiB, as Drive requires for every chunk but the last.
pub const CHUNK: u64 = 8 * 1024 * 1024;
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

#[derive(Deserialize)]
struct DriveFile {
    id: String,
    name: Option<String>,
    size: Option<String>,
    #[serde(rename = "sha256Checksum")]
    sha256: Option<String>,
}

#[derive(Deserialize)]
struct FileList {
    files: Vec<DriveFile>,
}

/// What Drive's errors mean.
fn classify(what: &'static str) -> impl Fn(&CloudResponse) -> Option<CloudError> + Send + Sync {
    move |r| {
        if r.status == 403 || r.status == 429 {
            let body = String::from_utf8_lossy(&r.body);
            // The Drive is full; versus the API's own request quotas, which
            // pass ("quotaExceeded", "rateLimitExceeded").
            if body.contains("storageQuotaExceeded") {
                return Some(CloudError::QuotaExceeded);
            }
            if body.contains("ateLimitExceeded") || body.contains("quotaExceeded") || r.status == 429 {
                return Some(CloudError::RateLimited { retry_after_secs: r.retry_after() });
            }
            if body.contains("insufficientFilePermissions") || body.contains("insufficientPermissions") {
                return Some(CloudError::AuthRequired);
            }
        }
        crate::http::status_error(what, r)
    }
}

fn finished(r: &CloudResponse) -> Result<Finished, CloudError> {
    let f: DriveFile = r.json("the finished upload")?;
    let size = f.size.as_deref().and_then(|s| s.parse().ok()).ok_or_else(|| CloudError::Mismatch("Google Drive reported no size".into()))?;
    Ok(Finished {
        remote: RemoteFile { id: f.id, name: f.name.unwrap_or_default(), size, checked_by: None },
        hash: f.sha256.map_or(RemoteHash::None, RemoteHash::Sha256),
    })
}

/// The id of the folder VoltGet keeps exports in, made if it is not there.
/// An empty name is My Drive itself.
async fn folder_id(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<String, CloudError> {
    let name = folder.trim().trim_matches('/');
    if name.is_empty() {
        return Ok("root".into());
    }
    let api = x.endpoints.google_api.clone();
    let q = format!("name = '{}' and mimeType = '{FOLDER_MIME}' and trashed = false", quoted(name));
    let url = format!("{api}/drive/v3/files?q={}&spaces=drive&fields=files(id,name)", urlencoding::encode(&q));
    let r = x.call(t, p, &|c| CloudRequest::new(Method::Get, &url).bearer(bearer(c)), &classify("finding the folder")).await?;
    let list: FileList = r.json("the folder search")?;
    if let Some(f) = list.files.into_iter().next() {
        return Ok(f.id);
    }
    let create = serde_json::json!({ "name": name, "mimeType": FOLDER_MIME });
    let url = format!("{api}/drive/v3/files?fields=id");
    let r = x.call(t, p, &|c| CloudRequest::new(Method::Post, &url).bearer(bearer(c)).json(&create), &classify("making the folder")).await?;
    let f: DriveFile = r.json("the new folder")?;
    Ok(f.id)
}

/// A value for a Drive query's single-quoted string.
fn quoted(v: &str) -> String {
    v.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Whether the folder already holds a file of this name that VoltGet can
/// see. Drive keeps two files of one name side by side, so "keep both"
/// never asks; "fail" does. Under `drive.file` VoltGet sees only the files
/// it created, so those are what it fails against.
async fn name_taken(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, parent: &str) -> Result<bool, CloudError> {
    let q = format!("name = '{}' and '{}' in parents and mimeType != '{FOLDER_MIME}' and trashed = false", quoted(&x.name), quoted(parent));
    let url = format!("{}/drive/v3/files?q={}&spaces=drive&fields=files(id,name)&pageSize=1", x.endpoints.google_api, urlencoding::encode(&q));
    let r = x.call(t, p, &|c| CloudRequest::new(Method::Get, &url).bearer(bearer(c)), &classify("checking the name is free")).await?;
    let list: FileList = r.json("the name search")?;
    Ok(!list.files.is_empty())
}

enum Status {
    At(u64),
    Done(Finished),
    Gone,
}

/// How far a session has got: `308` with the `Range` it holds, or the
/// finished file, or `404` for a session Google no longer has.
async fn status(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, uri: &str, total: u64) -> Result<Status, CloudError> {
    let uri = uri.to_string();
    let r = x
        .call(
            t,
            p,
            &|c| CloudRequest::new(Method::Put, &uri).bearer(bearer(c)).header("Content-Range", format!("bytes */{total}")),
            &|r: &CloudResponse| match r.status {
                200 | 201 | 308 | 404 | 410 => None,
                _ => classify("asking how far the upload got")(r),
            },
        )
        .await?;
    Ok(match r.status {
        308 => Status::At(range_end(&r)),
        404 | 410 => Status::Gone,
        _ => Status::Done(finished(&r)?),
    })
}

/// The byte after the last one a `308` says the session holds.
fn range_end(r: &CloudResponse) -> u64 {
    r.header("range").and_then(|v| v.rsplit('-').next()).and_then(|e| e.trim().parse::<u64>().ok()).map_or(0, |e| e + 1)
}

pub(crate) async fn upload(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<Finished, CloudError> {
    let total = x.identity.size;
    let mut offset = 0u64;
    let mut uri = match &x.session {
        UploadSession::GoogleDrive { session_uri } => Some(session_uri.clone()),
        _ => None,
    };
    if let Some(u) = uri.clone() {
        match status(x, t, p, &u, total).await? {
            Status::Done(f) => return Ok(f),
            Status::At(at) => offset = at,
            Status::Gone => {
                tracing::info!("Google Drive no longer has the upload session; starting it again");
                uri = None;
            }
        }
    }
    let uri = match uri {
        Some(u) => u,
        None => {
            let parent = folder_id(x, t, p, folder).await?;
            if x.conflict == Conflict::Fail && name_taken(x, t, p, &parent).await? {
                return Err(CloudError::AlreadyExists);
            }
            let meta = serde_json::json!({ "name": x.name, "parents": [parent] });
            let url = format!("{}/upload/drive/v3/files?uploadType=resumable&fields=id,name,size,sha256Checksum", x.endpoints.google_upload);
            let r = x
                .call(
                    t,
                    p,
                    &|c| {
                        CloudRequest::new(Method::Post, &url)
                            .bearer(bearer(c))
                            .header("X-Upload-Content-Length", total.to_string())
                            .header("X-Upload-Content-Type", "application/octet-stream")
                            .json(&meta)
                    },
                    &classify("starting the upload"),
                )
                .await?;
            let u = r.header("location").ok_or_else(|| CloudError::Permanent("Google Drive started no upload session".into()))?.to_string();
            x.session = UploadSession::GoogleDrive { session_uri: u.clone() };
            offset = 0;
            p.committed(0, &x.session);
            u
        }
    };
    let chunk = x.chunk(CHUNK);
    loop {
        let len = chunk.min(total - offset.min(total));
        let data = x.read_chunk(offset, len).await?;
        let range = if total == 0 { "bytes */0".to_string() } else { format!("bytes {offset}-{}/{total}", offset + len - 1) };
        let r = x
            .call(
                t,
                p,
                &|c| CloudRequest::new(Method::Put, &uri).bearer(bearer(c)).header("Content-Range", range.clone()).body(data.clone()).timeout(std::time::Duration::from_secs(300)),
                &|r: &CloudResponse| match r.status {
                    200 | 201 | 308 => None,
                    404 | 410 => Some(CloudError::Temporary("the upload session expired".into())),
                    _ => classify("uploading a chunk")(r),
                },
            )
            .await?;
        if r.status != 308 {
            return finished(&r);
        }
        offset = range_end(&r);
        x.committed = offset;
        p.committed(offset, &x.session);
        x.pace(len).await?;
    }
}
