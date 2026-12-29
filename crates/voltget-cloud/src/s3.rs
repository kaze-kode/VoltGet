// SPDX-License-Identifier: AGPL-3.0-only
//! Amazon S3 and S3-compatible storage: a multipart upload, part by part,
//! each signed (SigV4) with its own SHA-256 so the service refuses a part
//! that arrived damaged.
//!
//! The parts the service accepted (number and ETag) are kept with the
//! session, so an interrupted export goes on from the next part. An upload
//! the service no longer has (`NoSuchUpload`: it was aborted, or expired by
//! a lifecycle rule) starts again, once, from the first part; one whose
//! completion went through but whose answer was lost is found by its key
//! and size, and is then vouched for by size only. S3 overwrites an object
//! of the same key without asking, so "keep both" looks first and picks
//! `name (2).ext` if the key is taken; "fail" stops. Done means the
//! object's `Content-Length` is the local file's size. A multipart
//! object's ETag is not the MD5 of the file and is never treated as one:
//! integrity is the per-part payload hash, checked by the service.
//!
//! Temporary credentials (STS: an access key, a secret and a session token)
//! sign like permanent ones, with `x-amz-security-token` among the signed
//! headers; when the token expires the service answers `ExpiredToken`, which
//! asks the user for new keys like any refused key.
//!
//! [`presets`] names the S3-compatible services VoltGet knows the address
//! pattern of. They share this one driver: nothing here differs by service
//! but the endpoint, the region and the addressing style.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::http::{CloudRequest, CloudResponse, CloudTransport, Method};
use crate::sigv4::{uri_encode, Signer, EMPTY_SHA256};
use crate::upload::{Export, Finished, Progress, RemoteHash};
use crate::{unix_now, CloudError, Conflict, Credentials, RemoteFile, Target, UploadSession};

pub const MIN_PART: u64 = 8 * 1024 * 1024;
const MAX_PARTS: u64 = 9_000;

/// The part size for a file: 8 MiB, or more so the file fits in 9,000 parts
/// (S3 allows 10,000), in whole MiB.
pub fn part_size(total: u64) -> u64 {
    let need = total.div_ceil(MAX_PARTS);
    need.max(MIN_PART).div_ceil(1024 * 1024) * 1024 * 1024
}

/// `<Tag>value</Tag>`, the first one, unescaped.
fn xml_tag(body: &[u8], tag: &str) -> Option<String> {
    let s = String::from_utf8_lossy(body);
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = s.find(&open)? + open.len();
    let end = s[start..].find(&close)? + start;
    Some(s[start..end].replace("&quot;", "\"").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&apos;", "'"))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// "The bucket is in region X": the region the service named (a region
/// name, never anything else), or a plain statement when it named none.
fn wrong_region(what: &str, r: &CloudResponse) -> String {
    let named = xml_tag(&r.body, "Region").or_else(|| r.header("x-amz-bucket-region").map(str::to_string));
    match named {
        Some(region) if !region.is_empty() && region.len() <= 32 && region.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') => {
            format!("{what}: the bucket is in region {region}; set that region")
        }
        _ => format!("{what}: the bucket is in another region, or needs another endpoint"),
    }
}

fn classify(what: &'static str) -> impl Fn(&CloudResponse) -> Option<CloudError> + Send + Sync {
    move |r| {
        if r.ok() {
            // S3 can answer 200 to CompleteMultipartUpload and fail in the body.
            if xml_tag(&r.body, "Code").is_some() && String::from_utf8_lossy(&r.body).contains("<Error>") {
                return Some(CloudError::Temporary(format!("{what}: the service reported an error after accepting the request")));
            }
            return None;
        }
        let code = xml_tag(&r.body, "Code").unwrap_or_default();
        Some(match (r.status, code.as_str()) {
            (_, "InvalidAccessKeyId" | "SignatureDoesNotMatch" | "ExpiredToken" | "InvalidToken" | "TokenRefreshRequired") => CloudError::AuthRequired,
            (_, "NoSuchBucket") => CloudError::InvalidDestination(format!("{what}: the bucket does not exist")),
            (_, "NoSuchUpload") => CloudError::Temporary("the multipart upload is gone".into()),
            (_, "QuotaExceeded" | "StorageQuotaExceeded") => CloudError::QuotaExceeded,
            (_, "SlowDown" | "TooManyRequests" | "RequestLimitExceeded") => CloudError::RateLimited { retry_after_secs: r.retry_after() },
            (_, "EntityTooLarge") => CloudError::Permanent(format!("{what}: the object is too large for the service")),
            // The bucket lives in another region than the one configured: a
            // setting to change, not a failure to retry.
            (_, "AuthorizationHeaderMalformed" | "PermanentRedirect" | "IllegalLocationConstraintException") | (301, _) => CloudError::InvalidDestination(wrong_region(what, r)),
            // A HEAD answer carries no body; the region is in a header.
            (400, "") if r.header("x-amz-bucket-region").is_some() => CloudError::InvalidDestination(wrong_region(what, r)),
            (403, _) => CloudError::InvalidDestination(format!("{what}: access denied ({code})")),
            _ => return crate::http::status_error(what, r),
        })
    }
}

/// The service no longer has this multipart upload.
fn gone(r: &CloudResponse) -> bool {
    r.status == 404 && xml_tag(&r.body, "Code").as_deref() == Some("NoSuchUpload")
}

/// The object URL for `key` (already encoded) in the export's target.
fn object_url(target: &Target, key_encoded: &str) -> String {
    let Target::S3 { endpoint, bucket, path_style, .. } = target else { unreachable!("an S3 upload has an S3 target") };
    let endpoint = endpoint.trim_end_matches('/');
    if *path_style {
        format!("{endpoint}/{bucket}/{key_encoded}")
    } else {
        let (scheme, rest) = endpoint.split_once("://").unwrap_or(("https", endpoint));
        format!("{scheme}://{bucket}.{rest}/{key_encoded}")
    }
}

/// A signed request for the export's credentials.
fn signed(target: &Target, creds: &Credentials, method: Method, url: &str, body: bytes::Bytes) -> CloudRequest {
    let Target::S3 { region, .. } = target else { unreachable!() };
    let payload = if body.is_empty() { EMPTY_SHA256.to_string() } else { hex::encode(Sha256::digest(&body)) };
    let mut req = CloudRequest::new(method, url).body(body).timeout(std::time::Duration::from_secs(300));
    if let Credentials::S3 { access_key_id, secret_access_key, session_token } = creds {
        Signer { access_key_id, secret_access_key, session_token: session_token.as_deref(), region }.sign(&mut req, unix_now(), &payload);
    }
    req
}

/// `prefix` joined to `name` as a key.
fn key_for(prefix: &str, name: &str) -> String {
    let prefix = prefix.trim_start_matches('/');
    format!("{prefix}{}{name}", if prefix.is_empty() || prefix.ends_with('/') { "" } else { "/" })
}

/// Give up a multipart upload the user cancelled, so the service stops
/// keeping (and billing) the parts it already holds. An upload the service
/// no longer has is already gone. Any other session is left alone: Drive,
/// OneDrive and Dropbox sessions expire by themselves and store no file.
pub async fn abort(t: &dyn CloudTransport, target: &Target, creds: &Credentials, session: &UploadSession) -> Result<(), CloudError> {
    let UploadSession::S3 { key, upload_id, .. } = session else { return Ok(()) };
    let url = format!("{}?uploadId={}", object_url(target, &uri_encode(key, true)), uri_encode(upload_id, false));
    let r = t.send(signed(target, creds, Method::Delete, &url, bytes::Bytes::new())).await?;
    match r.status {
        200 | 204 | 404 => Ok(()),
        _ => Err(classify("abandoning the upload")(&r).unwrap_or_else(|| CloudError::Temporary("the upload was not abandoned".into()))),
    }
}

/// Whether these keys can be used with this bucket, asked once before they
/// are kept: a signed `GET` of a key that does not exist under the prefix.
/// `404 NoSuchKey` means the keys, the bucket, the region and the right to
/// look names up are all as they must be. Otherwise, why not, as the upload
/// would say it. Writes nothing.
///
/// A key allowed to write but not to list gets `403` for a name that is not
/// there; an export could then never tell a free name from a taken one, so
/// it is refused here, saying which permission is missing.
pub async fn check_access(t: &dyn CloudTransport, target: &Target, creds: &Credentials) -> Result<(), CloudError> {
    let Target::S3 { prefix, .. } = target else { return Err(CloudError::InvalidDestination("not an S3 bucket".into())) };
    let probe = key_for(prefix, &format!(".voltget-access-check-{}", hex::encode(rand::random::<[u8; 8]>())));
    let url = object_url(target, &uri_encode(&probe, true));
    let r = t.send(signed(target, creds, Method::Get, &url, bytes::Bytes::new())).await?;
    let code = xml_tag(&r.body, "Code");
    match (r.status, code.as_deref()) {
        (200, _) | (404, Some("NoSuchKey") | None) => Ok(()),
        (403, Some("AccessDenied")) => Err(CloudError::InvalidDestination("these keys may not look names up in this bucket (S3 needs s3:ListBucket for that), so an export could overwrite a file".into())),
        _ => Err(classify("checking the keys")(&r).unwrap_or_else(|| CloudError::Permanent("the service gave an answer VoltGet does not understand".into()))),
    }
}

/// `name`, or `name (2).ext`, `name (3).ext`… for "keep both".
fn variant(name: &str, n: u32) -> String {
    if n < 2 {
        return name.to_string();
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    }
}

/// The key to write: the prefix and the name, taken to a free one for
/// "keep both", refused for "fail" if it is taken.
async fn free_key(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress) -> Result<String, CloudError> {
    let Target::S3 { prefix, .. } = &x.target else { unreachable!() };
    let prefix = prefix.clone();
    for n in 1..=100u32 {
        let key = key_for(&prefix, &variant(&x.name, n));
        let url = object_url(&x.target, &uri_encode(&key, true));
        let target = x.target.clone();
        let r = x
            .call(t, p, &|c| signed(&target, c, Method::Head, &url, bytes::Bytes::new()), &|r: &CloudResponse| match r.status {
                200 | 404 => None,
                _ => classify("checking the name is free")(r),
            })
            .await?;
        if r.status == 404 {
            return Ok(key);
        }
        if x.conflict == Conflict::Fail {
            return Err(CloudError::AlreadyExists);
        }
    }
    Err(CloudError::AlreadyExists)
}

/// Why one pass over a multipart upload stopped without a file.
enum Stop {
    /// The service no longer has the multipart upload.
    Gone,
    Error(CloudError),
}

impl From<CloudError> for Stop {
    fn from(e: CloudError) -> Self {
        Stop::Error(e)
    }
}

pub(crate) async fn upload(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress) -> Result<Finished, CloudError> {
    let resumed = matches!(x.session, UploadSession::S3 { .. });
    let gone = || CloudError::Temporary("the multipart upload is gone".into());
    match multipart(x, t, p).await {
        Ok(f) => Ok(f),
        Err(Stop::Error(e)) => Err(e),
        // Only an upload carried over from before can have been taken away
        // (aborted, or expired by a lifecycle rule); it starts again, once.
        Err(Stop::Gone) if resumed => {
            tracing::info!("the service no longer has the multipart upload; starting it again");
            x.session = UploadSession::None;
            x.committed = 0;
            p.committed(0, &x.session);
            match multipart(x, t, p).await {
                Ok(f) => Ok(f),
                Err(Stop::Error(e)) => Err(e),
                Err(Stop::Gone) => Err(gone()),
            }
        }
        Err(Stop::Gone) => Err(gone()),
    }
}

/// One pass: start (or continue) the multipart upload, send the parts it
/// lacks, complete it, and read the object back.
async fn multipart(x: &mut Export, t: &dyn CloudTransport, p: &dyn Progress) -> Result<Finished, Stop> {
    let total = x.identity.size;
    let (key, upload_id, mut parts, part) = match &x.session {
        UploadSession::S3 { key, upload_id, parts, part_size } => (key.clone(), upload_id.clone(), parts.clone(), *part_size),
        _ => {
            let key = free_key(x, t, p).await?;
            let url = format!("{}?uploads", object_url(&x.target, &uri_encode(&key, true)));
            let target = x.target.clone();
            let r = x
                .call(t, p, &|c| signed(&target, c, Method::Post, &url, bytes::Bytes::new()).header("Content-Type", "application/octet-stream"), &classify("starting the upload"))
                .await?;
            let id = xml_tag(&r.body, "UploadId").ok_or_else(|| CloudError::Permanent("the service started no multipart upload".into()))?;
            let part = x.chunk(part_size(total));
            x.session = UploadSession::S3 { key: key.clone(), upload_id: id.clone(), parts: Vec::new(), part_size: part };
            x.committed = 0;
            p.committed(0, &x.session);
            (key, id, Vec::new(), part)
        }
    };
    let base = object_url(&x.target, &uri_encode(&key, true));
    let id_q = uri_encode(&upload_id, false);
    let count = total.div_ceil(part).max(1);
    for number in (parts.len() as u64 + 1)..=count {
        let offset = (number - 1) * part;
        let len = part.min(total - offset.min(total));
        let data = x.read_chunk(offset, len).await?;
        let url = format!("{base}?partNumber={number}&uploadId={id_q}");
        let target = x.target.clone();
        let r = x
            .call(t, p, &|c| signed(&target, c, Method::Put, &url, data.clone()), &|r: &CloudResponse| if gone(r) { None } else { classify("uploading a part")(r) })
            .await?;
        if gone(&r) {
            return Err(Stop::Gone);
        }
        let etag = r.header("etag").ok_or_else(|| CloudError::Permanent("the service returned no ETag for a part".into()))?.to_string();
        parts.push((number as u32, etag));
        x.committed = offset + len;
        x.session = UploadSession::S3 { key: key.clone(), upload_id: upload_id.clone(), parts: parts.clone(), part_size: part };
        p.committed(x.committed, &x.session);
        x.pace(len).await?;
    }
    let body: String = std::iter::once("<CompleteMultipartUpload>".to_string())
        .chain(parts.iter().map(|(n, e)| format!("<Part><PartNumber>{n}</PartNumber><ETag>{}</ETag></Part>", xml_escape(e))))
        .chain(std::iter::once("</CompleteMultipartUpload>".to_string()))
        .collect();
    let url = format!("{base}?uploadId={id_q}");
    let target = x.target.clone();
    let body = bytes::Bytes::from(body);
    let r = x
        .call(t, p, &|c| signed(&target, c, Method::Post, &url, body.clone()).header("Content-Type", "application/xml"), &|r: &CloudResponse| if gone(r) { None } else { classify("completing the upload")(r) })
        .await?;
    let completed_earlier = gone(&r);

    // The object as the service now holds it.
    let r = x
        .call(t, p, &|c| signed(&target, c, Method::Head, &base, bytes::Bytes::new()), &|r: &CloudResponse| match r.status {
            404 if completed_earlier => None,
            _ => classify("checking the uploaded object")(r),
        })
        .await?;
    let size: Option<u64> = if r.ok() { r.header("content-length").and_then(|v| v.parse().ok()) } else { None };
    let name = key.rsplit('/').next().unwrap_or(&key).to_string();
    if completed_earlier {
        // Every part was sent and the service has no upload to complete: an
        // earlier completion went through and its answer was lost (VoltGet
        // stopped before recording it). The object under this key, at this
        // size, is that one; but nothing here saw its parts' checks pass
        // into it, so it is vouched for by its size only.
        return match size {
            Some(s) if s == total => {
                tracing::info!("a multipart upload had already been completed; the object is checked by its size");
                Ok(Finished { remote: RemoteFile { id: key.clone(), name, size: s, checked_by: None }, hash: RemoteHash::None })
            }
            _ => Err(Stop::Gone),
        };
    }
    let size = size.ok_or_else(|| CloudError::Mismatch("the service reported no size".into()))?;
    // Each part was signed over its SHA-256, but only a service known to
    // refuse a part whose bytes do not match it vouches for the content.
    // Any other endpoint (a MinIO or other S3-compatible server the user
    // typed) may store the part unchecked: its upload is vouched for by its
    // size only, and the local copy is kept (SEC-12).
    let checked_by = enforces_payload_hash(&target).then(|| "s3_part_sha256".to_string());
    Ok(Finished { remote: RemoteFile { id: key.clone(), name, size, checked_by }, hash: RemoteHash::None })
}

/// Whether the service at `target`'s endpoint is known to check each part
/// against its signed SHA-256 (`x-amz-content-sha256`) and refuse a
/// mismatch: Amazon S3 (`*.amazonaws.com`). Others may; VoltGet has not
/// established it, so their uploads count as size-checked only.
fn enforces_payload_hash(target: &Target) -> bool {
    let Target::S3 { endpoint, .. } = target else { return false };
    let Some(rest) = endpoint.strip_prefix("https://") else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // No user info is accepted in an endpoint (`Target::check`); a port may follow.
    let host = authority.rsplit_once(':').filter(|(h, p)| !h.contains(']') && p.bytes().all(|b| b.is_ascii_digit())).map_or(authority, |(h, _)| h);
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    !authority.contains('@') && host.ends_with(".amazonaws.com")
}

// ── S3-compatible services ───────────────────────────────────────────────

/// An S3-compatible service VoltGet knows the address pattern of. Every one
/// uses the same driver, the same signing and the same rules; a preset only
/// fills in the target's endpoint, region and addressing style.
///
/// Each is written from the service's published S3 endpoint format; none is
/// proven against the real service here (real-provider validation is
/// external).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct S3Preset {
    /// A stable id (`aws`, `cloudflare_r2`, `backblaze_b2`, `wasabi`,
    /// `google_cloud_storage`, `custom`).
    pub id: String,
    /// The service's own name.
    pub name: String,
    /// The endpoint, with `{region}` and/or `{account}` to fill in. Empty:
    /// the user types the whole address.
    pub endpoint: String,
    /// The region to suggest; empty when the user must say which.
    pub region: String,
    pub path_style: bool,
    /// The endpoint carries the user's account id (`{account}`).
    pub needs_account: bool,
}

/// The services VoltGet offers by name. `custom` covers MinIO and any other
/// service the user gives the address of.
pub fn presets() -> Vec<S3Preset> {
    let p = |id: &str, name: &str, endpoint: &str, region: &str, path_style: bool| S3Preset {
        id: id.into(),
        name: name.into(),
        endpoint: endpoint.into(),
        region: region.into(),
        path_style,
        needs_account: endpoint.contains("{account}"),
    };
    vec![
        p("aws", "Amazon S3", "https://s3.{region}.amazonaws.com", "us-east-1", false),
        // R2's region is always "auto"; the account id is in the address.
        p("cloudflare_r2", "Cloudflare R2", "https://{account}.r2.cloudflarestorage.com", "auto", true),
        // B2's region (for example us-west-004) is in the bucket's details.
        p("backblaze_b2", "Backblaze B2", "https://s3.{region}.backblazeb2.com", "", false),
        p("wasabi", "Wasabi", "https://s3.{region}.wasabisys.com", "us-east-1", false),
        // Cloud Storage's XML API takes SigV4 with HMAC keys and S3's
        // multipart upload; its region for signing is "auto".
        p("google_cloud_storage", "Google Cloud Storage (HMAC keys)", "https://storage.googleapis.com", "auto", true),
        // MinIO and other self-hosted services: their own address, and
        // path-style requests, which they all take.
        p("custom", "MinIO or another S3-compatible service", "", "us-east-1", true),
    ]
}

impl S3Preset {
    /// The endpoint for a region and, where the address needs one, an
    /// account id. Refuses what could not be part of a host name, so a
    /// value can never move the address elsewhere.
    pub fn endpoint_for(&self, region: &str, account: &str) -> Result<String, String> {
        if self.endpoint.is_empty() {
            return Err("type the service's https:// address".into());
        }
        let label = |v: &str| !v.is_empty() && v.len() <= 63 && v.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') && !v.starts_with('-') && !v.ends_with('-');
        let region = region.trim();
        let account = account.trim().to_ascii_lowercase();
        if self.endpoint.contains("{region}") && !label(region) {
            return Err("the region is not a region name".into());
        }
        if self.needs_account && !label(&account) {
            return Err("the account id is not an account id".into());
        }
        Ok(self.endpoint.replace("{region}", region).replace("{account}", &account))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_fit_the_service_limits() {
        assert_eq!(part_size(1), MIN_PART);
        assert_eq!(part_size(100 * MIN_PART), MIN_PART);
        let huge = 200 * 1024 * 1024 * 1024u64;
        let p = part_size(huge);
        assert!(huge.div_ceil(p) <= MAX_PARTS && p % (1024 * 1024) == 0, "{p}");
    }

    #[test]
    fn keep_both_names_and_object_urls() {
        assert_eq!(variant("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(variant("README", 3), "README (3)");
        let vhost = Target::S3 { endpoint: "https://s3.eu-west-1.amazonaws.com".into(), region: "eu-west-1".into(), bucket: "b1".into(), prefix: String::new(), path_style: false };
        assert_eq!(object_url(&vhost, "x/y.bin"), "https://b1.s3.eu-west-1.amazonaws.com/x/y.bin");
        let path = Target::S3 { endpoint: "https://minio.example:9000/".into(), region: "us-east-1".into(), bucket: "b1".into(), prefix: String::new(), path_style: true };
        assert_eq!(object_url(&path, "y.bin"), "https://minio.example:9000/b1/y.bin");
        assert_eq!(key_for("exports", "a.bin"), "exports/a.bin");
        assert_eq!(key_for("/exports/", "a.bin"), "exports/a.bin");
        assert_eq!(key_for("", "a.bin"), "a.bin");
    }

    #[test]
    fn an_error_inside_a_success_is_an_error() {
        let r = CloudResponse { status: 200, body: bytes::Bytes::from_static(b"<Error><Code>InternalError</Code></Error>"), ..Default::default() };
        assert!(classify("x")(&r).is_some_and(|e| e.is_transient()));
        let r = CloudResponse { status: 403, body: bytes::Bytes::from_static(b"<Error><Code>SignatureDoesNotMatch</Code></Error>"), ..Default::default() };
        assert_eq!(classify("x")(&r), Some(CloudError::AuthRequired));
        let r = CloudResponse { status: 400, body: bytes::Bytes::from_static(b"<Error><Code>ExpiredToken</Code></Error>"), ..Default::default() };
        assert_eq!(classify("x")(&r), Some(CloudError::AuthRequired), "temporary keys that ran out ask for new ones");
    }

    #[test]
    fn a_bucket_in_another_region_says_which_and_never_echoes_anything_else() {
        let r = CloudResponse { status: 400, body: bytes::Bytes::from_static(b"<Error><Code>AuthorizationHeaderMalformed</Code><Region>eu-west-1</Region></Error>"), ..Default::default() };
        assert_eq!(classify("x")(&r), Some(CloudError::InvalidDestination("x: the bucket is in region eu-west-1; set that region".into())));
        let r = CloudResponse { status: 301, body: bytes::Bytes::from_static(b"<Error><Code>PermanentRedirect</Code><Region>https://evil.example/?</Region></Error>"), ..Default::default() };
        let Some(CloudError::InvalidDestination(m)) = classify("x")(&r) else { panic!() };
        assert!(!m.contains("evil"), "{m}");
    }

    /// SEC-12: only Amazon S3 is taken to have checked each part's bytes.
    #[test]
    fn only_amazon_s3_vouches_for_the_content() {
        let at = |endpoint: &str| Target::S3 { endpoint: endpoint.into(), region: "us-east-1".into(), bucket: "b1".into(), prefix: String::new(), path_style: true };
        for amazon in ["https://s3.eu-west-1.amazonaws.com", "https://s3.amazonaws.com:443", "https://S3.US-EAST-1.AMAZONAWS.COM/"] {
            assert!(enforces_payload_hash(&at(amazon)), "{amazon}");
        }
        for other in [
            "https://minio.example.com:9000",
            "https://abc.r2.cloudflarestorage.com",
            "https://amazonaws.com.evil.example",
            "https://evil-amazonaws.com",
            "https://s3.wasabisys.com",
            "http://s3.us-east-1.amazonaws.com",
            "https://x@s3.amazonaws.com",
        ] {
            assert!(!enforces_payload_hash(&at(other)), "{other}");
        }
    }

    #[test]
    fn presets_make_endpoints_that_targets_accept() {
        let all = presets();
        assert_eq!(all.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), ["aws", "cloudflare_r2", "backblaze_b2", "wasabi", "google_cloud_storage", "custom"]);
        for p in &all {
            if p.endpoint.is_empty() {
                assert!(p.endpoint_for("us-east-1", "").is_err(), "{}: the user types it", p.id);
                continue;
            }
            let region = if p.region.is_empty() { "us-west-004" } else { &p.region };
            let endpoint = p.endpoint_for(region, "0123456789abcdef0123456789abcdef").unwrap_or_else(|e| panic!("{}: {e}", p.id));
            let t = Target::S3 { endpoint, region: region.into(), bucket: "my-bucket".into(), prefix: "VoltGet/".into(), path_style: p.path_style };
            assert!(t.clone().validated().is_ok(), "{}: {t:?}", p.id);
        }
        let r2 = &all[1];
        assert_eq!(r2.endpoint_for("auto", "ABCDEF0123").unwrap(), "https://abcdef0123.r2.cloudflarestorage.com");
        assert!(r2.endpoint_for("auto", "evil.example/x").is_err(), "an account id cannot move the address");
        assert!(r2.endpoint_for("auto", "").is_err());
        assert!(all[0].endpoint_for("us-east-1.evil.example", "").is_err(), "nor can a region");
    }
}
