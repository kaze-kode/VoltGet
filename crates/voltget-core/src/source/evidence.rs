// SPDX-License-Identifier: AGPL-3.0-only
//! Browser evidence: what the browser saw when it already succeeded, handed
//! to the resolver as a candidate to verify, never as an answer to trust.
//!
//! A standalone HTTP resolver cannot run a page's script, pass its human
//! check, submit its form or sign in. The browser does all of that for the
//! person using it, and its extension can observe the one request that came
//! of it (the download it started, the media it fetched). What it hands over
//! is the smallest context that request needs, and nothing else:
//!
//! * the URL, the method and how the request relates to the download
//!   ([`Relation`]), and the address the browser first asked before any
//!   redirect;
//! * the page that asked (its referrer), the cookie for the URL's own
//!   origin, and a short allow-list of request headers a server may require
//!   of the request's shape ([`ALLOWED_HEADERS`]); never an `Authorization`;
//! * what came back: its type and length;
//! * a bounded lifetime: at most [`MAX_LIFETIME`] from when it was observed,
//!   shorter when the URL itself says it expires sooner
//!   ([`super::classify::expires_at`]).
//!
//! **Memory only.** The type has no serialisation, is never written to the
//! job store, the resume state or a log, and its `Debug` shows no address,
//! cookie, referrer or header value. A signed temporary URL handed over
//! this way lives exactly as long as the value does.
//!
//! **Scoped.** The cookie and headers go to the URL's own origin only
//! ([`BrowserEvidence::context`]); the download's own credentials go nowhere
//! they did not already go. Evidence that has nothing to do with the
//! download (another site, asked from another site's page) is not used for
//! it ([`BrowserEvidence::in_scope`]).
//!
//! **Verified.** The universal resolver probes the URL through the network
//! that will use it before taking it: it must serve a file, not a page, of
//! the length the browser saw and the download expects; bytes already on
//! disk are compared with it ([`super::verify_source`]) before it may write.
//! Only a `GET` is ever repeated: a form's `POST` is the browser's to make
//! ([`super::ResolveError::PostOnly`]).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use http::Uri;

use super::page::site_of;
use crate::net::context::{Origin, RequestContext};

/// The longest browser evidence is used after it was observed.
pub const MAX_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// Request headers the browser may hand over with a request, lowercase: what
/// a server may require of a request's shape. Never a credential (the
/// cookie travels on its own, scoped).
pub const ALLOWED_HEADERS: &[&str] = &["accept", "accept-language", "origin", "x-requested-with"];
const MAX_URL: usize = 4096;
const MAX_COOKIE: usize = 8 * 1024;
const MAX_HEADER_VALUE: usize = 1024;
const MAX_TYPE: usize = 127;

/// How the browser asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceMethod {
    Get,
    /// A form's submission: never repeated by VoltGet.
    Post,
    /// Anything else (`PUT`, `PATCH`, …): never repeated either.
    Other,
}

impl EvidenceMethod {
    pub fn parse(method: &str) -> Self {
        match method.trim().to_ascii_uppercase().as_str() {
            "GET" => EvidenceMethod::Get,
            "POST" => EvidenceMethod::Post,
            _ => EvidenceMethod::Other,
        }
    }
}

/// What the observed request was to the download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// The browser's own download of the file: the response it was saving.
    Download,
    /// The final response of a navigation (an address opened in a tab).
    Navigation,
    /// A request a page made for itself: a fetch, a media element's source.
    Subresource,
    /// A streaming manifest (HLS, DASH) a page loaded: for the media
    /// resolver, which reads it; the universal resolver treats it as any
    /// other subresource.
    Manifest,
}

impl Relation {
    pub fn as_str(self) -> &'static str {
        match self {
            Relation::Download => "download",
            Relation::Navigation => "navigation",
            Relation::Subresource => "subresource",
            Relation::Manifest => "manifest",
        }
    }
}

/// Why something the browser handed over was not taken as evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// Not an `http`/`https` URL with a host.
    Address,
    /// A user name or password written into the URL.
    Login,
    /// Longer than any real one.
    TooLong,
    /// A value no header may carry (a line break, a control character).
    Malformed,
}

/// See the module documentation.
#[derive(Clone)]
pub struct BrowserEvidence {
    url: String,
    started_from: Option<String>,
    method: EvidenceMethod,
    relation: Relation,
    referrer: Option<String>,
    cookie: Option<String>,
    headers: Vec<(String, String)>,
    content_type: Option<String>,
    content_length: Option<u64>,
    good_until: Instant,
}

impl std::fmt::Debug for BrowserEvidence {
    /// No address, cookie, referrer or header value: the kind of request,
    /// what came back, and how long it is good for.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserEvidence")
            .field("method", &self.method)
            .field("relation", &self.relation)
            .field("cookie", &self.cookie.as_ref().map(|_| "<redacted>"))
            .field("headers", &self.headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>())
            .field("content_type", &self.content_type)
            .field("content_length", &self.content_length)
            .field("remaining_secs", &self.remaining().as_secs())
            .finish_non_exhaustive()
    }
}

impl BrowserEvidence {
    /// What the browser observed: `url`, asked with `method`, as `relation`,
    /// just now. Good for [`MAX_LIFETIME`], or until the URL says it expires
    /// if that is sooner.
    pub fn observed(url: &str, method: EvidenceMethod, relation: Relation) -> Result<Self, Rejected> {
        let url = checked_url(url)?;
        let now = Instant::now();
        let mut good_until = now + MAX_LIFETIME;
        if let Some(left) = super::classify::expires_in(&url, unix_now()) {
            good_until = good_until.min(now + Duration::from_secs(left));
        }
        Ok(Self { url, started_from: None, method, relation, referrer: None, cookie: None, headers: Vec::new(), content_type: None, content_length: None, good_until })
    }

    /// The address the browser asked first, before any redirect: the one a
    /// download is known and resumed by. An unusable one is dropped.
    pub fn started_from(mut self, address: Option<&str>) -> Self {
        self.started_from = address.and_then(|a| checked_url(a).ok());
        self
    }

    /// The page that made the request. An unusable one is dropped.
    pub fn referrer(mut self, page: Option<&str>) -> Self {
        self.referrer = page.and_then(|a| checked_url(a).ok());
        self
    }

    /// The `Cookie` the browser sent to the URL's origin, from the cookie
    /// store of the context the request was made in. Sent to that origin
    /// only.
    pub fn cookie(mut self, cookie: Option<&str>) -> Result<Self, Rejected> {
        self.cookie = match cookie.map(str::trim).filter(|c| !c.is_empty()) {
            None => None,
            Some(c) if c.len() > MAX_COOKIE => return Err(Rejected::TooLong),
            Some(c) if c.chars().any(|ch| ch.is_control()) => return Err(Rejected::Malformed),
            Some(c) => Some(c.to_string()),
        };
        Ok(self)
    }

    /// A request header the server may require. Only [`ALLOWED_HEADERS`] are
    /// kept; any other (an `Authorization`, a cookie written as a header,
    /// anything unknown) is dropped without a trace.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        let name = name.trim().to_ascii_lowercase();
        let ok = ALLOWED_HEADERS.contains(&name.as_str())
            && value.len() <= MAX_HEADER_VALUE
            && !value.chars().any(|c| c.is_control())
            && !self.headers.iter().any(|(k, _)| *k == name);
        if ok {
            self.headers.push((name, value.trim().to_string()));
        }
        self
    }

    /// What came back: its type (without parameters) and its length.
    pub fn response(mut self, content_type: Option<&str>, length: Option<u64>) -> Self {
        self.content_type = content_type
            .map(|t| t.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty() && t.len() <= MAX_TYPE && !t.chars().any(|c| c.is_control()));
        self.content_length = length.filter(|l| *l > 0);
        self
    }

    /// No longer than `within` from now: what the extension knows of the
    /// request's own lifetime.
    pub fn good_for(mut self, within: Duration) -> Self {
        self.good_until = self.good_until.min(Instant::now() + within);
        self
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn method(&self) -> EvidenceMethod {
        self.method
    }

    pub fn relation(&self) -> Relation {
        self.relation
    }

    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    /// Whether it may still be used.
    pub fn is_live(&self) -> bool {
        Instant::now() < self.good_until
    }

    /// How long it may still be used.
    pub fn remaining(&self) -> Duration {
        self.good_until.saturating_duration_since(Instant::now())
    }

    /// Whether this is evidence about the download known by `canonical`
    /// (whose page, if the browser came from one, is `origin_page`): the
    /// browser first asked the download's own address; or the URL, or the
    /// page that asked for it, is on the download's site or its page's.
    /// Anything else is another site's business and is not used.
    pub fn in_scope(&self, canonical: &str, origin_page: Option<&str>) -> bool {
        if self.url == canonical || self.started_from.as_deref() == Some(canonical) {
            return true;
        }
        let ours: Vec<String> = [Some(canonical), origin_page].into_iter().flatten().filter_map(site_of_url).collect();
        let theirs = [Some(self.url.as_str()), self.referrer.as_deref()];
        theirs.into_iter().flatten().filter_map(site_of_url).any(|s| ours.contains(&s))
    }

    /// The request context to ask the URL with: `base` (the download's
    /// own: its agent, its destination and redirect policies), with the
    /// browser's referrer, and the browser's cookie and headers for the
    /// URL's origin alone. When that origin is not the download's own, none
    /// of the download's credentials (cookie, `Authorization`, login, the
    /// Windows sign-in, its own per-origin headers) go with it.
    pub fn context(&self, base: &RequestContext) -> RequestContext {
        let mut ctx = base.clone();
        let target = Origin::parse(&self.url).ok();
        let same = target.as_ref().zip(base.credential_origin.as_ref()).is_some_and(|(t, o)| o.may_share_credentials_with(t));
        if !same {
            ctx.cookie = None;
            ctx.authorization = None;
            ctx.login = None;
            ctx.integrated = None;
            ctx.origin_headers.clear();
            ctx.auth = base.auth.detached();
            ctx.credential_origin = target;
        }
        if let Some(c) = &self.cookie {
            ctx.cookie = Some(c.clone());
        }
        if let Some(r) = &self.referrer {
            ctx.referer = Some(r.clone());
        }
        for (k, v) in &self.headers {
            ctx.origin_headers.retain(|(h, _)| !h.eq_ignore_ascii_case(k));
            ctx.origin_headers.push((k.clone(), v.clone()));
        }
        ctx
    }
}

/// An `http`/`https` URL with a host, no login, bounded, no fragment.
fn checked_url(url: &str) -> Result<String, Rejected> {
    let url = url.trim();
    if url.len() > MAX_URL {
        return Err(Rejected::TooLong);
    }
    let url = url.split('#').next().unwrap_or("");
    let uri: Uri = url.parse().map_err(|_| Rejected::Address)?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none_or(str::is_empty) {
        return Err(Rejected::Address);
    }
    if uri.authority().is_some_and(|a| a.as_str().contains('@')) {
        return Err(Rejected::Login);
    }
    Ok(url.to_string())
}

fn site_of_url(url: &str) -> Option<String> {
    url.parse::<Uri>().ok()?.host().map(site_of)
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(url: &str) -> BrowserEvidence {
        BrowserEvidence::observed(url, EvidenceMethod::Get, Relation::Download).unwrap()
    }

    #[test]
    fn only_a_plain_web_address_is_evidence() {
        for bad in ["file:///C:/Windows/win.ini", "javascript:alert(1)", "data:text/plain,x", "blob:https://a.example/1", "ftp://a.example/f", "https://", "not a url"] {
            assert_eq!(BrowserEvidence::observed(bad, EvidenceMethod::Get, Relation::Download).unwrap_err(), Rejected::Address, "{bad}");
        }
        assert_eq!(BrowserEvidence::observed("https://user:pw@a.example/f", EvidenceMethod::Get, Relation::Download).unwrap_err(), Rejected::Login);
        let long = format!("https://a.example/{}", "a".repeat(MAX_URL));
        assert_eq!(BrowserEvidence::observed(&long, EvidenceMethod::Get, Relation::Download).unwrap_err(), Rejected::TooLong);
        assert_eq!(ev("https://a.example/f.zip#part").url(), "https://a.example/f.zip");
    }

    #[test]
    fn its_lifetime_is_bounded_and_the_url_can_shorten_it() {
        let e = ev("https://cdn.example/f.zip");
        assert!(e.is_live() && e.remaining() <= MAX_LIFETIME && e.remaining() > MAX_LIFETIME - Duration::from_secs(5));
        // A link that says it expired an hour ago is not evidence of anything.
        let past = unix_now() - 3600;
        let gone = ev(&format!("https://cdn.example/f.zip?Expires={past}&Signature=x"));
        assert!(!gone.is_live(), "{gone:?}");
        // One that expires in a minute is good for a minute.
        let soon = ev(&format!("https://cdn.example/f.zip?Expires={}&Signature=x", unix_now() + 60));
        assert!(soon.is_live() && soon.remaining() <= Duration::from_secs(60));
        assert!(!ev("https://cdn.example/f.zip").good_for(Duration::ZERO).is_live());
    }

    #[test]
    fn its_debug_shows_no_address_cookie_or_header_value() {
        let e = ev("https://cdn.example/SECRET-PATH/f.zip?Signature=SIGNED-SECRET")
            .referrer(Some("https://share.example/s/REFERRER-SECRET"))
            .cookie(Some("sid=COOKIE-SECRET"))
            .unwrap()
            .header("Origin", "https://ORIGIN-SECRET.example")
            .response(Some("application/zip; charset=binary"), Some(42));
        let shown = format!("{e:?}");
        for secret in ["SECRET-PATH", "SIGNED-SECRET", "REFERRER-SECRET", "COOKIE-SECRET", "ORIGIN-SECRET", "cdn.example"] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
        assert!(shown.contains("application/zip") && shown.contains("42") && shown.contains("origin"), "{shown}");
    }

    #[test]
    fn only_allowed_headers_are_kept_and_never_a_credential() {
        let e = ev("https://cdn.example/f.zip")
            .header("Authorization", "Bearer x")
            .header("Cookie", "a=b")
            .header("X-Api-Key", "k")
            .header("Accept", "application/octet-stream")
            .header("accept", "text/html")
            .header("Origin", "https://share.example\r\nX-Injected: 1");
        assert_eq!(e.headers, vec![("accept".to_string(), "application/octet-stream".to_string())]);
        assert_eq!(ev("https://a.example/f").cookie(Some("a=b\r\nX: y")).unwrap_err(), Rejected::Malformed);
        assert_eq!(ev("https://a.example/f").cookie(Some("a".repeat(MAX_COOKIE + 1).as_str())).unwrap_err(), Rejected::TooLong);
    }

    #[test]
    fn evidence_is_used_only_for_its_own_download() {
        let canonical = "https://share.example/s/Ab12cd34/report.zip";
        let page = Some("https://share.example/s/Ab12cd34");
        // The browser asked the download's own address, and was sent to a CDN.
        assert!(ev("https://cdn.elsewhere.example/t/1/report.zip").started_from(Some(canonical)).in_scope(canonical, None));
        // A link on the download's own site.
        assert!(ev("https://dl4.share.example/t/report.zip").in_scope(canonical, None));
        // A CDN link the download's page asked for.
        assert!(ev("https://cdn.elsewhere.example/t/1/report.zip").referrer(Some("https://www.share.example/s/Ab12cd34")).in_scope(canonical, page));
        // Another site's file, asked from another site's page: not this download's.
        assert!(!ev("https://cdn.elsewhere.example/t/1/report.zip").referrer(Some("https://news.other.example/")).in_scope(canonical, page));
        assert!(!ev("https://cdn.elsewhere.example/t/1/report.zip").in_scope(canonical, page));
    }

    #[test]
    fn its_cookie_goes_to_its_own_origin_and_the_downloads_go_nowhere_new() {
        let target: Uri = "https://cdn.elsewhere.example/t/1/report.zip".parse().unwrap();
        let other: Uri = "https://share.example/s/1".parse().unwrap();
        let base = RequestContext::for_url("https://share.example/s/1").unwrap().with_cookie("site=DOWNLOAD-COOKIE").with_authorization("Bearer DOWNLOAD-TOKEN");
        let e = ev(target.to_string().as_str()).cookie(Some("cdn=BROWSER-COOKIE")).unwrap().referrer(Some("https://share.example/s/1")).header("Origin", "https://share.example");
        let ctx = e.context(&base);
        let to_target = ctx.headers_for(&target).unwrap();
        assert_eq!(to_target.get("cookie").unwrap(), "cdn=BROWSER-COOKIE");
        assert!(to_target.get("authorization").is_none(), "the download's token never follows the browser's link elsewhere");
        assert_eq!(to_target.get("origin").unwrap(), "https://share.example");
        assert_eq!(to_target.get("referer").unwrap(), "https://share.example/s/1");
        let to_other = ctx.headers_for(&other).unwrap();
        assert!(to_other.get("cookie").is_none() && to_other.get("authorization").is_none() && to_other.get("origin").is_none(), "nothing of either goes to a third origin");
        // On the download's own origin, its own credentials stay, and the
        // browser's cookie (fresher) is the one sent.
        let same = ev("https://share.example/dl/1/report.zip").cookie(Some("site=BROWSER-COOKIE")).unwrap().context(&base);
        let h = same.headers_for(&"https://share.example/dl/1/report.zip".parse().unwrap()).unwrap();
        assert_eq!(h.get("cookie").unwrap(), "site=BROWSER-COOKIE");
        assert!(h.get("authorization").is_some());
    }

    #[test]
    fn a_method_is_read_as_the_browser_wrote_it() {
        assert_eq!(EvidenceMethod::parse("get"), EvidenceMethod::Get);
        assert_eq!(EvidenceMethod::parse("POST"), EvidenceMethod::Post);
        assert_eq!(EvidenceMethod::parse("PUT"), EvidenceMethod::Other);
    }
}
