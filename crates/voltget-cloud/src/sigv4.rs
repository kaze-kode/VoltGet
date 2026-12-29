// SPDX-License-Identifier: AGPL-3.0-only
//! AWS Signature Version 4 for S3 requests (and S3-compatible services).
//!
//! Every request is signed with its payload's SHA-256 in
//! `x-amz-content-sha256`, so the service checks each part arrived intact
//! and refuses one that did not: integrity per request, not only per file.
//! Checked against AWS's published example signature.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::http::CloudRequest;

type HmacSha256 = Hmac<Sha256>;

/// The SHA-256 of an empty payload.
pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

pub struct Signer<'a> {
    pub access_key_id: &'a str,
    pub secret_access_key: &'a str,
    pub session_token: Option<&'a str>,
    pub region: &'a str,
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut m = HmacSha256::new_from_slice(key).expect("HMAC takes a key of any length");
    m.update(data);
    m.finalize().into_bytes().to_vec()
}

/// `YYYYMMDDTHHMMSSZ` for `unix` seconds, UTC.
pub fn amz_date(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    // Days to civil date (H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", secs / 3600, (secs % 3600) / 60, secs % 60)
}

/// RFC 3986 encoding as SigV4 wants it: everything but unreserved
/// characters, and `/` kept when `keep_slash`.
pub fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

impl Signer<'_> {
    /// Sign `req` at `unix` time for a payload whose SHA-256 is
    /// `payload_sha256` (hex). Adds `x-amz-date`, `x-amz-content-sha256`, the
    /// session token if any, and `Authorization`. `req.url` must already be
    /// encoded as it will be sent. A `req.url` that is no address is left
    /// unsigned: sending it is what fails, with an error the user sees.
    pub fn sign(&self, req: &mut CloudRequest, unix: u64, payload_sha256: &str) {
        let Ok(uri) = req.url.parse::<::http::Uri>() else { return };
        let host = match (uri.host(), uri.port_u16()) {
            (Some(h), Some(p)) if !(uri.scheme_str() == Some("https") && p == 443) => format!("{h}:{p}"),
            (Some(h), _) => h.to_string(),
            (None, _) => String::new(),
        };
        let date = amz_date(unix);
        req.headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
        req.headers.push(("x-amz-date".into(), date.clone()));
        req.headers.push(("x-amz-content-sha256".into(), payload_sha256.to_string()));
        if let Some(t) = self.session_token {
            req.headers.push(("x-amz-security-token".into(), t.to_string()));
        }

        // Canonical headers: host and every x-amz-*, range, content-md5 and
        // content-type header, lower case, sorted.
        let mut signed: Vec<(String, String)> = vec![("host".into(), host)];
        for (k, v) in &req.headers {
            let k = k.to_ascii_lowercase();
            if k.starts_with("x-amz-") || matches!(k.as_str(), "range" | "content-md5" | "content-type") {
                signed.push((k, v.trim().to_string()));
            }
        }
        signed.sort();
        let canonical_headers: String = signed.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let signed_headers = signed.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");

        let mut query: Vec<(String, String)> = uri
            .query()
            .unwrap_or("")
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| match p.split_once('=') {
                Some((k, v)) => (k.to_string(), v.to_string()),
                None => (p.to_string(), String::new()),
            })
            .collect();
        query.sort();
        let canonical_query = query.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
        let path = if uri.path().is_empty() { "/" } else { uri.path() };

        let canonical = format!("{}\n{path}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_sha256}", req.method.as_str());
        let scope = format!("{}/{}/s3/aws4_request", &date[..8], self.region);
        let to_sign = format!("AWS4-HMAC-SHA256\n{date}\n{scope}\n{}", hex::encode(Sha256::digest(canonical.as_bytes())));
        let k_date = hmac(format!("AWS4{}", self.secret_access_key).as_bytes(), &date.as_bytes()[..8]);
        let k_region = hmac(&k_date, self.region.as_bytes());
        let k_service = hmac(&k_region, b"s3");
        let k_signing = hmac(&k_service, b"aws4_request");
        let signature = hex::encode(hmac(&k_signing, to_sign.as_bytes()));
        req.headers.push((
            "Authorization".into(),
            format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}", self.access_key_id),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Method;

    /// A request for something that is no address is refused when it is sent, not a crash here. (No address the form
    /// accepts makes one today: an IPv6 host with the bucket before it does parse, and is refused by `Target::check`.)
    #[test]
    fn an_address_that_is_none_is_left_unsigned() {
        let signer = Signer { access_key_id: "a", secret_access_key: "s", session_token: None, region: "us-east-1" };
        let mut req = CloudRequest::new(Method::Get, "https://my bucket.example/x.bin");
        signer.sign(&mut req, 0, EMPTY_SHA256);
        assert!(!req.headers.iter().any(|(k, _)| k == "Authorization"), "{:?}", req.headers);
    }

    #[test]
    fn dates_are_utc_calendar_dates() {
        assert_eq!(amz_date(1_369_353_600), "20130524T000000Z");
        assert_eq!(amz_date(0), "19700101T000000Z");
        assert_eq!(amz_date(1_709_164_799), "20240228T235959Z");
        assert_eq!(amz_date(1_709_251_200), "20240301T000000Z", "past a leap day");
    }

    /// AWS's own example: "GET Object", examplebucket, Range bytes=0-9.
    #[test]
    fn the_published_example_signature_is_reproduced() {
        let mut req = CloudRequest::new(Method::Get, "https://examplebucket.s3.amazonaws.com/test.txt").header("Range", "bytes=0-9");
        let signer = Signer { access_key_id: "AKIAIOSFODNN7EXAMPLE", secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", session_token: None, region: "us-east-1" };
        signer.sign(&mut req, 1_369_353_600, EMPTY_SHA256);
        let auth = req.headers.iter().find(|(k, _)| k == "Authorization").unwrap().1.clone();
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn keys_are_encoded_once_with_slashes_kept() {
        assert_eq!(uri_encode("exports/My File (1).iso", true), "exports/My%20File%20%281%29.iso");
        assert_eq!(uri_encode("a/b", false), "a%2Fb");
    }
}
