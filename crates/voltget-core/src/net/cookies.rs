// SPDX-License-Identifier: AGPL-3.0-only
//! A download's cookie jar (ENG-039): RFC 6265 (and the 6265bis rules that
//! protect `Secure` cookies), in memory, one per download, never written to
//! disk.
//!
//! Before it, a download had only the browser's `Cookie` header, sent to the
//! one origin it came for, and every `Set-Cookie` was ignored: a link that
//! redirects through a sign-in or a CDN that sets its own cookie on the way to
//! the file failed. Now what a server sets on the way is kept for the
//! download and sent where the cookie's own rules say:
//!
//! * `Domain` must domain-match the host that set it and must not be a public
//!   suffix ([`public_suffix`]): `example.co.uk` may set a cookie for
//!   `dl.example.co.uk`, nothing may set one for `co.uk`. Without `Domain`
//!   the cookie goes back to that host alone.
//! * `Path`, expiry (`Max-Age` before `Expires`), `Secure` (sent over HTTPS
//!   only, and never set over plain HTTP), the `__Secure-` and `__Host-`
//!   prefixes.
//! * A partitioned cookie (CHIPS) is kept under the partition (top-level
//!   site) the download came from and sent only within it.
//! * Bounded: 50 cookies per domain, 1000 per download, 4 KiB each.
//!
//! The browser's own hand-off cookies are not in the jar: they keep their
//! rule, the download's own origin only ([`super::context::RequestContext`]).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use http::{HeaderValue, Uri};

// ── the Public Suffix List ─────────────────────────────────────────────────

struct Suffixes {
    rules: HashSet<String>,
    /// `*.x` rules, by `x`.
    wildcards: HashSet<String>,
    /// `!y.x` rules, by `y.x`.
    exceptions: HashSet<String>,
}

fn suffixes() -> &'static Suffixes {
    static S: OnceLock<Suffixes> = OnceLock::new();
    S.get_or_init(|| {
        let mut s = Suffixes { rules: HashSet::new(), wildcards: HashSet::new(), exceptions: HashSet::new() };
        for line in include_str!("../../data/public_suffix_list.dat").lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }
            let rule = line.to_ascii_lowercase();
            if let Some(e) = rule.strip_prefix('!') {
                s.exceptions.insert(e.to_string());
            } else if let Some(w) = rule.strip_prefix("*.") {
                s.wildcards.insert(w.to_string());
            } else {
                s.rules.insert(rule);
            }
        }
        s
    })
}

/// Whether `domain` (lower case, no trailing dot) is a public suffix: one
/// under which unrelated parties register names (`com`, `co.uk`,
/// `github.io`). A name of one label is one too (the PSL's default rule).
pub fn public_suffix(domain: &str) -> bool {
    let d = domain.trim_end_matches('.').to_ascii_lowercase();
    if d.is_empty() || !d.contains('.') {
        return true;
    }
    let s = suffixes();
    if s.exceptions.contains(&d) {
        return false;
    }
    if s.rules.contains(&d) {
        return true;
    }
    d.split_once('.').is_some_and(|(_, parent)| s.wildcards.contains(parent))
}

// ── cookies ────────────────────────────────────────────────────────────────

const MAX_PER_DOMAIN: usize = 50;
const MAX_COOKIES: usize = 1000;
const MAX_SIZE: usize = 4096;

#[derive(Clone, Debug)]
struct Cookie {
    name: String,
    value: String,
    /// Lower case, no leading dot.
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    expires: Option<SystemTime>,
    partition: Option<String>,
    created: u64,
}

impl Cookie {
    fn live(&self, now: SystemTime) -> bool {
        self.expires.is_none_or(|t| t > now)
    }
}

#[derive(Default)]
struct Jar {
    cookies: Vec<Cookie>,
    next: u64,
}

/// One download's cookies, shared by every request it makes. `Debug` shows
/// how many, never a name or a value.
#[derive(Clone, Default)]
pub struct CookieJar {
    inner: Arc<Mutex<Jar>>,
    /// The top-level site the download came from, for partitioned cookies.
    partition: Option<String>,
}

impl std::fmt::Debug for CookieJar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CookieJar({} cookies)", self.inner.lock().unwrap().cookies.len())
    }
}

fn host_of(uri: &Uri) -> Option<String> {
    uri.host().map(|h| h.trim_matches(['[', ']']).trim_end_matches('.').to_ascii_lowercase())
}

fn is_ip(host: &str) -> bool {
    host.parse::<std::net::IpAddr>().is_ok()
}

/// RFC 6265 §5.1.3.
fn domain_match(host: &str, domain: &str) -> bool {
    host == domain || (!is_ip(host) && host.len() > domain.len() && host.ends_with(domain) && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
}

/// RFC 6265 §5.1.4: the default path, the request path up to its last `/`.
fn default_path(uri: &Uri) -> String {
    let p = uri.path();
    if !p.starts_with('/') {
        return "/".into();
    }
    match p.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => p[..i].to_string(),
    }
}

/// RFC 6265 §5.1.4.
fn path_match(request: &str, cookie: &str) -> bool {
    request == cookie
        || (request.starts_with(cookie) && (cookie.ends_with('/') || request.as_bytes().get(cookie.len()) == Some(&b'/')))
}

impl CookieJar {
    /// An empty jar for a download that came from `partition` (the browser's
    /// top-level site, for partitioned cookies), if known.
    pub fn new(partition: Option<String>) -> Self {
        Self { inner: Arc::default(), partition: partition.map(|p| p.to_ascii_lowercase()) }
    }

    /// Cookies in the jar (tests, diagnostics).
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().cookies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Take in the `Set-Cookie` headers of a response from `from`.
    pub fn store<'a>(&self, from: &Uri, values: impl Iterator<Item = &'a HeaderValue>) {
        let now = SystemTime::now();
        for v in values {
            if let Some(c) = self.parse(from, v.as_bytes(), now) {
                self.insert(c, now);
            }
        }
    }

    fn parse(&self, from: &Uri, raw: &[u8], now: SystemTime) -> Option<Cookie> {
        if raw.len() > MAX_SIZE {
            return None;
        }
        let text = std::str::from_utf8(raw).ok()?;
        let host = host_of(from)?;
        let secure_origin = from.scheme_str() == Some("https");
        let mut parts = text.split(';');
        let (name, value) = parts.next()?.split_once('=')?;
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() || name.chars().any(|c| c.is_control() || c == ' ') || value.chars().any(char::is_control) {
            return None;
        }
        let (mut domain_attr, mut path, mut secure, mut partitioned) = (None::<String>, None::<String>, false, false);
        let (mut max_age, mut expires) = (None::<i64>, None::<SystemTime>);
        for attr in parts {
            let (k, v) = attr.split_once('=').map_or((attr.trim(), ""), |(k, v)| (k.trim(), v.trim()));
            match k.to_ascii_lowercase().as_str() {
                "domain" if !v.is_empty() => domain_attr = Some(v.trim_start_matches('.').trim_end_matches('.').to_ascii_lowercase()),
                "path" if v.starts_with('/') => path = Some(v.to_string()),
                "secure" => secure = true,
                "partitioned" => partitioned = true,
                "max-age" => max_age = v.parse::<i64>().ok(),
                "expires" => expires = httpdate::parse_http_date(v).ok(),
                _ => {}
            }
        }
        // A Secure cookie is never set over plain HTTP (6265bis §5.6 step 9).
        if secure && !secure_origin {
            return None;
        }
        let (domain, host_only) = match domain_attr {
            None => (host.clone(), true),
            Some(d) if is_ip(&host) => {
                if d != host {
                    return None;
                }
                (host.clone(), true)
            }
            Some(d) => {
                if public_suffix(&d) {
                    // A server may set a cookie for itself, never for a suffix
                    // above it.
                    if d != host {
                        return None;
                    }
                    (host.clone(), true)
                } else if domain_match(&host, &d) {
                    (d, false)
                } else {
                    return None;
                }
            }
        };
        // The prefixes (6265bis §4.1.3).
        if name.starts_with("__Secure-") && !secure {
            return None;
        }
        if name.starts_with("__Host-") && (!secure || !host_only || path.as_deref() != Some("/")) {
            return None;
        }
        let expires = match (max_age, expires) {
            (Some(s), _) if s <= 0 => Some(SystemTime::UNIX_EPOCH),
            (Some(s), _) => now.checked_add(Duration::from_secs(s as u64)),
            (None, e) => e,
        };
        // CHIPS: partitioned cookies are Secure, and kept within the
        // download's top-level site; without one there is nowhere to keep them.
        let partition = if partitioned {
            if !secure {
                return None;
            }
            Some(self.partition.clone()?)
        } else {
            None
        };
        Some(Cookie {
            name: name.to_string(),
            value: value.to_string(),
            domain,
            host_only,
            path: path.unwrap_or_else(|| default_path(from)),
            secure,
            expires,
            partition,
            created: 0,
        })
    }

    fn insert(&self, mut c: Cookie, now: SystemTime) {
        let mut jar = self.inner.lock().unwrap();
        jar.cookies.retain(|k| k.live(now));
        let same = jar
            .cookies
            .iter()
            .position(|k| k.name == c.name && k.domain == c.domain && k.path == c.path && k.partition == c.partition);
        if let Some(i) = same {
            c.created = jar.cookies[i].created;
            jar.cookies.remove(i);
        } else {
            c.created = jar.next;
            jar.next += 1;
        }
        // An expired cookie only removes the one it replaces.
        if !c.live(now) {
            return;
        }
        if jar.cookies.iter().filter(|k| k.domain == c.domain).count() >= MAX_PER_DOMAIN || jar.cookies.len() >= MAX_COOKIES {
            return;
        }
        jar.cookies.push(c);
    }

    /// The `Cookie` header value for a request to `to`, if any cookie of the
    /// jar goes there.
    pub fn header_for(&self, to: &Uri) -> Option<String> {
        let host = host_of(to)?;
        let secure = to.scheme_str() == Some("https");
        let path = if to.path().is_empty() { "/" } else { to.path() };
        let now = SystemTime::now();
        let jar = self.inner.lock().unwrap();
        let mut chosen: Vec<&Cookie> = jar
            .cookies
            .iter()
            .filter(|c| c.live(now))
            .filter(|c| if c.host_only { c.domain == host } else { domain_match(&host, &c.domain) })
            .filter(|c| path_match(path, &c.path))
            .filter(|c| !c.secure || secure)
            .filter(|c| c.partition.is_none() || c.partition == self.partition)
            .collect();
        if chosen.is_empty() {
            return None;
        }
        // Longer paths first, then older (RFC 6265 §5.4 step 2).
        chosen.sort_by(|a, b| b.path.len().cmp(&a.path.len()).then(a.created.cmp(&b.created)));
        Some(chosen.iter().map(|c| format!("{}={}", c.name, c.value)).collect::<Vec<_>>().join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    fn set(jar: &CookieJar, from: &str, values: &[&str]) {
        let values: Vec<HeaderValue> = values.iter().map(|v| HeaderValue::from_str(v).unwrap()).collect();
        jar.store(&uri(from), values.iter());
    }

    #[test]
    fn public_suffixes_are_read_from_the_vendored_list() {
        for s in ["com", "co.uk", "github.io", "s3.amazonaws.com", "anything.ck", "localhost", "example"] {
            assert!(public_suffix(s), "{s}");
        }
        for s in ["example.com", "example.co.uk", "user.github.io", "www.ck", "files.example.org"] {
            assert!(!public_suffix(s), "{s}");
        }
    }

    #[test]
    fn a_cookie_goes_back_where_its_domain_and_path_say() {
        let jar = CookieJar::new(None);
        set(&jar, "https://www.example.com/login/form", &["host=1", "wide=2; Domain=example.com; Path=/", "deep=3; Path=/files"]);
        // Host-only and the default path (/login) for the host that set it.
        // Longer paths first (RFC 6265 §5.4).
        assert_eq!(jar.header_for(&uri("https://www.example.com/login/x")).as_deref(), Some("host=1; wide=2"));
        // Domain=example.com reaches a sibling subdomain (www -> dl), the
        // host-only one does not.
        assert_eq!(jar.header_for(&uri("https://dl.example.com/files/a.zip")).as_deref(), Some("wide=2"));
        assert_eq!(jar.header_for(&uri("https://www.example.com/files/a.zip")).as_deref(), Some("deep=3; wide=2"));
        // Never another site, never one that merely ends with the name.
        assert_eq!(jar.header_for(&uri("https://example.org/")), None);
        assert_eq!(jar.header_for(&uri("https://badexample.com/")), None);
    }

    #[test]
    fn nothing_may_set_a_cookie_for_a_public_suffix_or_another_site() {
        let jar = CookieJar::new(None);
        set(&jar, "https://a.example.co.uk/", &["s=1; Domain=co.uk", "t=2; Domain=other.example", "u=3; Domain=b.example.co.uk"]);
        assert!(jar.is_empty(), "{jar:?}");
        // A site may name itself even when it is listed as a suffix: host-only.
        set(&jar, "https://user.github.io/", &["v=4; Domain=github.io", "w=5; Domain=user.github.io"]);
        assert_eq!(jar.header_for(&uri("https://user.github.io/")).as_deref(), Some("w=5"));
        assert_eq!(jar.header_for(&uri("https://other.github.io/")), None, "github.io users are unrelated sites");
    }

    #[test]
    fn secure_cookies_stay_on_https_and_are_never_set_over_http() {
        let jar = CookieJar::new(None);
        set(&jar, "http://files.example/", &["plain=1", "s=2; Secure"]);
        assert_eq!(jar.len(), 1, "a Secure cookie from plain HTTP is ignored");
        set(&jar, "https://files.example/", &["s=3; Secure"]);
        assert_eq!(jar.header_for(&uri("http://files.example/")).as_deref(), Some("plain=1"));
        assert_eq!(jar.header_for(&uri("https://files.example/")).as_deref(), Some("plain=1; s=3"));
    }

    #[test]
    fn prefixes_expiry_and_replacement_follow_the_rfc() {
        let jar = CookieJar::new(None);
        set(&jar, "https://files.example/a/b", &[
            "__Host-ok=1; Secure; Path=/",
            "__Host-bad=2; Secure; Path=/; Domain=files.example",
            "__Host-nopath=3; Secure",
            "__Secure-ok=4; Secure",
            "__Secure-bad=5",
            "gone=6; Max-Age=0",
            "old=7; Expires=Wed, 21 Oct 2015 07:28:00 GMT",
            "agewins=8; Max-Age=3600; Expires=Wed, 21 Oct 2015 07:28:00 GMT",
        ]);
        let mut got: Vec<String> = jar.header_for(&uri("https://files.example/a/c")).unwrap().split("; ").map(str::to_string).collect();
        got.sort();
        assert_eq!(got, ["__Host-ok=1", "__Secure-ok=4", "agewins=8"]);
        // A later value replaces; Max-Age=0 deletes.
        set(&jar, "https://files.example/a/b", &["agewins=9; Max-Age=60"]);
        assert!(jar.header_for(&uri("https://files.example/a/")).unwrap().contains("agewins=9"));
        set(&jar, "https://files.example/a/b", &["agewins=x; Max-Age=0"]);
        assert!(!jar.header_for(&uri("https://files.example/a/")).unwrap().contains("agewins"));
    }

    #[test]
    fn partitioned_cookies_stay_in_their_partition() {
        let inside = CookieJar::new(Some("https://site.example".into()));
        set(&inside, "https://cdn.example/", &["p=1; Secure; Partitioned", "q=2; Partitioned"]);
        assert_eq!(inside.header_for(&uri("https://cdn.example/")).as_deref(), Some("p=1"), "Partitioned needs Secure");
        // A download with no known top-level site keeps none.
        let unknown = CookieJar::new(None);
        set(&unknown, "https://cdn.example/", &["p=1; Secure; Partitioned"]);
        assert!(unknown.is_empty());
    }

    #[test]
    fn bounded_and_never_shown() {
        let jar = CookieJar::new(None);
        let many: Vec<String> = (0..80).map(|i| format!("c{i}=v")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        set(&jar, "https://files.example/", &refs);
        assert_eq!(jar.len(), MAX_PER_DOMAIN);
        set(&jar, "https://files.example/", &[&format!("big={}", "x".repeat(MAX_SIZE))]);
        assert_eq!(jar.len(), MAX_PER_DOMAIN);
        assert!(!format!("{jar:?}").contains("c1"), "Debug shows no name or value");
    }
}
