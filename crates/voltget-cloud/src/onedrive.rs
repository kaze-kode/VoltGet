// SPDX-License-Identifier: AGPL-3.0-only
//! OneDrive through Microsoft Graph: an upload session, filled in 10 MiB
//! fragments (a multiple of 320 KiB, as Graph requires), into a folder path
//! made as needed.
//!
//! The session's `uploadUrl` takes no token: it is one, so it is sealed
//! with the rest of the session and never logged. An interrupted upload
//! asks the session for `nextExpectedRanges`; a session Graph no longer
//! has starts again. Done means Graph's `size` and `quickXorHash` for the
//! item match the local file.

use serde::Deserialize;

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method};
use crate::upload::{bearer, Export, Finished, Progress, RemoteHash};
use crate::{CloudError, Conflict, RemoteFile, UploadSession};

/// 32 x 320 KiB.
pub const CHUNK: u64 = 10 * 1024 * 1024;

#[derive(Deserialize)]
struct Item {
    id: String,
    name: Option<String>,
    size: Option<u64>,
    file: Option<FileFacet>,
}

#[derive(Deserialize)]
struct FileFacet {
    hashes: Option<Hashes>,
}

#[derive(Deserialize)]
struct Hashes {
    #[serde(rename = "quickXorHash")]
    quick_xor: Option<String>,
}

#[derive(Deserialize)]
struct Session {
    #[serde(rename = "uploadUrl")]
    upload_url: Option<String>,
    #[serde(rename = "nextExpectedRanges", default)]
    next: Vec<String>,
}

fn classify(what: &'static str) -> impl Fn(&CloudResponse) -> Option<CloudError> + Send + Sync {
    move |r| {
        let body = String::from_utf8_lossy(&r.body);
        if r.status == 507 || body.contains("quotaLimitReached") || body.contains("insufficientStorage") {
            return Some(CloudError::QuotaExceeded);
        }
        if r.status == 409 && body.contains("nameAlreadyExists") {
            return Some(CloudError::AlreadyExists);
        }
        if r.status == 403 && body.contains("accessDenied") {
            return Some(CloudError::InvalidDestination(format!("{what}: access denied")));
        }
        crate::http::status_error(what, r)
    }
}

fn finished(r: &CloudResponse) -> Result<Finished, CloudError> {
    let i: Item = r.json("the finished upload")?;
    let size = i.size.ok_or_else(|| CloudError::Mismatch("OneDrive reported no size".into()))?;
    let hash = i.file.and_then(|f| f.hashes).and_then(|h| h.quick_xor).map_or(RemoteHash::None, RemoteHash::QuickXor);
    Ok(Finished { remote: RemoteFile { id: i.id, name: i.name.unwrap_or_default(), size, checked_by: None }, hash })
}

/// A path's segments, each percent-encoded for a Graph path address.
fn encoded_path(segments: &[&str]) -> String {
    segments.iter().map(|s| urlencoding::encode(s).into_owned()).collect::<Vec<_>>().join("/")
}

fn segments(folder: &str) -> Vec<&str> {
    folder.split(['/', '\\']).map(str::trim).filter(|s| !s.is_empty()).collect()
}

/// Make each folder of the path that is not there yet.
async fn ensure_folder(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<(), CloudError> {
    let parts = segments(folder);
    let graph = x.endpoints.graph.clone();
    for i in 0..parts.len() {
        let parent = if i == 0 { format!("{graph}/me/drive/root/children") } else { format!("{graph}/me/drive/root:/{}:/children", encoded_path(&parts[..i])) };
        let body = serde_json::json!({ "name": parts[i], "folder": {}, "@microsoft.graph.conflictBehavior": "fail" });
        x.call(t, p, &|c| CloudRequest::new(Method::Post, &parent).bearer(bearer(c)).json(&body), &|r: &CloudResponse| match r.status {
            // Already there: what was wanted.
            409 => None,
            _ => classify("making the folder")(r),
        })
        .await?;
    }
    Ok(())
}

/// Where the session is: the byte it expects next, or gone.
async fn next_expected(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, url: &str) -> Result<Option<u64>, CloudError> {
    let url = url.to_string();
    let r = x
        .call(t, p, &|_| CloudRequest::new(Method::Get, &url), &|r: &CloudResponse| match r.status {
            404 | 410 => None,
            _ => classify("asking how far the upload got")(r),
        })
        .await?;
    if !r.ok() {
        return Ok(None);
    }
    let s: Session = r.json("the upload session")?;
    Ok(Some(s.next.first().and_then(|n| n.split('-').next()).and_then(|n| n.parse().ok()).unwrap_or(0)))
}

pub(crate) async fn upload(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<Finished, CloudError> {
    let total = x.identity.size;
    let graph = x.endpoints.graph.clone();
    let mut path_segments = segments(folder);
    path_segments.push(&x.name);
    let item_path = encoded_path(&path_segments);
    let behaviour = match x.conflict {
        Conflict::KeepBoth => "rename",
        Conflict::Fail => "fail",
    };

    // An empty file: a session cannot carry zero bytes; a plain upload can.
    if total == 0 {
        ensure_folder(x, t, p, folder).await?;
        let url = format!("{graph}/me/drive/root:/{item_path}:/content?@microsoft.graph.conflictBehavior={behaviour}");
        let r = x.call(t, p, &|c| CloudRequest::new(Method::Put, &url).bearer(bearer(c)), &classify("uploading an empty file")).await?;
        return finished(&r);
    }

    let mut offset = 0u64;
    let mut upload_url = match &x.session {
        UploadSession::OneDrive { upload_url } => Some(upload_url.clone()),
        _ => None,
    };
    if let Some(u) = upload_url.clone() {
        match next_expected(x, t, p, &u).await? {
            Some(at) => offset = at,
            None => {
                tracing::info!("OneDrive no longer has the upload session; starting it again");
                upload_url = None;
            }
        }
    }
    let upload_url = match upload_url {
        Some(u) => u,
        None => {
            ensure_folder(x, t, p, folder).await?;
            let url = format!("{graph}/me/drive/root:/{item_path}:/createUploadSession");
            let body = serde_json::json!({ "item": { "@microsoft.graph.conflictBehavior": behaviour } });
            let r = x.call(t, p, &|c| CloudRequest::new(Method::Post, &url).bearer(bearer(c)).json(&body), &classify("starting the upload")).await?;
            let s: Session = r.json("the new upload session")?;
            let u = s.upload_url.ok_or_else(|| CloudError::Permanent("OneDrive started no upload session".into()))?;
            x.session = UploadSession::OneDrive { upload_url: u.clone() };
            offset = 0;
            p.committed(0, &x.session);
            u
        }
    };
    let chunk = x.chunk(CHUNK);
    loop {
        let len = chunk.min(total - offset.min(total));
        let data = x.read_chunk(offset, len).await?;
        let range = format!("bytes {offset}-{}/{total}", offset + len - 1);
        // No token on the session URL: Graph refuses one there.
        let r = x
            .call(
                t,
                p,
                &|_| CloudRequest::new(Method::Put, &upload_url).header("Content-Range", range.clone()).body(data.clone()).timeout(std::time::Duration::from_secs(300)),
                &|r: &CloudResponse| match r.status {
                    200..=202 => None,
                    404 | 410 => Some(CloudError::Temporary("the upload session expired".into())),
                    // The range was not what the session expected: it says
                    // which (`nextExpectedRanges`); asked below.
                    416 => None,
                    _ => classify("uploading a fragment")(r),
                },
            )
            .await?;
        match r.status {
            200 | 201 => return finished(&r),
            416 => match next_expected(x, t, p, &upload_url).await? {
                Some(at) => offset = at,
                None => return Err(CloudError::Temporary("the upload session expired".into())),
            },
            _ => {
                let s: Session = r.json("an accepted fragment")?;
                offset = s.next.first().and_then(|n| n.split('-').next()).and_then(|n| n.parse().ok()).unwrap_or(offset + len);
                x.committed = offset;
                p.committed(offset, &x.session);
                x.pace(len).await?;
            }
        }
    }
}
