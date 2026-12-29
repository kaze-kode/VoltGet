// SPDX-License-Identifier: AGPL-3.0-only
//! pCloud: a file in a folder path from the account's root, through
//! pCloud's documented HTTP JSON API.
//!
//! * **Region**: a pCloud account lives in the United States
//!   (`api.pcloud.com`) or in Europe (`eapi.pcloud.com`), and its token works
//!   only at its own region's API. The region is learned at sign-in (from the
//!   sign-in's answer, or by asking each of pCloud's two API hosts who the
//!   token belongs to), kept with the token, and checked against those two
//!   hosts before every request: the token goes to no other host.
//! * **Upload**: `uploadfile`, one `multipart/form-data` request read from
//!   the file as it goes, with `nopartial` (a broken connection leaves no
//!   partial file) and `renameifexists` (an existing file is never
//!   overwritten: pCloud would otherwise keep the new one and make the old
//!   a revision). pCloud documents no way to continue an interrupted upload,
//!   so one starts again, and is said to.
//! * **Done means verified**: `checksumfile` gives the stored file's SHA-1
//!   (both regions report it), compared with the local file's.

use std::time::Duration;

use serde_json::Value;

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method};
use crate::upload::{Export, Finished, Progress, RemoteHash};
use crate::{CloudError, Conflict, Credentials, RemoteFile};

/// pCloud's numbered errors, as the user can act on them.
pub(crate) fn error_for(result: u64, what: &str) -> CloudError {
    match result {
        // Log in required / failed: the token is no longer accepted.
        1000 | 2000 | 2094 | 2095 => CloudError::AuthRequired,
        2003 => CloudError::InvalidDestination(format!("{what}: this account may not add files there")),
        2002 | 2005 => CloudError::InvalidDestination(format!("{what}: the folder is not there")),
        2008 => CloudError::QuotaExceeded,
        2009 => CloudError::Mismatch(format!("{what}: pCloud does not show the file")),
        2041 => CloudError::Temporary(format!("{what}: the connection broke")),
        4000 => CloudError::RateLimited { retry_after_secs: None },
        5000 | 5001 => CloudError::Temporary(format!("{what}: pCloud had an internal error")),
        r => CloudError::Permanent(format!("{what}: pCloud refused it (error {r})")),
    }
}

/// The answer's JSON when its `result` is 0, else what its error means.
fn answer(r: &CloudResponse, what: &str) -> Result<Value, CloudError> {
    if let Some(e) = crate::http::status_error(what, r) {
        return Err(e);
    }
    let v: Value = r.json(what)?;
    match v.get("result").and_then(Value::as_u64) {
        Some(0) => Ok(v),
        Some(code) => Err(error_for(code, what)),
        None => Err(CloudError::Permanent(format!("{what}: pCloud's answer was not understood"))),
    }
}

/// The API host for these credentials, if it is one of pCloud's.
pub fn api_host<'a>(hosts: &'a [String], creds: &Credentials) -> Result<(&'a str, String), CloudError> {
    let Credentials::PCloud { access_token, api_host } = creds else { return Err(CloudError::AuthRequired) };
    let host = hosts.iter().find(|h| h.trim_end_matches('/') == api_host.trim_end_matches('/')).ok_or(CloudError::AuthRequired)?;
    Ok((host.trim_end_matches('/'), access_token.clone()))
}

/// The API host a sign-in's answer names: by `locationid` (1: United
/// States, 2: Europe) or `hostname`, only ever one of pCloud's own.
pub fn host_from_answer(hosts: &[String], v: &Value) -> Option<String> {
    if let Some(id) = v.get("locationid").and_then(|x| x.as_u64().or_else(|| x.as_str().and_then(|s| s.parse().ok()))) {
        return hosts.get((id as usize).checked_sub(1)?).cloned();
    }
    let named = v.get("hostname").and_then(Value::as_str)?.trim().to_ascii_lowercase();
    hosts.iter().find(|h| h.split_once("://").map(|(_, rest)| rest.trim_end_matches('/')) == Some(named.as_str())).cloned()
}

/// Who the account is, at one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PCloudUser {
    pub email: Option<String>,
    pub used: Option<u64>,
    pub quota: Option<u64>,
}

pub async fn user_at(t: &dyn CloudTransport, host: &str, token: &str) -> Result<PCloudUser, CloudError> {
    let r = t.send(CloudRequest::new(Method::Get, format!("{}/userinfo", host.trim_end_matches('/'))).bearer(token).timeout(Duration::from_secs(30))).await?;
    let v = answer(&r, "reading the account")?;
    Ok(PCloudUser {
        email: v.get("email").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        used: v.get("usedquota").and_then(Value::as_u64),
        quota: v.get("quota").and_then(Value::as_u64),
    })
}

/// Credentials from a sign-in's answer: its token and its region's host,
/// the region named or else found by asking pCloud's hosts in turn.
pub async fn credentials_from(t: &dyn CloudTransport, hosts: &[String], v: &Value) -> Result<Credentials, CloudError> {
    let token = v.get("access_token").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| CloudError::Permanent("pCloud sent no access token".into()))?.to_string();
    if let Some(host) = host_from_answer(hosts, v) {
        return Ok(Credentials::PCloud { access_token: token, api_host: host });
    }
    for host in hosts {
        match user_at(t, host, &token).await {
            Ok(_) => return Ok(Credentials::PCloud { access_token: token, api_host: host.clone() }),
            Err(CloudError::AuthRequired) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(CloudError::Permanent("neither of pCloud's regions knows this sign-in".into()))
}

/// A request to the account's own host, with its token.
fn req(host: &str, token: &str, method: Method, call: &str) -> CloudRequest {
    CloudRequest::new(method, format!("{host}/{call}")).bearer(token)
}

async fn call(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, call: String, what: &'static str) -> Result<Value, CloudError> {
    let (host, _) = api_host(&x.endpoints.pcloud_hosts, &x.credentials)?;
    let host = host.to_string();
    let r = x
        .call(
            t,
            p,
            &|c| {
                let token = if let Credentials::PCloud { access_token, .. } = c { access_token.as_str() } else { "" };
                req(&host, token, Method::Get, &call).timeout(Duration::from_secs(60))
            },
            &|r: &CloudResponse| crate::http::status_error(what, r).filter(CloudError::is_transient),
        )
        .await?;
    answer(&r, what)
}

/// The folder id for a path from the root (`0`), made as needed.
async fn folder_id(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<u64, CloudError> {
    let mut id = 0u64;
    for name in crate::webdav::folder_segments(folder) {
        let v = call(x, t, p, format!("createfolderifnotexists?folderid={id}&name={}", urlencoding::encode(&name)), "making the folder").await?;
        id = v.pointer("/metadata/folderid").and_then(Value::as_u64).ok_or_else(|| CloudError::Permanent("pCloud made the folder but did not say which it is".into()))?;
    }
    Ok(id)
}

pub(crate) async fn upload(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress, folder: &str) -> Result<Finished, CloudError> {
    let total = x.identity.size;
    let folder_id = folder_id(x, t, p, folder).await?;
    if x.conflict == Conflict::Fail {
        let mut path: Vec<String> = crate::webdav::folder_segments(folder);
        path.push(x.name.clone());
        let at = format!("/{}", path.join("/"));
        let (host, token) = api_host(&x.endpoints.pcloud_hosts, &x.credentials)?;
        let r = t.send(req(host, &token, Method::Get, &format!("stat?path={}", urlencoding::encode(&at))).timeout(Duration::from_secs(30))).await?;
        let v: Value = r.json("looking for the name").unwrap_or_default();
        if v.get("result").and_then(Value::as_u64) == Some(0) {
            return Err(CloudError::AlreadyExists);
        }
    }
    let (host, _) = api_host(&x.endpoints.pcloud_hosts, &x.credentials)?;
    let url = format!("{host}/uploadfile?folderid={folder_id}&nopartial=1&renameifexists=1&mtime={}&progresshash=voltget-{:016x}", x.identity.modified_ms / 1000, rand::random::<u64>());
    let (path, name) = (x.path.clone(), x.name.clone());
    x.committed = 0;
    p.committed(0, &x.session);
    let r = x
        .call(
            t,
            p,
            &|c| {
                let token = if let Credentials::PCloud { access_token, .. } = c { access_token.as_str() } else { "" };
                CloudRequest::new(Method::Post, &url).bearer(token).multipart_file(&[], &name, &path, total).timeout(Duration::from_secs(120 + total / (128 * 1024)))
            },
            &|r: &CloudResponse| crate::http::status_error("sending the file", r).filter(CloudError::is_transient),
        )
        .await?;
    let v = answer(&r, "sending the file")?;
    let m = v.pointer("/metadata/0").cloned().ok_or_else(|| CloudError::Permanent("pCloud did not describe the uploaded file".into()))?;
    let file_id = m.get("fileid").and_then(Value::as_u64).ok_or_else(|| CloudError::Permanent("pCloud did not say which file it made".into()))?;
    x.committed = total;
    p.committed(total, &x.session);
    x.pace(total).await?;
    let sums = call(x, t, p, format!("checksumfile?fileid={file_id}"), "checking the file").await?;
    let size = sums.pointer("/metadata/size").and_then(Value::as_u64).or_else(|| m.get("size").and_then(Value::as_u64)).ok_or_else(|| CloudError::Mismatch("pCloud reported no size".into()))?;
    let hash = sums.get("sha1").and_then(Value::as_str).filter(|h| h.len() == 40).map_or(RemoteHash::None, |h| RemoteHash::Sha1(h.to_ascii_lowercase()));
    Ok(Finished { remote: RemoteFile { id: file_id.to_string(), name: m.get("name").and_then(Value::as_str).unwrap_or_default().to_string(), size, checked_by: None }, hash })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["https://api.pcloud.com".into(), "https://eapi.pcloud.com".into()]
    }

    #[test]
    fn the_region_is_only_ever_one_of_pclouds_two_hosts() {
        let h = hosts();
        assert_eq!(host_from_answer(&h, &serde_json::json!({ "locationid": 2 })).as_deref(), Some("https://eapi.pcloud.com"));
        assert_eq!(host_from_answer(&h, &serde_json::json!({ "locationid": "1" })).as_deref(), Some("https://api.pcloud.com"));
        assert_eq!(host_from_answer(&h, &serde_json::json!({ "hostname": "EAPI.pcloud.com" })).as_deref(), Some("https://eapi.pcloud.com"));
        assert_eq!(host_from_answer(&h, &serde_json::json!({ "hostname": "api.evil.example" })), None, "a host that is not pCloud's");
        assert_eq!(host_from_answer(&h, &serde_json::json!({ "locationid": 9 })), None);
        let stray = Credentials::PCloud { access_token: "t".into(), api_host: "https://api.evil.example".into() };
        assert_eq!(api_host(&h, &stray).err(), Some(CloudError::AuthRequired), "a token is never sent to another host");
    }

    #[test]
    fn pcloud_errors_mean_what_the_user_can_do() {
        assert_eq!(error_for(2000, "x"), CloudError::AuthRequired);
        assert_eq!(error_for(2008, "x"), CloudError::QuotaExceeded);
        assert!(matches!(error_for(2005, "x"), CloudError::InvalidDestination(_)));
        assert!(error_for(5000, "x").is_transient() && error_for(4000, "x").is_transient());
    }
}
