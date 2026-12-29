// SPDX-License-Identifier: AGPL-3.0-only
//! Validation of everything a browser sends.
//!
//! Every value that reaches the Core from a browser passes through here first.
//! The rules err towards refusing: a refused handoff leaves the download with
//! the browser, which is a safe failure; an accepted hostile one is not.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use http::Uri;

/// Longest URL accepted. Browsers handle longer, but nothing legitimate a
/// download manager is handed comes close, and the cap bounds log and store
/// sizes.
pub const MAX_URL_BYTES: usize = 8192;
pub const MAX_FILE_NAME_BYTES: usize = 255;
pub const MAX_MIME_BYTES: usize = 127;
pub const MAX_COOKIES: usize = 64;
pub const MAX_COOKIE_NAME_BYTES: usize = 256;
pub const MAX_COOKIE_VALUE_BYTES: usize = 4096;
/// Total size of the `Cookie` header built from one request's cookies.
pub const MAX_COOKIE_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_BATCH_ITEMS: usize = 200;
/// Links in one add the user reviews before anything is created (ENG-085:
/// every link on a page); as many as the Batch window takes.
pub const MAX_REVIEW_ITEMS: usize = 1000;
pub const MAX_VERSION_BYTES: usize = 32;
/// Longer than any real browser's User-Agent.
pub const MAX_USER_AGENT_BYTES: usize = 512;
/// The longest observed (evidence) URL: the resolver's own bound on
/// browser evidence (`voltget_core::source::evidence`).
pub const MAX_OBSERVED_URL_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ValidationError {
    #[error("{field} is too long")]
    TooLong { field: &'static str },
    #[error("{field} is empty")]
    Empty { field: &'static str },
    #[error("{field} contains control characters")]
    ControlCharacters { field: &'static str },
    #[error("{field} is not a valid URL")]
    InvalidUrl { field: &'static str },
    #[error("{field} must be http or https")]
    UnsupportedScheme { field: &'static str },
    #[error("{field} must not embed a user name or password")]
    EmbeddedCredentials { field: &'static str },
    #[error("{field} points at a loopback or link-local address")]
    BlockedAddress { field: &'static str },
    #[error("{field} is not a valid identifier")]
    InvalidId { field: &'static str },
    #[error("cookie {index} is not valid for this URL: {why}")]
    Cookie { index: usize, why: &'static str },
    #[error("too many {field}")]
    TooMany { field: &'static str },
}

fn bounded(field: &'static str, s: &str, max: usize) -> Result<(), ValidationError> {
    if s.len() > max {
        return Err(ValidationError::TooLong { field });
    }
    if s.chars().any(char::is_control) {
        return Err(ValidationError::ControlCharacters { field });
    }
    Ok(())
}

/// A short free-text value (browser version, label, MIME type).
pub fn short_text(field: &'static str, s: &str, max: usize) -> Result<(), ValidationError> {
    bounded(field, s, max)
}

/// The browser's User-Agent: printable ASCII only, as a header value must be.
pub fn user_agent(s: &str) -> Result<(), ValidationError> {
    bounded("user agent", s, MAX_USER_AGENT_BYTES)?;
    if s.is_empty() {
        return Err(ValidationError::Empty { field: "user agent" });
    }
    if !s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return Err(ValidationError::ControlCharacters { field: "user agent" });
    }
    Ok(())
}

/// A download URL from the browser.
///
/// * http or https only.
/// * No `user:password@` — credentials in URLs end up in logs and histories,
///   and browsers stopped honouring them for navigation long ago.
/// * Host must not be loopback, unspecified, or link-local (which includes the
///   169.254.169.254 cloud metadata address). A page cannot use the extension
///   to make VoltGet fetch from services bound to this machine. Private LAN
///   addresses stay allowed: NAS and intranet downloads are legitimate.
///
/// Returns the parsed URI with any fragment removed; fragments are never sent
/// to a server.
pub fn download_url(field: &'static str, raw: &str) -> Result<Uri, ValidationError> {
    if raw.is_empty() {
        return Err(ValidationError::Empty { field });
    }
    bounded(field, raw, MAX_URL_BYTES)?;
    if raw.chars().any(char::is_whitespace) {
        return Err(ValidationError::InvalidUrl { field });
    }
    let without_fragment = raw.split('#').next().unwrap_or(raw);
    let uri: Uri = without_fragment
        .parse()
        .map_err(|_| ValidationError::InvalidUrl { field })?;
    match uri.scheme_str() {
        Some("http") | Some("https") => {}
        Some(_) => return Err(ValidationError::UnsupportedScheme { field }),
        None => return Err(ValidationError::InvalidUrl { field }),
    }
    let authority = uri
        .authority()
        .ok_or(ValidationError::InvalidUrl { field })?;
    if authority.as_str().contains('@') {
        return Err(ValidationError::EmbeddedCredentials { field });
    }
    let host = uri.host().ok_or(ValidationError::InvalidUrl { field })?;
    if host.is_empty() {
        return Err(ValidationError::InvalidUrl { field });
    }
    if is_blocked_host(host) {
        return Err(ValidationError::BlockedAddress { field });
    }
    Ok(uri)
}

/// A referrer or page URL. Same syntax rules, but the address policy does not
/// apply — a referrer is sent as a header, never fetched.
pub fn page_url(field: &'static str, raw: &str) -> Result<Uri, ValidationError> {
    bounded(field, raw, MAX_URL_BYTES)?;
    let without_fragment = raw.split('#').next().unwrap_or(raw);
    let uri: Uri = without_fragment
        .parse()
        .map_err(|_| ValidationError::InvalidUrl { field })?;
    match uri.scheme_str() {
        Some("http") | Some("https") => {}
        _ => return Err(ValidationError::UnsupportedScheme { field }),
    }
    if uri.authority().is_some_and(|a| a.as_str().contains('@')) {
        return Err(ValidationError::EmbeddedCredentials { field });
    }
    Ok(uri)
}

fn is_blocked_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    let literal = h.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(&h);
    match literal.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => blocked_v4(v4),
        Ok(IpAddr::V6(v6)) => blocked_v6(v6),
        // Not a literal. Decimal/octal/hex shorthands (`2130706433`, `0x7f.1`)
        // are resolved by some stacks as loopback; refuse anything that is
        // all digits, dots and hex markers but did not parse as dotted quad.
        Err(_) => looks_like_numeric_host(literal),
    }
}

fn blocked_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_unspecified() || ip.is_link_local() || ip.octets()[0] == 0
}

fn blocked_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    // fe80::/10 link-local.
    if (ip.segments()[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // IPv4-mapped (`::ffff:a.b.c.d`) and the deprecated IPv4-compatible
    // (`::a.b.c.d`) forms of a blocked IPv4 address. `to_ipv4` covers both;
    // `to_ipv4_mapped` alone let `[::127.0.0.1]` through. No legitimate
    // download uses the compatible form, so refusing it costs nothing.
    if let Some(v4) = ip.to_ipv4() {
        return blocked_v4(v4);
    }
    false
}

/// Whether every label is decimal digits or `0x` + hex digits. No DNS name is
/// shaped like that (top-level domains are never numeric), so such a host can
/// only be an address in a shorthand some resolvers accept.
fn looks_like_numeric_host(h: &str) -> bool {
    !h.is_empty()
        && h.split('.').all(|label| {
            if let Some(hex) = label.strip_prefix("0x") {
                !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
            } else {
                !label.is_empty() && label.bytes().all(|b| b.is_ascii_digit())
            }
        })
}

/// A file-name *hint* from the browser. The Core sanitises again and never
/// lets a name contain a path; this only bounds it and refuses the obvious.
pub fn file_name_hint(raw: &str) -> Result<(), ValidationError> {
    const FIELD: &str = "file name";
    if raw.trim().is_empty() {
        return Err(ValidationError::Empty { field: FIELD });
    }
    bounded(FIELD, raw, MAX_FILE_NAME_BYTES)?;
    Ok(())
}

/// A client-generated UUID (install id, handoff id): lower-case hex, 8-4-4-4-12.
pub fn uuid(field: &'static str, raw: &str) -> Result<(), ValidationError> {
    let ok = raw.len() == 36
        && raw.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
        });
    if ok {
        Ok(())
    } else {
        Err(ValidationError::InvalidId { field })
    }
}

/// A request correlation id: 1–64 of `[A-Za-z0-9_-]`.
pub fn request_id(raw: &str) -> Result<(), ValidationError> {
    let ok = !raw.is_empty()
        && raw.len() <= 64
        && raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(ValidationError::InvalidId { field: "request id" })
    }
}

/// A pairing token: exactly 64 lower-case hex characters (256 bits).
pub fn token(raw: &str) -> Result<(), ValidationError> {
    let ok = raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if ok {
        Ok(())
    } else {
        Err(ValidationError::InvalidId { field: "token" })
    }
}

/// One cookie as the browser's cookies API reports it.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserCookie {
    pub name: String,
    pub value: String,
    /// As reported: `.example.com` for domain cookies, `example.com` for
    /// host-only ones.
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub host_only: bool,
    /// For a partitioned cookie (CHIPS), the top-level site the browser keeps
    /// it under (`https://example.com`), sent only by an extension that saw
    /// the feature `partitioned_cookies` (ENG-040). `None`: unpartitioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition: Option<String>,
}

impl std::fmt::Debug for BrowserCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserCookie")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("domain", &self.domain)
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("host_only", &self.host_only)
            .field("partition", &self.partition)
            .finish()
    }
}

/// Build the `Cookie` header for `url` from cookies the browser supplied.
///
/// The extension asks the browser for exactly the cookies of the right store
/// for this URL, but that is the extension's claim. Every cookie is checked
/// again against RFC 6265 matching — domain, path, `Secure` — so a buggy or
/// hostile extension cannot attach cookies for one site to a request to
/// another. Returns `None` when there are no cookies.
pub fn cookie_header_for(url: &Uri, cookies: &[BrowserCookie]) -> Result<Option<String>, ValidationError> {
    cookie_header_within(url, cookies, None)
}

/// [`cookie_header_for`] for a download from the page `top_level`: a
/// partitioned cookie is kept only when its partition is that page's own
/// top-level site (ENG-040), and left out otherwise, as the browser itself
/// would not send it there. Without a known page, none is kept.
pub fn cookie_header_within(url: &Uri, cookies: &[BrowserCookie], top_level: Option<&Uri>) -> Result<Option<String>, ValidationError> {
    if cookies.len() > MAX_COOKIES {
        return Err(ValidationError::TooMany { field: "cookies" });
    }
    let host = url.host().unwrap_or("").trim_end_matches('.').to_ascii_lowercase();
    let host = host.trim_start_matches('[').trim_end_matches(']').to_string();
    let https = url.scheme_str() == Some("https");
    let path = if url.path().is_empty() { "/" } else { url.path() };

    let mut parts = Vec::with_capacity(cookies.len());
    for (index, c) in cookies.iter().enumerate() {
        let bad = |why| ValidationError::Cookie { index, why };
        if c.name.is_empty() || c.name.len() > MAX_COOKIE_NAME_BYTES {
            return Err(bad("name length"));
        }
        if c.value.len() > MAX_COOKIE_VALUE_BYTES {
            return Err(bad("value length"));
        }
        // Characters that would let a value break out of the header or start
        // another cookie.
        if !c.name.bytes().all(is_cookie_name_byte) {
            return Err(bad("name characters"));
        }
        if c.value.bytes().any(|b| b < 0x20 || b == 0x7f || b == b';') {
            return Err(bad("value characters"));
        }
        if c.secure && !https {
            return Err(bad("secure cookie over http"));
        }
        let domain = c.domain.trim_start_matches('.').trim_end_matches('.').to_ascii_lowercase();
        if domain.is_empty() {
            return Err(bad("empty domain"));
        }
        let domain_ok = if c.host_only {
            host == domain
        } else {
            host == domain || (host.ends_with(&domain) && host[..host.len() - domain.len()].ends_with('.'))
        };
        if !domain_ok {
            return Err(bad("domain does not match the URL"));
        }
        if !path_matches(path, &c.path) {
            return Err(bad("path does not match the URL"));
        }
        if let Some(p) = &c.partition {
            if !partition_within(p, top_level) {
                continue;
            }
        }
        parts.push(format!("{}={}", c.name, c.value));
    }
    if parts.is_empty() {
        return Ok(None);
    }
    let header = parts.join("; ");
    if header.len() > MAX_COOKIE_HEADER_BYTES {
        return Err(ValidationError::TooLong { field: "cookie header" });
    }
    Ok(Some(header))
}

fn is_cookie_name_byte(b: u8) -> bool {
    // RFC 6265 token: visible ASCII except separators.
    b > 0x20 && b < 0x7f && !b"()<>@,;:\\\"/[]?={}".contains(&b)
}

/// Whether a cookie partitioned under `partition` (a schemeful site,
/// `https://example.com`) belongs to a download from the page `top_level`:
/// the same scheme, and the page's host the site's or one under it.
fn partition_within(partition: &str, top_level: Option<&Uri>) -> bool {
    let Some(page) = top_level else { return false };
    let Ok(site) = partition.parse::<Uri>() else { return false };
    let (Some(site_host), Some(page_host)) = (site.host(), page.host()) else { return false };
    let site_host = site_host.trim_end_matches('.').to_ascii_lowercase();
    let page_host = page_host.trim_end_matches('.').to_ascii_lowercase();
    site.scheme_str() == Some("https")
        && page.scheme_str() == site.scheme_str()
        && site_host.contains('.')
        && (page_host == site_host || page_host.ends_with(&format!(".{site_host}")))
}

/// RFC 6265 §5.1.4 path-match.
fn path_matches(request: &str, cookie: &str) -> bool {
    let cookie = if cookie.is_empty() { "/" } else { cookie };
    if request == cookie {
        return true;
    }
    request.starts_with(cookie) && (cookie.ends_with('/') || request[cookie.len()..].starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(name: &str, domain: &str, path: &str, secure: bool, host_only: bool) -> BrowserCookie {
        BrowserCookie {
            name: name.into(),
            value: "v".into(),
            domain: domain.into(),
            path: path.into(),
            secure,
            host_only,
            partition: None,
        }
    }

    /// ENG-040: a partitioned cookie goes only with a download from a page of
    /// its own top-level site, as the browser itself would send it.
    #[test]
    fn a_partitioned_cookie_is_kept_only_within_its_own_top_level_site() {
        let url: Uri = "https://cdn.example/file.zip".parse().unwrap();
        let plain = cookie("u", "cdn.example", "/", true, true);
        let mut part = cookie("p", "cdn.example", "/", true, true);
        part.partition = Some("https://site.example".into());
        let both = [plain, part];
        let page = |s: &str| s.parse::<Uri>().unwrap();
        let within = |p: Option<Uri>| cookie_header_within(&url, &both, p.as_ref()).unwrap();
        assert_eq!(within(Some(page("https://www.site.example/page"))).as_deref(), Some("u=v; p=v"));
        assert_eq!(within(Some(page("https://site.example/"))).as_deref(), Some("u=v; p=v"));
        for other in ["https://evil.example/", "https://notsite.example/", "http://www.site.example/", "https://site.example.evil.example/"] {
            assert_eq!(within(Some(page(other))).as_deref(), Some("u=v"), "{other}");
        }
        assert_eq!(within(None).as_deref(), Some("u=v"), "no page known: none kept");
        assert_eq!(cookie_header_for(&url, &both).unwrap().as_deref(), Some("u=v"));
    }

    #[test]
    fn accepts_ordinary_download_urls_and_strips_fragments() {
        let u = download_url("url", "https://cdn.example.com/a/b.iso?x=1#frag").unwrap();
        assert_eq!(u.to_string(), "https://cdn.example.com/a/b.iso?x=1");
        download_url("url", "http://192.168.1.20/share/file.zip").unwrap();
        download_url("url", "http://10.0.0.5:8080/x").unwrap();
    }

    #[test]
    fn refuses_schemes_credentials_and_local_addresses() {
        use ValidationError::*;
        type Expect = fn(&ValidationError) -> bool;
        let cases: &[(&str, Expect)] = &[
            ("file:///C:/Windows/win.ini", |e| matches!(e, UnsupportedScheme { .. } | InvalidUrl { .. })),
            ("javascript:alert(1)", |e| matches!(e, UnsupportedScheme { .. } | InvalidUrl { .. })),
            ("ftp://example.com/x", |e| matches!(e, UnsupportedScheme { .. })),
            ("https://user:pass@example.com/x", |e| matches!(e, EmbeddedCredentials { .. })),
            ("http://127.0.0.1:9222/json", |e| matches!(e, BlockedAddress { .. })),
            ("http://127.8.8.8/", |e| matches!(e, BlockedAddress { .. })),
            ("http://localhost:3000/", |e| matches!(e, BlockedAddress { .. })),
            ("http://api.localhost/", |e| matches!(e, BlockedAddress { .. })),
            ("http://[::1]/", |e| matches!(e, BlockedAddress { .. })),
            ("http://[::ffff:127.0.0.1]/", |e| matches!(e, BlockedAddress { .. })),
            // The deprecated IPv4-compatible form (`::a.b.c.d`).
            ("http://[::127.0.0.1]/", |e| matches!(e, BlockedAddress { .. })),
            ("http://[::169.254.169.254]/", |e| matches!(e, BlockedAddress { .. })),
            ("http://[fe80::1]/", |e| matches!(e, BlockedAddress { .. })),
            ("http://169.254.169.254/latest/meta-data/", |e| matches!(e, BlockedAddress { .. })),
            ("http://0.0.0.0/", |e| matches!(e, BlockedAddress { .. })),
            ("http://2130706433/", |e| matches!(e, BlockedAddress { .. })),
            ("http://0x7f.1/", |e| matches!(e, BlockedAddress { .. })),
            ("https://exa mple.com/", |e| matches!(e, InvalidUrl { .. })),
            ("https://example.com/\u{0}", |e| matches!(e, ControlCharacters { .. })),
            ("", |e| matches!(e, Empty { .. })),
        ];
        for (url, expected) in cases {
            let err = download_url("url", url).expect_err(url);
            assert!(expected(&err), "{url}: got {err:?}");
        }
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL_BYTES));
        assert!(matches!(download_url("url", &long), Err(ValidationError::TooLong { .. })));
    }

    #[test]
    fn ordinary_names_that_contain_hex_letters_are_not_mistaken_for_numbers() {
        download_url("url", "https://cafe.example/").unwrap();
        download_url("url", "https://deadbeef.com/").unwrap();
        download_url("url", "https://abc/").unwrap();
    }

    #[test]
    fn cookies_must_match_the_url_they_are_sent_to() {
        let url: Uri = "https://files.example.com/dl/report.pdf".parse().unwrap();
        let ok = [
            cookie("sid", ".example.com", "/", true, false),
            cookie("host", "files.example.com", "/dl", false, true),
        ];
        assert_eq!(cookie_header_for(&url, &ok).unwrap().as_deref(), Some("sid=v; host=v"));

        for (c, why) in [
            (cookie("x", "other.com", "/", false, false), "domain"),
            (cookie("x", "evilexample.com", "/", false, false), "suffix without dot"),
            (cookie("x", "example.com", "/", false, true), "host-only on parent"),
            (cookie("x", "files.example.com", "/admin", false, true), "path"),
            (cookie("x", "files.example.com", "/d", false, true), "path prefix without slash"),
            (cookie("a;b", "files.example.com", "/", false, true), "name characters"),
        ] {
            assert!(cookie_header_for(&url, &[c]).is_err(), "{why}");
        }

        let http: Uri = "http://files.example.com/x".parse().unwrap();
        assert!(cookie_header_for(&http, &[cookie("s", "files.example.com", "/", true, true)]).is_err());

        let mut injected = cookie("s", "files.example.com", "/", false, true);
        injected.value = "a; admin=1".into();
        assert!(cookie_header_for(&url, &[injected]).is_err(), "value must not add a cookie");
        assert_eq!(cookie_header_for(&url, &[]).unwrap(), None);
    }

    #[test]
    fn cookie_debug_output_never_contains_the_value() {
        let mut c = cookie("session", "example.com", "/", true, true);
        c.value = "super-secret-session-value".into();
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("super-secret"), "{dbg}");
        assert!(dbg.contains("session"));
    }

    #[test]
    fn identifiers_are_strict() {
        uuid("id", "123e4567-e89b-42d3-a456-426614174000").unwrap();
        assert!(uuid("id", "123E4567-E89B-42D3-A456-426614174000").is_err());
        assert!(uuid("id", "../../../etc/passwd-0000-0000-0000000").is_err());
        request_id("req-1_a").unwrap();
        assert!(request_id("").is_err());
        assert!(request_id("a b").is_err());
        token(&"ab".repeat(32)).unwrap();
        assert!(token(&"AB".repeat(32)).is_err());
        assert!(token("short").is_err());
    }
}
