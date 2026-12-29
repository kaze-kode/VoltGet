// SPDX-License-Identifier: AGPL-3.0-only
//! Request context: the headers a download needs, and where they may travel.
//!
//! Segmented downloading multiplies the number of requests, and every one of
//! them must carry the same credentials the original did — otherwise a ranged
//! request behind a login quietly fetches an HTML sign-in page and writes it
//! into the middle of the user's file.
//!
//! The mirror-image hazard is worse. The 2.0.0 engine reused its header map
//! unchanged across redirects, so a `Cookie` set for one host was replayed to
//! whatever host the redirect named. A test confirmed real session cookies
//! reaching a different origin. Credentials here are therefore *bound to an
//! origin* and dropped the moment the request crosses to another one.

use std::net::IpAddr;

use http::{HeaderMap, HeaderName, HeaderValue, Uri};

use crate::{Error, Result};

/// Whether a redirect may take a download from HTTPS to plain HTTP.
///
/// Browsers warn about or block downloads that end up on plain HTTP. When a
/// download came from the browser, VoltGet asks the user before starting a
/// plain-HTTP one; a server redirecting an HTTPS download to HTTP afterwards
/// would skip that question, so for those downloads the redirect is refused.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum InsecureRedirects {
    #[default]
    Follow,
    Refuse,
}

/// Whether a download may connect to addresses on this machine.
///
/// A URL the user typed may point anywhere, including a local service. A URL
/// that came from a web page (through the browser extension) must not: a page
/// could otherwise use VoltGet to send requests to services bound to loopback.
/// Checking the URL's host text is not enough — a public name can resolve to
/// 127.0.0.1, and a public URL can redirect to one — so the client enforces
/// this on the resolved address of every connection it opens, redirects
/// included.
///
/// Travels on each request as an `http` extension, so every request a download
/// makes carries it without threading it through each call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum LocalDestinations {
    #[default]
    Allow,
    /// Refuse loopback, unspecified and link-local addresses (including the
    /// 169.254.169.254 metadata address). Private LAN addresses stay allowed:
    /// a NAS or intranet link on a page is legitimate.
    Deny,
    /// Refuse what `Deny` refuses and private networks as well
    /// ([`is_private_address`]): a server the user named by a public address
    /// that resolves, or later re-resolves, into their LAN is not reached.
    /// For a cloud destination the user has not marked as their own server
    /// on their own network.
    DenyPrivate,
}

impl LocalDestinations {
    pub fn permits(self, ip: IpAddr) -> bool {
        match self {
            LocalDestinations::Allow => true,
            LocalDestinations::Deny => !is_local_address(ip),
            LocalDestinations::DenyPrivate => !is_local_address(ip) && !is_private_address(ip),
        }
    }
}

/// A private network's address: RFC 1918 (`10/8`, `172.16/12`,
/// `192.168/16`), shared address space (`100.64/10`, carrier-grade NAT),
/// benchmarking (`198.18/15`), unique-local (`fc00::/7`) and site-local
/// (`fec0::/10`) IPv6, and those carried in IPv4-mapped, NAT64 and 6to4
/// forms. Not this computer (that is [`is_local_address`]).
pub fn is_private_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private() || (o[0] == 100 && (o[1] & 0xc0) == 64) || (o[0] == 198 && (o[1] & 0xfe) == 18)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4() {
                return is_private_address(IpAddr::V4(v4));
            }
            let s = v6.segments();
            let embedded = match s {
                [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] | [0x2002, hi, lo, ..] => Some(std::net::Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo))),
                _ => None,
            };
            if embedded.is_some_and(|v4| is_private_address(IpAddr::V4(v4))) {
                return true;
            }
            (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfec0
        }
    }
}

/// Loopback, unspecified, link-local, `0.0.0.0/8`, and the IPv4-mapped
/// (`::ffff:a.b.c.d`), deprecated IPv4-compatible (`::a.b.c.d`), NAT64
/// (`64:ff9b::a.b.c.d`) and 6to4 (`2002:aabb:ccdd::`) forms of those. A
/// private network is not this computer in any form (site-local `fec0::/10`
/// as `fd00::/8`). `to_ipv4_mapped` alone let `::127.0.0.1` through (found by the MP3
/// Phase I lane in the browser's own check, which had the same gap).
pub fn is_local_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified() || v4.is_link_local() || v4.octets()[0] == 0,
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4() {
                return is_local_address(IpAddr::V4(v4));
            }
            // NAT64's well-known prefix (RFC 6052) carries an IPv4 address in
            // its last 32 bits, 6to4 (RFC 3056) in the 32 after `2002`.
            let embedded = match v6.segments() {
                [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] | [0x2002, hi, lo, ..] => Some(std::net::Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo))),
                _ => None,
            };
            if embedded.is_some_and(|v4| is_local_address(IpAddr::V4(v4))) {
                return true;
            }
            v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Scheme + host + port, used to decide whether credentials may travel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

impl Origin {
    pub fn from_uri(uri: &Uri) -> Result<Self> {
        let scheme = uri
            .scheme_str()
            .ok_or_else(|| Error::InvalidUrl(uri.to_string()))?
            .to_ascii_lowercase();
        let host = uri
            .host()
            .ok_or_else(|| Error::InvalidUrl(uri.to_string()))?
            .to_ascii_lowercase();
        let port = uri.port_u16().unwrap_or(match scheme.as_str() {
            "https" => 443,
            "http" => 80,
            "ftp" | "ftpes" => 21,
            "ftps" => 990,
            // Windows Media: MMS over HTTP on 80, the MMS TCP protocol on 1755.
            "mmsh" => 80,
            "mms" | "mmst" => 1755,
            other => return Err(Error::UnsupportedScheme(other.to_string())),
        });
        Ok(Self { scheme, host, port })
    }

    pub fn parse(url: &str) -> Result<Self> {
        let uri: Uri = url.parse().map_err(|_| Error::InvalidUrl(url.to_string()))?;
        Self::from_uri(&uri)
    }

    /// Whether credentials scoped to `self` may be sent to `other`.
    ///
    /// Same-origin only. Notably an https → http move is *not* allowed even for
    /// the same host: that is a downgrade, and replaying a session cookie over
    /// cleartext hands it to anyone on the path.
    pub fn may_share_credentials_with(&self, other: &Origin) -> bool {
        self == other
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}://{}:{}", self.scheme, self.host, self.port)
    }
}

/// Windows integrated authentication for one request: the identity that
/// answers if the origin challenges with `Negotiate` or `NTLM`. Put on a
/// request by [`RequestContext::request_builder`] only for the credential
/// origin; the client runs the handshake on the request's connection.
#[derive(Debug, Clone)]
pub struct ConnectionAuth {
    pub identity: crate::net::sspi::Identity,
}

/// Default UA. Presented honestly rather than impersonating a browser.
pub const DEFAULT_USER_AGENT: &str = concat!("VoltGet/", env!("CARGO_PKG_VERSION"));

/// Headers to apply to every request for one download.
///
/// `Debug` is written by hand: cookies and authorization values are redacted,
/// so a stray `{:?}` in a trace cannot leak a session.
#[derive(Clone, Default)]
pub struct RequestContext {
    pub user_agent: Option<String>,
    pub referer: Option<String>,
    /// `Cookie` value. Only sent to `credential_origin`.
    pub cookie: Option<String>,
    /// `Authorization` value. Only sent to `credential_origin`. A value the
    /// user configured for the site (a bearer token); it wins over `login`.
    pub authorization: Option<String>,
    /// A user name and password for `credential_origin`, answered to its
    /// Basic or Digest challenges and never sent before one.
    pub login: Option<crate::net::auth::Login>,
    /// Windows integrated authentication (`Negotiate`, `NTLM`) for
    /// `credential_origin`: whose credentials answer its challenges. Carried
    /// to the client on each request to that origin only
    /// ([`ConnectionAuth`]), and answered there, on one connection.
    pub integrated: Option<crate::net::sspi::Identity>,
    /// The challenges answered so far, shared by every request of the
    /// download.
    pub auth: crate::net::auth::AuthState,
    /// Origin the credentials above belong to.
    pub credential_origin: Option<Origin>,
    /// Additional headers, applied everywhere. Do not put secrets here.
    pub extra: Vec<(String, String)>,
    /// Headers the user set for this download, sent only to
    /// `credential_origin` — they may carry an API key.
    pub origin_headers: Vec<(String, String)>,
    /// Whether this download may reach addresses on this machine.
    pub local_destinations: LocalDestinations,
    /// Whether a redirect may downgrade this download from HTTPS to HTTP.
    pub insecure_redirects: InsecureRedirects,
    /// What the servers of this download set with `Set-Cookie` (ENG-039):
    /// memory only, shared by every request of the download (clones share
    /// it), sent by RFC 6265's rules. Separate from `cookie`, the browser's,
    /// which keeps its own rule.
    pub jar: crate::net::cookies::CookieJar,
}

impl std::fmt::Debug for RequestContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestContext")
            .field("user_agent", &self.user_agent)
            .field("referer", &self.referer.as_ref().map(|_| "<omitted>"))
            .field("cookie", &self.cookie.as_ref().map(|_| "<redacted>"))
            .field("authorization", &self.authorization.as_ref().map(|_| "<redacted>"))
            .field("login", &self.login.as_ref().map(|_| "<redacted>"))
            .field("integrated", &self.integrated)
            .field("credential_origin", &self.credential_origin)
            .field("extra", &self.extra.iter().map(|(k, _)| k).collect::<Vec<_>>())
            .field("origin_headers", &self.origin_headers.iter().map(|(k, _)| k).collect::<Vec<_>>())
            .field("local_destinations", &self.local_destinations)
            .field("insecure_redirects", &self.insecure_redirects)
            .field("jar", &self.jar)
            .finish()
    }
}

/// One `Cookie` header from the browser's cookies and the jar's: every
/// name once, the jar's value where both have it.
fn combine_cookies(handed: Option<&str>, jar: Option<&str>) -> Option<String> {
    let pairs = |s: &str| s.split(';').map(str::trim).filter(|p| !p.is_empty()).map(str::to_string).collect::<Vec<_>>();
    let name = |p: &str| p.split('=').next().unwrap_or("").trim().to_string();
    let from_jar = jar.map(pairs).unwrap_or_default();
    let mut out: Vec<String> = handed.map(pairs).unwrap_or_default().into_iter().filter(|p| !from_jar.iter().any(|j| name(j) == name(p))).collect();
    out.extend(from_jar);
    (!out.is_empty()).then(|| out.join("; "))
}

impl RequestContext {
    /// Context with credentials scoped to the origin of `url`.
    pub fn for_url(url: &str) -> Result<Self> {
        Ok(Self {
            credential_origin: Some(Origin::parse(url)?),
            ..Default::default()
        })
    }

    /// Whether a request made with `other` is the one a request made with
    /// this would be: the same headers, credentials and policies (ENG-019).
    /// What the servers set and the challenges answered so far (the jar,
    /// the login state) are a download's history, not its request, and are
    /// not compared.
    pub fn same_request_as(&self, other: &RequestContext) -> bool {
        let login = |l: &Option<crate::net::auth::Login>| l.as_ref().map(|l| (l.username.clone(), l.password.clone()));
        self.user_agent == other.user_agent
            && self.referer == other.referer
            && self.cookie == other.cookie
            && self.authorization == other.authorization
            && login(&self.login) == login(&other.login)
            && self.integrated.is_some() == other.integrated.is_some()
            && self.credential_origin == other.credential_origin
            && self.extra == other.extra
            && self.origin_headers == other.origin_headers
            && self.local_destinations == other.local_destinations
            && self.insecure_redirects == other.insecure_redirects
    }

    pub fn with_cookie(mut self, cookie: impl Into<String>) -> Self {
        self.cookie = Some(cookie.into());
        self
    }

    pub fn with_authorization(mut self, auth: impl Into<String>) -> Self {
        self.authorization = Some(auth.into());
        self
    }

    /// Build the header map for a request to `target`.
    ///
    /// Credentials are included only when `target` is the origin they were
    /// scoped to. Everything else travels.
    pub fn headers_for(&self, target: &Uri) -> Result<HeaderMap> {
        self.headers_for_method("GET", target)
    }

    /// [`Self::headers_for`] a request of `method`: a Digest answer covers
    /// the method it is sent with (RFC 7616 A2), so a POST is never answered
    /// as a GET (ENG-042).
    pub fn headers_for_method(&self, method: &str, target: &Uri) -> Result<HeaderMap> {
        let target_origin = Origin::from_uri(target)?;
        let mut headers = HeaderMap::new();

        let ua = self.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT);
        headers.insert(
            http::header::USER_AGENT,
            HeaderValue::from_str(ua).map_err(|e| Error::Http(e.to_string()))?,
        );
        headers.insert(
            http::header::ACCEPT,
            HeaderValue::from_static("*/*"),
        );
        // Range assembly needs the identity representation: a gzip-encoded
        // response would make byte offsets meaningless.
        headers.insert(
            http::header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );

        if let Some(r) = &self.referer {
            if let Ok(v) = HeaderValue::from_str(r) {
                headers.insert(http::header::REFERER, v);
            }
        }

        let creds_allowed = self
            .credential_origin
            .as_ref()
            .map(|o| o.may_share_credentials_with(&target_origin))
            .unwrap_or(false);

        // The browser's cookies to their own origin only; what the servers of
        // this download set, wherever its own rules allow (ENG-039). A name
        // in both: the server's later value.
        let handed = self.cookie.as_deref().filter(|_| creds_allowed);
        if let Some(c) = combine_cookies(handed, self.jar.header_for(target).as_deref()) {
            let mut v = HeaderValue::from_str(&c).map_err(|e| Error::Http(e.to_string()))?;
            // A session cookie is a credential: out of debug output and
            // logs, as `Authorization` is.
            v.set_sensitive(true);
            headers.insert(http::header::COOKIE, v);
        }
        if creds_allowed {
            if let Some(a) = &self.authorization {
                let mut v =
                    HeaderValue::from_str(a).map_err(|e| Error::Http(e.to_string()))?;
                // Keep the value out of debug output and logs.
                v.set_sensitive(true);
                headers.insert(http::header::AUTHORIZATION, v);
            } else if let Some(login) = &self.login {
                let path = target.path_and_query().map(|p| p.as_str()).unwrap_or("/");
                if let Some(a) = self.auth.authorization(login, method, path) {
                    let mut v = HeaderValue::from_str(&a).map_err(|e| Error::Http(e.to_string()))?;
                    v.set_sensitive(true);
                    headers.insert(http::header::AUTHORIZATION, v);
                }
            }
            for (k, v) in &self.origin_headers {
                if let (Ok(name), Ok(mut value)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                    value.set_sensitive(true);
                    headers.insert(name, value);
                }
            }
        } else if self.cookie.is_some() || self.authorization.is_some() || self.login.is_some() || !self.origin_headers.is_empty() {
            tracing::debug!(
                target_origin = %target_origin,
                credential_origin = ?self.credential_origin.as_ref().map(|o| o.to_string()),
                "withholding credentials from a different origin"
            );
        }

        for (k, v) in &self.extra {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(name, value);
            }
        }
        Ok(headers)
    }

    /// A GET request builder for `target` with this context's headers and
    /// destination policy, and the Windows identity that may answer its
    /// integrated challenges when `target` is the credential origin.
    pub fn request_builder(&self, target: &Uri) -> Result<http::request::Builder> {
        self.request_builder_for(http::Method::GET, target)
    }

    /// [`Self::request_builder`] for a request of `method` (ENG-042): set the
    /// method here, not on the builder afterwards, so the sign-in answers it.
    pub fn request_builder_for(&self, method: http::Method, target: &Uri) -> Result<http::request::Builder> {
        let headers = self.headers_for_method(method.as_str(), target)?;
        let mut builder = http::Request::builder()
            .method(method)
            .uri(target.clone())
            .extension(self.local_destinations);
        if let Some(identity) = self.integrated.clone().filter(|_| self.authorization.is_none()) {
            let ours = Origin::from_uri(target)
                .ok()
                .zip(self.credential_origin.as_ref())
                .is_some_and(|(t, o)| o.may_share_credentials_with(&t));
            if ours {
                builder = builder.extension(ConnectionAuth { identity });
            }
        }
        for (k, v) in headers.iter() {
            builder = builder.header(k, v);
        }
        Ok(builder)
    }

    /// Whether this context has anything secret in it.
    pub fn has_credentials(&self) -> bool {
        self.cookie.is_some() || self.authorization.is_some() || self.login.is_some() || self.integrated.is_some()
    }

    /// This context with login state of its own (see
    /// [`AuthState::detached`](crate::net::auth::AuthState::detached)).
    /// Keep what a response from `from` set with `Set-Cookie` (ENG-039).
    pub fn take_cookies(&self, from: &Uri, headers: &http::HeaderMap) {
        self.jar.store(from, headers.get_all(http::header::SET_COOKIE).iter());
    }

    pub fn with_own_auth(&self) -> Self {
        let mut c = self.clone();
        c.auth = self.auth.detached();
        c
    }

    /// A `401` from `target`: whether this download has a login for it that
    /// it has not yet offered in answer to this challenge, in which case the
    /// request is sent again. Only the credential origin is ever answered.
    pub fn answer_challenge(&self, target: &Uri, response: &http::HeaderMap) -> bool {
        if self.login.is_none() || self.authorization.is_some() {
            return false;
        }
        let ours = Origin::from_uri(target)
            .ok()
            .zip(self.credential_origin.as_ref())
            .is_some_and(|(t, o)| o.may_share_credentials_with(&t));
        if !ours {
            return false;
        }
        let values = response.get_all(http::header::WWW_AUTHENTICATE).iter().filter_map(|v| v.to_str().ok());
        self.auth.on_challenge(values) == crate::net::auth::ChallengeOutcome::Retry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_addresses_are_recognised_in_every_form() {
        for local in [
            "127.0.0.1",
            "127.8.9.10",
            "0.0.0.0",
            "0.1.2.3",
            "169.254.169.254",
            "::1",
            "::",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            // The deprecated IPv4-compatible form.
            "::127.0.0.1",
            "::169.254.169.254",
            // NAT64 (RFC 6052) and 6to4 (RFC 3056) carrying them (O3-6).
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::1",
            "2002:a9fe:a9fe::1",
            "2002::",
        ] {
            let ip: IpAddr = local.parse().unwrap();
            assert!(is_local_address(ip), "{local} is local");
            assert!(!LocalDestinations::Deny.permits(ip), "{local} must be refused");
            assert!(LocalDestinations::Allow.permits(ip));
        }
        // A private network is not this computer, in any form: site-local
        // `fec0::/10` stays allowed as `fd00::/8` and `10/8` are (O3-6).
        for remote in ["192.168.0.10", "10.1.2.3", "172.16.0.1", "93.184.216.34", "2606:4700::1111", "fd00::1", "fec0::1", "::ffff:192.168.1.1", "::192.168.1.1", "64:ff9b::5db8:d822", "2002:5db8:d822::1", "2002:c0a8:1::1"] {
            let ip: IpAddr = remote.parse().unwrap();
            assert!(!is_local_address(ip), "{remote} is not local");
            assert!(LocalDestinations::Deny.permits(ip));
        }
    }

    #[test]
    fn deny_private_refuses_this_computer_and_private_networks_in_every_form() {
        for private in ["10.1.2.3", "172.16.0.1", "172.31.255.255", "192.168.1.10", "100.64.0.1", "100.127.255.254", "198.18.0.1", "fd00::1", "fc00::1", "fec0::1", "::ffff:192.168.1.1", "::192.168.1.1", "64:ff9b::c0a8:101", "2002:c0a8:101::1"] {
            let ip: IpAddr = private.parse().unwrap();
            assert!(is_private_address(ip), "{private} is private");
            assert!(!LocalDestinations::DenyPrivate.permits(ip), "{private} refused");
            assert!(LocalDestinations::Deny.permits(ip), "{private}: Deny keeps the LAN");
        }
        for local in ["127.0.0.1", "::1", "169.254.169.254", "0.0.0.0"] {
            assert!(!LocalDestinations::DenyPrivate.permits(local.parse().unwrap()), "{local} refused");
        }
        for public in ["93.184.216.34", "172.32.0.1", "100.128.0.1", "198.20.0.1", "2606:4700::1111", "64:ff9b::5db8:d822"] {
            let ip: IpAddr = public.parse().unwrap();
            assert!(!is_private_address(ip), "{public} is public");
            assert!(LocalDestinations::DenyPrivate.permits(ip), "{public} allowed");
        }
    }

    fn ctx() -> RequestContext {
        RequestContext::for_url("https://secure.example/file.bin")
            .unwrap()
            .with_cookie("session=supersecret")
            .with_authorization("Bearer tok123")
    }

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    #[test]
    fn debug_output_redacts_credentials() {
        let ctx = RequestContext::for_url("https://example.com/x")
            .unwrap()
            .with_cookie("session=supersecret");
        let mut ctx = ctx;
        ctx.authorization = Some("Bearer tok-abc".into());
        let dbg = format!("{ctx:?}");
        assert!(!dbg.contains("supersecret") && !dbg.contains("tok-abc"), "{dbg}");
    }

    #[test]
    fn credentials_are_sent_to_their_own_origin() {
        let h = ctx().headers_for(&uri("https://secure.example/other")).unwrap();
        assert_eq!(h.get("cookie").unwrap(), "session=supersecret");
        assert_eq!(h.get("authorization").unwrap(), "Bearer tok123");
    }

    #[test]
    fn credentials_never_follow_a_redirect_to_another_host() {
        // The 2.0.0 defect, reproduced as a guard: a redirect to a different
        // host must not carry the session cookie.
        let h = ctx().headers_for(&uri("https://cdn.evil.example/file")).unwrap();
        assert!(h.get("cookie").is_none(), "cookie leaked cross-origin");
        assert!(h.get("authorization").is_none(), "auth leaked cross-origin");
        // Non-secret headers still travel.
        assert!(h.get("user-agent").is_some());
    }

    #[test]
    fn credentials_are_dropped_on_a_scheme_downgrade() {
        // Same host, https -> http. Replaying a session cookie in cleartext
        // hands it to anyone on the path.
        let h = ctx().headers_for(&uri("http://secure.example/file.bin")).unwrap();
        assert!(h.get("cookie").is_none(), "cookie survived an https->http downgrade");
    }

    #[test]
    fn credentials_are_dropped_on_a_port_change() {
        let h = ctx().headers_for(&uri("https://secure.example:8443/file.bin")).unwrap();
        assert!(h.get("cookie").is_none());
    }

    #[test]
    fn subdomains_are_a_different_origin() {
        let h = ctx().headers_for(&uri("https://sub.secure.example/f")).unwrap();
        assert!(h.get("cookie").is_none());
    }

    #[test]
    fn authorization_is_marked_sensitive_so_it_stays_out_of_logs() {
        let h = ctx().headers_for(&uri("https://secure.example/x")).unwrap();
        assert!(
            h.get("authorization").unwrap().is_sensitive(),
            "auth header must be redacted in debug output"
        );
        // A session cookie is a credential as much as a token is (O3-8).
        assert!(h.get("cookie").unwrap().is_sensitive(), "cookie header must be redacted in debug output");
        assert!(!format!("{h:?}").contains("supersecret"), "{h:?}");
    }

    #[test]
    fn identity_encoding_is_requested_so_offsets_stay_meaningful() {
        // A gzip-encoded response would make byte ranges refer to compressed
        // bytes, and assembling them at file offsets would be nonsense.
        let h = ctx().headers_for(&uri("https://secure.example/x")).unwrap();
        assert_eq!(h.get("accept-encoding").unwrap(), "identity");
    }

    #[test]
    fn origin_equality_covers_scheme_host_and_port() {
        let a = Origin::parse("https://example.com/x").unwrap();
        let b = Origin::parse("https://example.com:443/y").unwrap();
        assert_eq!(a, b, "default port must normalise");
        assert!(a.may_share_credentials_with(&b));

        let c = Origin::parse("http://example.com/x").unwrap();
        assert!(!a.may_share_credentials_with(&c));
    }

    #[test]
    fn host_case_is_normalised() {
        let a = Origin::parse("https://Example.COM/x").unwrap();
        let b = Origin::parse("https://example.com/x").unwrap();
        assert!(a.may_share_credentials_with(&b));
    }

    #[test]
    fn a_context_without_credentials_reports_so() {
        let plain = RequestContext::for_url("https://example.com/f").unwrap();
        assert!(!plain.has_credentials());
        assert!(ctx().has_credentials());
    }
}
