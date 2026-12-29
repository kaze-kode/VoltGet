// SPDX-License-Identifier: AGPL-3.0-only
//! Whole-file digests a server states about what it serves (ENG-035).
//!
//! Some origins say what the file's digest is, in a header of every answer:
//!
//! * `Repr-Digest` (RFC 9530): the representation's digest, whatever range
//!   the response carries. `sha-512` and `sha-256` are read.
//! * `Digest` (RFC 3230, which RFC 9530 obsoletes but servers still send):
//!   the instance's digest, likewise of the whole. `SHA-512`, `SHA-256`
//!   and `MD5` are read.
//! * `x-goog-hash` (Google Cloud Storage): the object's `md5`. Not when the
//!   storage service unzipped the object on the way out (decompressive
//!   transcoding): the hash is then of the stored, compressed bytes.
//! * `Content-MD5` (RFC 1864): the digest of *this response's* body, so only
//!   on a `200`, whose body is the whole file.
//!
//! `Content-Digest` is never read: it covers the bytes of one response,
//! which for a range is a slice.
//!
//! A digest found is checked on the finished file before it takes its name,
//! exactly as a checksum the user gave is (`session::verify_part`). A
//! header that cannot be read (bad base64, the wrong length, an algorithm
//! not listed above) is ignored and logged, never an error: a server that
//! writes a header badly must not fail a download that arrived intact. Two
//! readable values that disagree say nothing, and nothing is checked.
//!
//! A server's digest catches what went wrong on the way (a CDN node serving
//! a truncated or stale object, a cache that spliced two versions); it does
//! not authenticate the server, which writes the digest and the bytes alike.

use base64::Engine as _;

use crate::session::DigestAlgorithm;

/// A digest the server stated for the whole file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerDigest {
    pub algorithm: DigestAlgorithm,
    /// Lowercase hex.
    pub hex: String,
    /// The header it came from, for the log and the summary.
    pub header: &'static str,
}

impl ServerDigest {
    /// "SHA-256 (Repr-Digest)".
    pub fn describe(&self) -> String {
        format!("{} ({})", self.algorithm.name(), self.header)
    }
}

fn expected_len(a: DigestAlgorithm) -> usize {
    match a {
        DigestAlgorithm::Sha512 => 64,
        DigestAlgorithm::Sha256 => 32,
        DigestAlgorithm::Md5 => 16,
    }
}

/// Strongest first: one SHA-512 beats a SHA-256 beats an MD5.
fn rank(a: DigestAlgorithm) -> u8 {
    match a {
        DigestAlgorithm::Sha512 => 3,
        DigestAlgorithm::Sha256 => 2,
        DigestAlgorithm::Md5 => 1,
    }
}

fn decode(header: &'static str, algorithm: DigestAlgorithm, b64: &str) -> Option<ServerDigest> {
    let raw = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok();
    match raw {
        Some(raw) if raw.len() == expected_len(algorithm) => Some(ServerDigest { algorithm, hex: hex::encode(raw), header }),
        _ => {
            tracing::debug!(header, algorithm = algorithm.name(), "a digest header that cannot be read; ignored");
            None
        }
    }
}

/// Every value of `name`, split at commas (a field may repeat).
fn members<'a>(headers: &'a http::HeaderMap, name: &str) -> Vec<&'a str> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .collect()
}

/// `Repr-Digest: sha-256=:BASE64:` — a structured-field dictionary whose
/// values are byte sequences.
fn repr_digest(headers: &http::HeaderMap) -> Vec<ServerDigest> {
    members(headers, "repr-digest")
        .into_iter()
        .filter_map(|m| {
            let (key, value) = m.split_once('=')?;
            let algorithm = match key.trim() {
                "sha-512" => DigestAlgorithm::Sha512,
                "sha-256" => DigestAlgorithm::Sha256,
                _ => return None,
            };
            // Parameters (`;…`) are allowed after the value.
            let value = value.split(';').next()?.trim();
            let inner = value.strip_prefix(':').and_then(|v| v.strip_suffix(':'));
            match inner {
                Some(b64) => decode("Repr-Digest", algorithm, b64),
                None => {
                    tracing::debug!("a Repr-Digest value that is not a byte sequence; ignored");
                    None
                }
            }
        })
        .collect()
}

/// `Digest: SHA-256=BASE64, MD5=BASE64` (RFC 3230; names are
/// case-insensitive).
fn instance_digest(headers: &http::HeaderMap) -> Vec<ServerDigest> {
    members(headers, "digest")
        .into_iter()
        .filter_map(|m| {
            let (key, value) = m.split_once('=')?;
            let algorithm = match key.trim().to_ascii_lowercase().as_str() {
                "sha-512" => DigestAlgorithm::Sha512,
                "sha-256" => DigestAlgorithm::Sha256,
                "md5" => DigestAlgorithm::Md5,
                _ => return None,
            };
            decode("Digest", algorithm, value)
        })
        .collect()
}

/// `x-goog-hash: crc32c=…, md5=…`, unless the object was unzipped for this
/// answer.
fn goog_hash(headers: &http::HeaderMap) -> Vec<ServerDigest> {
    let header = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(|v| v.trim().to_ascii_lowercase());
    let stored = header("x-goog-stored-content-encoding").filter(|e| !e.is_empty() && e != "identity");
    let sent = header("content-encoding").filter(|e| !e.is_empty() && e != "identity");
    let transformed = header("x-guploader-response-body-transformations").is_some_and(|t| !t.is_empty());
    if transformed || (stored.is_some() && stored != sent) {
        return Vec::new();
    }
    members(headers, "x-goog-hash")
        .into_iter()
        .filter_map(|m| {
            let (key, value) = m.split_once('=')?;
            (key.trim().eq_ignore_ascii_case("md5")).then(|| decode("x-goog-hash", DigestAlgorithm::Md5, value)).flatten()
        })
        .collect()
}

/// The digest the server states for the whole file in this answer, if it
/// states one that can be read and does not contradict itself.
pub fn stated(status: http::StatusCode, headers: &http::HeaderMap) -> Option<ServerDigest> {
    let mut found = repr_digest(headers);
    found.extend(instance_digest(headers));
    found.extend(goog_hash(headers));
    if status == http::StatusCode::OK {
        if let Some(v) = headers.get("content-md5").and_then(|v| v.to_str().ok()) {
            found.extend(decode("Content-MD5", DigestAlgorithm::Md5, v));
        }
    }
    // Two readable values for one algorithm that differ: one of them is
    // wrong, and there is no telling which.
    for a in &found {
        if found.iter().any(|b| b.algorithm == a.algorithm && b.hex != a.hex) {
            tracing::debug!(algorithm = a.algorithm.name(), "the server states two different digests; none is checked");
            return None;
        }
    }
    // The strongest algorithm; among equals, the header listed first above.
    let best = found.iter().map(|d| rank(d.algorithm)).max()?;
    found.into_iter().find(|d| rank(d.algorithm) == best)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(pairs: &[(&str, &str)]) -> http::HeaderMap {
        let mut m = http::HeaderMap::new();
        for (k, v) in pairs {
            m.append(http::HeaderName::from_bytes(k.as_bytes()).unwrap(), http::HeaderValue::from_str(v).unwrap());
        }
        m
    }

    // sha256("hello") and md5("hello"), base64.
    const SHA256_HELLO: &str = "LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=";
    const SHA256_HELLO_HEX: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    const MD5_HELLO: &str = "XUFAKrxLKna5cZ2REBfFkg==";
    const MD5_HELLO_HEX: &str = "5d41402abc4b2a76b9719d911017c592";

    #[test]
    fn repr_digest_is_read_for_a_range_answer() {
        let d = stated(http::StatusCode::PARTIAL_CONTENT, &h(&[("repr-digest", &format!("sha-256=:{SHA256_HELLO}:"))])).unwrap();
        assert_eq!(d, ServerDigest { algorithm: DigestAlgorithm::Sha256, hex: SHA256_HELLO_HEX.into(), header: "Repr-Digest" });
    }

    #[test]
    fn the_strongest_readable_algorithm_wins() {
        let d = stated(http::StatusCode::PARTIAL_CONTENT, &h(&[("digest", &format!("MD5={MD5_HELLO}, SHA-256={SHA256_HELLO}"))])).unwrap();
        assert_eq!(d.algorithm, DigestAlgorithm::Sha256);
        assert_eq!(d.header, "Digest");
    }

    #[test]
    fn goog_hash_md5_is_read_but_not_for_an_unzipped_object() {
        let plain = h(&[("x-goog-hash", "crc32c=n03x6A=="), ("x-goog-hash", &format!("md5={MD5_HELLO}"))]);
        assert_eq!(stated(http::StatusCode::PARTIAL_CONTENT, &plain).unwrap().hex, MD5_HELLO_HEX);
        let unzipped = h(&[("x-goog-hash", &format!("md5={MD5_HELLO}")), ("x-goog-stored-content-encoding", "gzip")]);
        assert_eq!(stated(http::StatusCode::OK, &unzipped), None);
        let stored_as_sent = h(&[("x-goog-hash", &format!("md5={MD5_HELLO}")), ("x-goog-stored-content-encoding", "gzip"), ("content-encoding", "gzip")]);
        assert!(stated(http::StatusCode::OK, &stored_as_sent).is_some());
        let transformed = h(&[("x-goog-hash", &format!("md5={MD5_HELLO}")), ("x-guploader-response-body-transformations", "gunzipped")]);
        assert_eq!(stated(http::StatusCode::OK, &transformed), None);
    }

    #[test]
    fn content_md5_counts_only_for_a_whole_body() {
        let m = h(&[("content-md5", MD5_HELLO)]);
        assert_eq!(stated(http::StatusCode::OK, &m).unwrap().header, "Content-MD5");
        assert_eq!(stated(http::StatusCode::PARTIAL_CONTENT, &m), None, "a 206's Content-MD5 is the slice's");
    }

    #[test]
    fn content_digest_is_never_read() {
        assert_eq!(stated(http::StatusCode::PARTIAL_CONTENT, &h(&[("content-digest", &format!("sha-256=:{SHA256_HELLO}:"))])), None);
    }

    #[test]
    fn unreadable_or_hostile_values_are_ignored() {
        for bad in [
            "sha-256=:not base64!:",
            "sha-256=:AAAA:",                 // decodes, wrong length
            "sha-256=LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=", // not a byte sequence
            "md5=:XUFAKrxLKna5cZ2REBfFkg==:", // not an algorithm Repr-Digest is read for
            "sha-256",
            "=",
            ":::::",
        ] {
            assert_eq!(stated(http::StatusCode::OK, &h(&[("repr-digest", bad)])), None, "{bad}");
        }
        assert_eq!(stated(http::StatusCode::OK, &h(&[("digest", "SHA=qvTGHdzF6KLavt4PO0gs2a6pQ00=, UNIXsum=30637")])), None);
        // A very long value is decoded once and refused by its length.
        let long = format!("SHA-256={}", "A".repeat(64 * 1024));
        assert_eq!(stated(http::StatusCode::OK, &h(&[("digest", &long)])), None);
    }

    #[test]
    fn two_values_that_disagree_say_nothing() {
        let other = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let m = h(&[("repr-digest", &format!("sha-256=:{SHA256_HELLO}:")), ("digest", &format!("SHA-256={other}"))]);
        assert_eq!(stated(http::StatusCode::OK, &m), None);
        // The same value twice is fine.
        let m = h(&[("repr-digest", &format!("sha-256=:{SHA256_HELLO}:")), ("digest", &format!("sha-256={SHA256_HELLO}"))]);
        assert_eq!(stated(http::StatusCode::OK, &m).unwrap().header, "Repr-Digest");
    }
}
