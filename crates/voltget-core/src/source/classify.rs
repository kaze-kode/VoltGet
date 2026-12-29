// SPDX-License-Identifier: AGPL-3.0-only
//! What a source is and can do, read from how it answered — never from
//! whose it is.
//!
//! The probe's answer, the address it came from and the redirects between
//! them say whether a source is a file served directly, one reached by
//! redirect, a page offering the file, or something that needs the browser's
//! sign-in; whether its link looks temporary (a signed or expiring query);
//! and whether ranges, resume and a stable validator can be counted on. The
//! engine reads these as capabilities and degrades by them: a source that
//! cannot be split is one stream, one without a strong validator resumes only
//! on sampled bytes, one that can be refreshed gets each network its own link.

use http::Uri;
use serde::Serialize;

use crate::probe::ProbeOutcome;

/// How the download reached the bytes it downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// The address serves the file itself.
    Direct,
    /// The address redirects to the link that serves it.
    Redirected,
    /// The address is a page; the link that serves the file was found on it
    /// (or given by a provider's own resolver).
    Resolved,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Direct => "direct",
            SourceKind::Redirected => "redirected",
            SourceKind::Resolved => "resolved",
        }
    }
}

/// What a download's source supports, as observed. The engine and the app
/// decide by these, not by the site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SourceProfile {
    pub kind: SourceKind,
    /// A `206` answered a range: the file can be split between connections
    /// and networks.
    pub supports_ranges: bool,
    /// Ranges and a length: an interrupted download continues rather than
    /// starting over.
    pub supports_resume: bool,
    /// A strong `ETag`: a resume is proven by it alone. Without one, a resume
    /// is proven by sampling the bytes on disk.
    pub stable_validator: bool,
    /// The link that serves the bytes looks temporary: a signed or expiring
    /// query, or a link a page or redirect handed out. It is never recorded
    /// as the download's identity and never written to disk.
    pub temporary: bool,
    /// A network turned away, or a link that expired, can be given a fresh
    /// link from the download's own address.
    pub can_refresh: bool,
    /// Pages may be read for the file (off for links a provider or account
    /// generated, which are refreshed only by asking it again).
    pub page_resolution: bool,
    /// The download carries the browser's sign-in (a cookie, a login, an
    /// `Authorization`) for its own site only.
    pub browser_context: bool,
}

/// A probe's answer is a page, not a file: HTML, and no bigger than a page.
/// (A server that labels a large file `text/html` is still serving a file.)
pub fn is_page(outcome: &ProbeOutcome) -> bool {
    const PAGE_LIMIT: u64 = 8 * 1024 * 1024;
    let html = outcome
        .identity
        .content_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("text/html") || t.eq_ignore_ascii_case("application/xhtml+xml"));
    html && (outcome.identity.size == 0 || outcome.identity.size <= PAGE_LIMIT)
}

/// A probe's answer is an API's JSON reply, not a file: a JSON type, and no
/// bigger than a page. Where a file was expected (and is not itself a JSON
/// file, [`expects_json`]), it is read for the file's link like a page is
/// (`page::scan_json`), never saved as the file.
pub fn is_json_answer(outcome: &ProbeOutcome) -> bool {
    const ANSWER_LIMIT: u64 = 8 * 1024 * 1024;
    let json = outcome.identity.content_type.as_deref().is_some_and(is_json_type);
    json && (outcome.identity.size == 0 || outcome.identity.size <= ANSWER_LIMIT)
}

/// `application/json`, `text/json`, or any `…+json` type.
pub fn is_json_type(content_type: &str) -> bool {
    let t = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    t == "application/json" || t == "text/json" || t.ends_with("+json")
}

/// The address names a JSON file (`data.json`, `feed.ndjson`): a JSON answer
/// is then the file itself, not an API's reply about one.
pub fn expects_json(url: &str) -> bool {
    crate::source::page::file_name_in(url)
        .and_then(|n| crate::source::page::extension(&n))
        .is_some_and(|e| matches!(e.as_str(), "json" | "geojson" | "jsonl" | "ndjson" | "har" | "webmanifest"))
}

/// What came back where a file was expected is not the file but something
/// that may lead to it: a page, or an API's JSON reply (unless the address
/// names a JSON file).
pub fn leads_to_file(outcome: &ProbeOutcome, url: &str) -> bool {
    is_page(outcome) || (is_json_answer(outcome) && !expects_json(url) && !expects_json(&outcome.identity.final_url))
}

/// Whether the address says a file is wanted, so a page in its place is a
/// page *offering* it, not the thing to save: a path segment with a file's
/// extension (`/f/<id>/report.zip`), or a query asking for the download
/// (`export=download`, `dl=1`, `download=1`, `attachment=1`). Without either,
/// a page is saved as a page, as it always was. The session also asks it of
/// the address the server redirected to: a stable address may say nothing,
/// and send the browser to one that does.
pub fn file_expected(url: &str) -> bool {
    let Ok(uri) = url.parse::<Uri>() else { return false };
    if crate::source::page::file_name_in(url).is_some() {
        return true;
    }
    uri.query().unwrap_or("").split('&').any(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let (k, v) = (k.to_ascii_lowercase(), v.to_ascii_lowercase());
        match k.as_str() {
            "export" => v == "download",
            "dl" | "download" | "attachment" => matches!(v.as_str(), "1" | "true" | "yes" | ""),
            _ => false,
        }
    })
}

/// A query parameter that carries a signature, an expiry or a token: what
/// makes a link temporary and personal. The conventions of S3, Google Cloud
/// Storage, Azure, CloudFront, Akamai and the generic `token`/`expires`
/// shapes; none of them names a site.
pub fn is_signature_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    matches!(
        k.as_str(),
        "expires" | "expiry" | "expire" | "exp" | "e" | "signature" | "sig" | "sign" | "token" | "auth" | "hmac" | "hash" | "policy"
            | "key-pair-id" | "se" | "sp" | "sv" | "st" | "hdnts" | "hdnea" | "validfrom" | "validto" | "access_token" | "download_token"
            | "response-content-disposition"
    ) || k.starts_with("x-amz-")
        || k.starts_with("x-goog-")
}

/// The link looks temporary: its query carries a signature or an expiry.
pub fn looks_temporary(url: &str) -> bool {
    let Ok(uri) = url.parse::<Uri>() else { return false };
    uri.query()
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty())
        .any(|pair| is_signature_key(pair.split_once('=').map(|(k, _)| k).unwrap_or(pair)))
}

/// When a temporary link says it stops working, as Unix seconds: the
/// earliest of the expiry conventions its query carries. `None` when it
/// names none (most links), or names one that is not a plausible time.
///
/// Read, never trusted further than a hint: a link may stop working sooner
/// (a server's own rule) and a refresh still waits for the server to turn a
/// network away. What it is for is *before* that: a refresh started ahead
/// of the expiry, and a browser's observation that is not used after it.
///
/// The conventions, none of which names a site:
///
/// * `X-Amz-Date` + `X-Amz-Expires`, `X-Goog-Date` + `X-Goog-Expires`
///   (an issue time in `YYYYMMDDTHHMMSSZ` and a lifetime in seconds);
/// * `Expires`, `expiry`, `expire`, `exp`, `e`, `validto`: Unix seconds (or
///   milliseconds);
/// * `se`: an ISO 8601 time or date (a shared-access signature's end);
/// * `hdnts` / `hdnea`: a token whose `exp=` field is Unix seconds.
pub fn expires_at(url: &str) -> Option<u64> {
    let uri = url.parse::<Uri>().ok()?;
    let query = uri.query()?;
    let mut amz_date = None;
    let mut amz_expires = None;
    let mut goog_date = None;
    let mut goog_expires = None;
    let mut found: Vec<u64> = Vec::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k = k.to_ascii_lowercase();
        let v = percent_decode(v);
        match k.as_str() {
            "x-amz-date" => amz_date = compact_time(&v),
            "x-amz-expires" => amz_expires = v.parse::<u64>().ok().filter(|s| *s <= 7 * 24 * 3600),
            "x-goog-date" => goog_date = compact_time(&v),
            "x-goog-expires" => goog_expires = v.parse::<u64>().ok().filter(|s| *s <= 7 * 24 * 3600),
            "expires" | "expiry" | "expire" | "exp" | "e" | "validto" => found.extend(epoch(&v)),
            "se" => found.extend(iso_time(&v)),
            "hdnts" | "hdnea" => found.extend(v.split(['~', '&']).find_map(|f| f.strip_prefix("exp=")).and_then(epoch)),
            _ => {}
        }
    }
    if let (Some(d), Some(s)) = (amz_date, amz_expires) {
        found.push(d + s);
    }
    if let (Some(d), Some(s)) = (goog_date, goog_expires) {
        found.push(d + s);
    }
    found.into_iter().min()
}

/// Seconds left before [`expires_at`], from `now` (Unix seconds): `Some(0)`
/// when it has passed.
pub fn expires_in(url: &str, now: u64) -> Option<u64> {
    expires_at(url).map(|at| at.saturating_sub(now))
}

/// Unix seconds of 2001 and of 2100: a value outside them is not an expiry.
const PLAUSIBLE: std::ops::RangeInclusive<u64> = 978_307_200..=4_102_444_800;

/// Unix seconds, or milliseconds (thirteen digits).
fn epoch(v: &str) -> Option<u64> {
    if v.is_empty() || v.len() > 13 || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = v.parse().ok()?;
    let n = if v.len() == 13 { n / 1000 } else { n };
    PLAUSIBLE.contains(&n).then_some(n)
}

/// `20261003T120000Z`.
fn compact_time(v: &str) -> Option<u64> {
    let b = v.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| v.get(r)?.parse::<u64>().ok();
    unix_time(num(0..4)?, num(4..6)?, num(6..8)?, num(9..11)?, num(11..13)?, num(13..15)?)
}

/// `2026-10-03T12:00:00Z`, `2026-10-03T12:00Z` or `2026-10-03` (the end of
/// that day is not assumed: its start is the time).
fn iso_time(v: &str) -> Option<u64> {
    let v = v.trim();
    let num = |r: std::ops::Range<usize>| v.get(r)?.parse::<u64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    if v.as_bytes().get(4) != Some(&b'-') || v.as_bytes().get(7) != Some(&b'-') {
        return None;
    }
    if v.len() == 10 {
        return unix_time(y, mo, d, 0, 0, 0);
    }
    if v.as_bytes().get(10) != Some(&b'T') {
        return None;
    }
    let (h, mi) = (num(11..13)?, num(14..16)?);
    let s = if v.as_bytes().get(16) == Some(&b':') { num(17..19)? } else { 0 };
    unix_time(y, mo, d, h, mi, s)
}

/// Seconds since 1970 of a UTC civil time, or `None` if it is not one.
fn unix_time(y: u64, mo: u64, d: u64, h: u64, mi: u64, s: u64) -> Option<u64> {
    if !(1970..=2200).contains(&y) || !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let (y, mo) = (y as i64, mo as i64);
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let t = days * 86_400 + (h * 3600 + mi * 60 + s) as i64;
    let t = u64::try_from(t).ok()?;
    PLAUSIBLE.contains(&t).then_some(t)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// A download's profile, from its canonical address, the probe that answered
/// and how the link was reached.
pub fn profile(canonical: &str, outcome: &ProbeOutcome, resolved: bool, can_refresh: bool, page_resolution: bool, browser_context: bool) -> SourceProfile {
    let final_url = outcome.identity.final_url.as_str();
    let kind = if resolved {
        SourceKind::Resolved
    } else if final_url != canonical {
        SourceKind::Redirected
    } else {
        SourceKind::Direct
    };
    let supports_ranges = outcome.range_support.allows_segmentation();
    SourceProfile {
        kind,
        supports_ranges,
        supports_resume: supports_ranges && outcome.identity.size > 0,
        stable_validator: outcome.identity.validator.is_strong(),
        temporary: is_temporary(canonical, final_url, resolved),
        can_refresh,
        page_resolution,
        browser_context,
    }
}

/// Whether the link that serves the bytes is temporary: reached by resolving
/// (`resolved`), signed or expiring, or reached by a redirect to another
/// host (a CDN's token can sit in a path, where nothing else gives it away).
/// The one rule for what the job record keeps and what the resume file
/// records (O3-4).
pub fn is_temporary(canonical: &str, final_url: &str, resolved: bool) -> bool {
    resolved || looks_temporary(final_url) || (final_url != canonical && host_of(final_url) != host_of(canonical))
}

fn host_of(url: &str) -> Option<String> {
    url.parse::<Uri>().ok()?.host().map(str::to_ascii_lowercase)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{RangeSupport, ResourceIdentity, Validator};

    fn outcome(final_url: &str, content_type: &str, size: u64, ranges: bool, v: Validator) -> ProbeOutcome {
        ProbeOutcome {
            identity: ResourceIdentity { final_url: final_url.into(), size, validator: v, content_type: Some(content_type.into()), range_capable: ranges },
            range_support: if ranges { RangeSupport::Supported } else { RangeSupport::IgnoresRange },
            redirect_chain: vec![],
            suggested_file_name: None,
            last_modified: None,
            server_digest: None,
        }
    }

    #[test]
    fn a_page_is_html_the_size_of_a_page() {
        assert!(is_page(&outcome("https://h.example/p", "text/html", 40_000, false, Validator::None)));
        assert!(is_page(&outcome("https://h.example/p", "text/html", 0, false, Validator::None)));
        assert!(!is_page(&outcome("https://h.example/p", "text/html", 900 * 1024 * 1024, true, Validator::None)), "a big file mislabelled is a file");
        assert!(!is_page(&outcome("https://h.example/p", "application/zip", 40_000, true, Validator::None)));
    }

    #[test]
    fn a_file_is_expected_only_when_the_address_says_so() {
        for yes in [
            "https://h.example/file/k3y9/Topaz.zip/file",
            "https://h.example/s/abc/report.pdf",
            "https://h.example/uc?export=download&id=1AbC",
            "https://h.example/f?dl=1",
            "https://h.example/f?id=3&download",
        ] {
            assert!(file_expected(yes), "{yes}");
        }
        for no in ["https://h.example/", "https://h.example/article/how-to", "https://h.example/index.html", "https://h.example/view.php?id=4", "https://h.example/f?dl=0"] {
            assert!(!file_expected(no), "{no}");
        }
    }

    #[test]
    fn signed_and_expiring_links_look_temporary() {
        for yes in [
            "https://bucket.s3.example/k?X-Amz-Expires=300&X-Amz-Signature=ab",
            "https://storage.example/o?X-Goog-Signature=1",
            "https://acct.blob.example/c/f?sv=2024&se=2026&sig=xx",
            "https://cdn.example/f?Expires=1&Signature=2&Key-Pair-Id=3",
            "https://dl.example/f.bin?token=abc",
        ] {
            assert!(looks_temporary(yes), "{yes}");
        }
        for no in ["https://h.example/f.bin", "https://h.example/f.bin?v=2", "https://h.example/f.bin?id=7"] {
            assert!(!looks_temporary(no), "{no}");
        }
    }

    #[test]
    fn a_temporary_link_says_when_it_expires() {
        // 2026-10-03T12:00:00Z.
        const T: u64 = 1_791_028_800;
        assert_eq!(unix_time(2026, 10, 3, 12, 0, 0), Some(T));
        assert_eq!(unix_time(1970, 1, 1, 0, 0, 0), None, "not a plausible expiry");
        assert_eq!(expires_at("https://b.s3.example/k?X-Amz-Date=20261003T120000Z&X-Amz-Expires=300&X-Amz-Signature=ab"), Some(T + 300));
        assert_eq!(expires_at("https://s.example/o?X-Goog-Date=20261003T120000Z&X-Goog-Expires=60&X-Goog-Signature=1"), Some(T + 60));
        assert_eq!(expires_at("https://cdn.example/f?Expires=1791028800&Signature=2&Key-Pair-Id=3"), Some(T));
        assert_eq!(expires_at("https://cdn.example/f?exp=1791028800000"), Some(T), "milliseconds");
        assert_eq!(expires_at("https://a.blob.example/c/f?sv=2024&se=2026-10-03T12%3A00%3A00Z&sig=xx"), Some(T));
        assert_eq!(expires_at("https://a.blob.example/c/f?se=2026-10-03&sig=xx"), Some(T - 12 * 3600));
        assert_eq!(expires_at("https://e.example/f?hdnts=st%3D1%7Eexp%3D1791028800%7Eacl%3D%2F*%7Ehmac%3Dab"), Some(T), "written encoded");
        assert_eq!(expires_at("https://e.example/f?hdnts=st=1~exp=1791028800~acl=/*~hmac=ab"), Some(T));
        // The earliest of several.
        assert_eq!(expires_at("https://x.example/f?expires=1791028900&e=1791028800"), Some(T));
        // None named, or none plausible.
        for none in ["https://h.example/f.bin", "https://h.example/f.bin?v=2", "https://h.example/f?expires=soon", "https://h.example/f?exp=12", "https://h.example/f?X-Amz-Date=bad&X-Amz-Expires=300", "not a url"] {
            assert_eq!(expires_at(none), None, "{none}");
        }
        assert_eq!(expires_in("https://cdn.example/f?Expires=1791028800", T - 30), Some(30));
        assert_eq!(expires_in("https://cdn.example/f?Expires=1791028800", T + 30), Some(0), "passed");
    }

    #[test]
    fn a_profile_is_read_from_behaviour() {
        let direct = profile("https://h.example/f.bin", &outcome("https://h.example/f.bin", "application/zip", 10, true, Validator::Strong("\"a\"".into())), false, true, true, false);
        assert_eq!(direct.kind, SourceKind::Direct);
        assert!(direct.supports_ranges && direct.supports_resume && direct.stable_validator && !direct.temporary);
        let cdn = profile("https://h.example/get/7", &outcome("https://cdn.example/x/7?sig=1", "application/zip", 10, true, Validator::None), false, true, true, true);
        assert_eq!(cdn.kind, SourceKind::Redirected);
        assert!(cdn.temporary && !cdn.stable_validator && cdn.browser_context);
        let page = profile("https://h.example/file/7/a.zip/file", &outcome("https://dl1.h.example/t/7/a.zip", "application/zip", 10, false, Validator::None), true, true, true, false);
        assert_eq!(page.kind, SourceKind::Resolved);
        assert!(page.temporary && !page.supports_resume);
    }
}
