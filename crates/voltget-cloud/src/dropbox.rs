// SPDX-License-Identifier: AGPL-3.0-only
//! Dropbox: an upload session (`upload_session/start`, `append_v2`,
//! `finish`), 8 MiB at a time, committed to a folder path.
//!
//! Dropbox keeps no status to ask an interrupted session about; the bytes
//! the export recorded as accepted are where it goes on, and an append at
//! the wrong place is answered with `incorrect_offset` and the right one. A
//! session Dropbox no longer has (sessions expire; `not_found`) starts
//! again, once, from the first byte. Done means Dropbox's `size` and
//! `content_hash` for the file match the local file. `Dropbox-API-Arg` is
//! JSON in a header, so it is sent ASCII.

use serde::Deserialize;
use serde_json::json;

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method};
use crate::upload::{bearer, header_json, Export, Finished, Progress, RemoteHash};
use crate::{CloudError, Conflict, RemoteFile, UploadSession};

pub const CHUNK: u64 = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct Started {
    session_id: String,
}

#[derive(Deserialize)]
struct Metadata {
    id: String,
    name: Option<String>,
    size: Option<u64>,
    content_hash: Option<String>,
}

/// Dropbox's error tag, from `{"error": {".tag": ..., ...}}` (nested once
/// for path errors).
fn tags(r: &CloudResponse) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

fn classify(what: &'static str) -> impl Fn(&CloudResponse) -> Option<CloudError> + Send + Sync {
    move |r| {
        if r.status == 409 {
            let t = tags(r);
            if t.contains("insufficient_space") {
                return Some(CloudError::QuotaExceeded);
            }
            if t.contains("\"conflict\"") {
                return Some(CloudError::AlreadyExists);
            }
            if t.contains("no_write_permission") || t.contains("malformed_path") || t.contains("disallowed_name") {
                return Some(CloudError::InvalidDestination(format!("{what}: the folder cannot be written")));
            }
            if t.contains("incorrect_offset") {
                // The caller reads the right offset from the answer.
                return None;
            }
            if t.contains("not_found") || t.contains("closed") {
                return Some(CloudError::Temporary("the upload session expired".into()));
            }
            return Some(CloudError::Permanent(format!("{what}: {}", r.text())));
        }
        if r.status == 400 {
            return Some(CloudError::Permanent(format!("{what}: Dropbox refused the request")));
        }
        crate::http::status_error(what, r)
    }
}

/// Dropbox says the session is not there (expired, or finished already):
/// `not_found` or `closed`, for an append, or under `lookup_failed` for a
/// finish.
fn session_gone(r: &CloudResponse) -> bool {
    if r.status != 409 {
        return false;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&r.body) else { return false };
    let tag = |p: &str| v.pointer(p).and_then(|t| t.as_str()).map(str::to_string);
    let lookup = match tag("/error/.tag").as_deref() {
        Some("lookup_failed") => tag("/error/lookup_failed/.tag"),
        other => other.map(str::to_string),
    };
    matches!(lookup.as_deref(), Some("not_found" | "closed"))
}

/// The offset Dropbox says the session is at, from `incorrect_offset`.
fn correct_offset(r: &CloudResponse) -> Option<u64> {
    let v: serde_json::Value = serde_json::from_slice(&r.body).ok()?;
    v.pointer("/error/correct_offset").or_else(|| v.pointer("/error/lookup_failed/correct_offset")).and_then(|o| o.as_u64())
}

fn folder_path(folder: &str, name: &str) -> String {
    let mut parts: Vec<&str> = folder.split(['/', '\\']).map(str::trim).filter(|s| !s.is_empty()).collect();
    parts.push(name);
    format!("/{}", parts.join("/"))
}

/// Why one pass over a session stopped without a file.
enum Stop {
    /// Dropbox no longer has the session.
    Gone,
    Error(CloudError),
}

impl From<CloudError> for Stop {
    fn from(e: CloudError) -> Self {
        Stop::Error(e)
    }
}

pub(crate) async fn upload(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<Finished, CloudError> {
    let resumed = matches!(x.session, UploadSession::Dropbox { .. });
    let expired = || CloudError::Temporary("the upload session expired".into());
    match session(x, t, p, folder).await {
        Ok(f) => Ok(f),
        Err(Stop::Error(e)) => Err(e),
        // A session carried over from before may have expired: start again,
        // once. One begun in this pass that vanished is not retried here.
        Err(Stop::Gone) if resumed => {
            tracing::info!("Dropbox no longer has the upload session; starting it again");
            x.session = UploadSession::None;
            x.committed = 0;
            p.committed(0, &x.session);
            match session(x, t, p, folder).await {
                Ok(f) => Ok(f),
                Err(Stop::Error(e)) => Err(e),
                Err(Stop::Gone) => Err(expired()),
            }
        }
        Err(Stop::Gone) => Err(expired()),
    }
}

/// One pass: start (or continue) the session, append what it lacks, and
/// commit it.
async fn session(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<Finished, Stop> {
    let total = x.identity.size;
    let content = x.endpoints.dropbox_content.clone();
    let chunk = x.chunk(CHUNK);
    let (session_id, mut offset) = match &x.session {
        UploadSession::Dropbox { session_id } => (session_id.clone(), x.committed),
        _ => {
            let len = chunk.min(total);
            let data = x.read_chunk(0, len).await?;
            let url = format!("{content}/2/files/upload_session/start");
            let arg = header_json(&json!({ "close": false }));
            let r = x
                .call(
                    t,
                    p,
                    &|c| CloudRequest::new(Method::Post, &url).bearer(bearer(c)).header("Content-Type", "application/octet-stream").header("Dropbox-API-Arg", arg.clone()).body(data.clone()).timeout(std::time::Duration::from_secs(300)),
                    &classify("starting the upload"),
                )
                .await?;
            let s: Started = r.json("the new upload session")?;
            x.session = UploadSession::Dropbox { session_id: s.session_id.clone() };
            x.committed = len;
            p.committed(len, &x.session);
            x.pace(len).await?;
            (s.session_id, len)
        }
    };
    let append = format!("{content}/2/files/upload_session/append_v2");
    let ours = |r: &CloudResponse| if session_gone(r) { None } else { classify("uploading a chunk")(r) };
    while offset < total {
        let len = chunk.min(total - offset);
        let data = x.read_chunk(offset, len).await?;
        let arg = header_json(&json!({ "cursor": { "session_id": session_id, "offset": offset }, "close": false }));
        let r = x
            .call(
                t,
                p,
                &|c| CloudRequest::new(Method::Post, &append).bearer(bearer(c)).header("Content-Type", "application/octet-stream").header("Dropbox-API-Arg", arg.clone()).body(data.clone()).timeout(std::time::Duration::from_secs(300)),
                &ours,
            )
            .await?;
        if session_gone(&r) {
            return Err(Stop::Gone);
        }
        if r.ok() {
            offset += len;
        } else {
            // incorrect_offset: Dropbox has a different amount; go on from it.
            offset = correct_offset(&r).ok_or_else(|| CloudError::Permanent("Dropbox gave no offset to continue from".into()))?;
        }
        x.committed = offset;
        p.committed(offset, &x.session);
        x.pace(len).await?;
    }
    let path = folder_path(folder, &x.name);
    let arg = header_json(&json!({
        "cursor": { "session_id": session_id, "offset": total },
        "commit": { "path": path, "mode": "add", "autorename": x.conflict == Conflict::KeepBoth, "mute": true }
    }));
    let url = format!("{content}/2/files/upload_session/finish");
    let r = x
        .call(
            t,
            p,
            &|c| CloudRequest::new(Method::Post, &url).bearer(bearer(c)).header("Content-Type", "application/octet-stream").header("Dropbox-API-Arg", arg.clone()),
            &|r: &CloudResponse| if session_gone(r) { None } else { classify("committing the upload")(r) },
        )
        .await?;
    if session_gone(&r) {
        return Err(Stop::Gone);
    }
    if !r.ok() {
        return Err(CloudError::Permanent("Dropbox did not commit the upload".into()).into());
    }
    let m: Metadata = r.json("the committed file")?;
    let size = m.size.ok_or_else(|| CloudError::Mismatch("Dropbox reported no size".into()))?;
    Ok(Finished {
        remote: RemoteFile { id: m.id, name: m.name.unwrap_or_default(), size, checked_by: None },
        hash: m.content_hash.map_or(RemoteHash::None, RemoteHash::Dropbox),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_and_a_name_make_one_absolute_path() {
        assert_eq!(folder_path("VoltGet/2026", "a.zip"), "/VoltGet/2026/a.zip");
        assert_eq!(folder_path("/", "a.zip"), "/a.zip");
        assert_eq!(folder_path("", "a.zip"), "/a.zip");
    }

    #[test]
    fn a_gone_session_is_told_from_other_refusals() {
        let r = |body: &str| CloudResponse { status: 409, body: bytes::Bytes::from(body.to_string()), ..Default::default() };
        assert!(session_gone(&r(r#"{"error":{".tag":"not_found"}}"#)));
        assert!(session_gone(&r(r#"{"error":{".tag":"lookup_failed","lookup_failed":{".tag":"not_found"}}}"#)));
        assert!(session_gone(&r(r#"{"error":{".tag":"closed"}}"#)));
        assert!(!session_gone(&r(r#"{"error":{".tag":"incorrect_offset","correct_offset":42}}"#)));
        assert!(!session_gone(&r(r#"{"error":{".tag":"path","path":{".tag":"conflict"}}}"#)));
        assert!(!session_gone(&r(r#"{"error":{".tag":"path","path":{".tag":"insufficient_space"}}}"#)));
        assert!(!session_gone(&CloudResponse { status: 404, ..Default::default() }));
    }
}
