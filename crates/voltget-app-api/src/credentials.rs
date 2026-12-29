// SPDX-License-Identifier: AGPL-3.0-only
//! Logins for sites that ask for one, and the rest of a download's request
//! context the user can set: a configured `Authorization` value, a
//! User-Agent, a few custom headers.
//!
//! **Where secrets live.** A site login's password, and a download's own
//! login, `Authorization` value and custom headers, are sealed with the
//! Windows data-protection API (`secret::seal`) before the job store is
//! written, exactly as a cookie is; the store never holds them in plain
//! text, and `Debug` never prints them. A download from a private browser
//! window keeps none of them past the process.
//!
//! **Where they go.** Only to the origin they belong to — the download's
//! own for its per-download values, the one the login was saved for — and a
//! login only in answer to that origin's Basic or Digest challenge. A
//! redirect to another host gets none of them (`RequestContext`).

use serde::{Deserialize, Serialize};
use voltget_core::net::auth::Login;
use voltget_core::net::Origin;

use crate::dto::{CreateDownloadRequest, SiteLoginSummary};
use crate::{secret, ApiResult, CoreApiError, CoreEvent, CoreState};

/// A saved login, as the job store keeps it: the password sealed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteLogin {
    /// `scheme://host[:port]`, lower case.
    pub origin: String,
    pub username: String,
    /// The password, sealed (hex).
    pub sealed_password: String,
}

/// `scheme://host[:port]` for a URL, or an error the user can read.
pub fn origin_of(url: &str) -> ApiResult<String> {
    let o = Origin::parse(url.trim())
        .map_err(|_| CoreApiError::InvalidRequest("that is not a web address VoltGet can use".into()))?;
    let default = matches!((o.scheme.as_str(), o.port), ("https", 443) | ("http", 80) | ("ftp", 21) | ("ftps", 990));
    let host = o.host.to_ascii_lowercase();
    Ok(if default { format!("{}://{host}", o.scheme) } else { format!("{}://{host}:{}", o.scheme, o.port) })
}

/// Headers the engine sets itself, or that would change what is downloaded
/// or where it goes. A custom header may not be one of these.
const RESERVED_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "upgrade",
    "te",
    "trailer",
    "expect",
    "range",
    "if-range",
    "accept-encoding",
    "cookie",
    "authorization",
    "proxy-authorization",
    "proxy-connection",
];

/// Most custom headers one download may carry.
pub const MAX_HEADERS: usize = 32;
/// Longest value of any header, the User-Agent, or the `Authorization` value.
pub const MAX_VALUE: usize = 8 * 1024;

fn clean_value(what: &str, v: &str) -> ApiResult<()> {
    if v.len() > MAX_VALUE {
        return Err(CoreApiError::InvalidRequest(format!("{what} is too long")));
    }
    if v.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
        return Err(CoreApiError::InvalidRequest(format!("{what} may not contain line breaks")));
    }
    Ok(())
}

/// Refuse a request context the engine could not send as asked, or that
/// would override what the engine must control.
pub fn validate(req: &CreateDownloadRequest) -> ApiResult<()> {
    if let Some(ua) = &req.user_agent {
        clean_value("the user agent", ua)?;
    }
    if let Some(a) = &req.authorization {
        clean_value("the Authorization value", a)?;
    }
    if let Some(l) = &req.login {
        if l.username.is_empty() || l.username.contains(':') {
            return Err(CoreApiError::InvalidRequest("a user name is needed, without a colon".into()));
        }
        clean_value("the user name", &l.username)?;
        clean_value("the password", &l.password)?;
    }
    if req.headers.len() > MAX_HEADERS {
        return Err(CoreApiError::InvalidRequest(format!("at most {MAX_HEADERS} custom headers")));
    }
    for (name, value) in &req.headers {
        let lower = name.to_ascii_lowercase();
        let token = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
        if !token {
            return Err(CoreApiError::InvalidRequest(format!("\"{name}\" is not a header name")));
        }
        if RESERVED_HEADERS.contains(&lower.as_str()) || lower.starts_with("proxy-") || lower.starts_with("sec-") {
            return Err(CoreApiError::InvalidRequest(format!("{name} is set by VoltGet and cannot be replaced")));
        }
        clean_value(name, value)?;
    }
    Ok(())
}

/// Move a `user:password@` in an HTTP or FTP URL into the request's login,
/// leaving the URL without it. A login already set on the request wins; the
/// URL's is dropped either way. Nothing else (a magnet link) is touched.
pub fn lift_userinfo(req: &mut CreateDownloadRequest) -> ApiResult<()> {
    let url = req.url.trim();
    let Some((scheme, rest)) = url.split_once("://") else { return Ok(()) };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https" | "ftp" | "ftps" | "ftpes") {
        return Ok(());
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else { return Ok(()) };
    let userinfo = &authority[..at];
    let (user, pass) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let decode = |s: &str| urlencoding::decode(s).map(|c| c.into_owned()).map_err(|_| CoreApiError::InvalidRequest("a malformed login in the address".into()));
    let (user, pass) = (decode(user)?, decode(pass)?);
    let stripped = format!("{scheme}://{}{}", &authority[at + 1..], &rest[authority_end..]);
    if req.login.is_none() && !user.is_empty() {
        req.login = Some(crate::dto::LoginRequest { username: user, password: pass });
    }
    req.url = stripped;
    Ok(())
}

/// The secrets of one download's request, sealed together for the store.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Secrets {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<crate::dto::LoginRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    /// Each mirror's own login, by source id (`sources`): written into its
    /// address when it was added, and kept out of the source list.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub mirrors: std::collections::BTreeMap<u32, crate::dto::LoginRequest>,
}

impl Secrets {
    /// Take them out of a request that is about to be written down.
    pub fn take(req: &mut CreateDownloadRequest) -> Option<Self> {
        let s = Secrets {
            login: req.login.take(),
            authorization: req.authorization.take(),
            headers: std::mem::take(&mut req.headers),
            mirrors: Default::default(),
        };
        (s.login.is_some() || s.authorization.is_some() || !s.headers.is_empty()).then_some(s)
    }

    /// Put them back into a request that has been read.
    pub fn restore(self, req: &mut CreateDownloadRequest) {
        req.login = self.login;
        req.authorization = self.authorization;
        req.headers = self.headers;
    }

    pub fn seal(&self) -> Option<String> {
        let json = serde_json::to_vec(self).ok()?;
        secret::seal(secret::Purpose::JobLogin, &json).ok().map(hex::encode)
    }

    #[allow(dead_code)]
    pub fn open(sealed: &str) -> Option<Self> {
        Self::open_with(sealed, &secret::open).ok()
    }

    /// [`Self::open`] with the opener given (the store's own, or a test's),
    /// saying why not (L4): `Unsupported` when no key is available now (the
    /// keyring is locked or absent; the blob is kept), `InvalidData` when the
    /// blob does not open or is not one (dropped).
    pub(crate) fn open_with(sealed: &str, open: &dyn Fn(secret::Purpose, &[u8]) -> std::io::Result<Vec<u8>>) -> Result<Self, std::io::ErrorKind> {
        let blob = hex::decode(sealed).map_err(|_| std::io::ErrorKind::InvalidData)?;
        let bytes = open(secret::Purpose::JobLogin, &blob).map_err(|e| e.kind())?;
        serde_json::from_slice(&bytes).map_err(|_| std::io::ErrorKind::InvalidData)
    }
}

impl CoreState {
    /// The saved logins, without their passwords.
    pub async fn site_logins(&self) -> Vec<SiteLoginSummary> {
        let inner = self.inner.lock().await;
        inner.site_logins.iter().map(|l| SiteLoginSummary { origin: l.origin.clone(), username: l.username.clone() }).collect()
    }

    /// Save (or replace) the login for the site of `url`.
    pub async fn set_site_login(&self, url: &str, username: &str, password: &str) -> ApiResult<SiteLoginSummary> {
        let origin = origin_of(url)?;
        let probe = CreateDownloadRequest {
            login: Some(crate::dto::LoginRequest { username: username.to_string(), password: password.to_string() }),
            ..CreateDownloadRequest::new(url, "")
        };
        validate(&probe)?;
        let sealed = secret::seal(secret::Purpose::SiteLogin, password.as_bytes())
            .map(hex::encode)
            .map_err(|e| CoreApiError::Store(format!("the password could not be protected: {e}")))?;
        {
            let mut inner = self.inner.lock().await;
            inner.site_logins.retain(|l| l.origin != origin);
            inner.site_logins.push(SiteLogin { origin: origin.clone(), username: username.to_string(), sealed_password: sealed });
            inner.site_logins.sort_by(|a, b| a.origin.cmp(&b.origin));
        }
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        // Downloads from this site that were refused a login go again (not
        // one with a login of its own: that one, refused, would go again).
        self.wake_for_site_login(&origin).await;
        Ok(SiteLoginSummary { origin, username: username.to_string() })
    }

    /// Give one download a different login of its own, or none (the saved
    /// site login is then used), and let it go again if it was waiting for
    /// a login. Refused while it is transferring.
    pub async fn set_download_login(&self, id: crate::DownloadId, login: Option<crate::dto::LoginRequest>) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if job.state.is_active() {
                return Err(CoreApiError::InvalidTransition { action: "change the login of", state: job.state });
            }
            let probe = CreateDownloadRequest { login: login.clone(), ..job.request.clone() };
            validate(&probe)?;
            job.request.login = login;
            if job.state == crate::DownloadState::Queued && job.waiting == Some(crate::queues::WaitReason::Credentials) {
                job.waiting = None;
                job.wanted = true;
            }
        }
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        self.dispatch().await;
        Ok(())
    }

    /// Forget the login for a site.
    pub async fn remove_site_login(&self, origin: &str) -> ApiResult<()> {
        let origin = origin_of(origin)?;
        let removed = {
            let mut inner = self.inner.lock().await;
            let before = inner.site_logins.len();
            inner.site_logins.retain(|l| l.origin != origin);
            before != inner.site_logins.len()
        };
        if removed {
            self.persist().await?;
            self.emit(CoreEvent::ConfigurationChanged);
        }
        Ok(())
    }

    /// When the Windows logon of the user running VoltGet is offered.
    pub async fn windows_sign_in(&self) -> crate::dto::WindowsSignIn {
        self.inner.lock().await.settings.windows_sign_in.clone()
    }

    /// Change when the Windows logon is offered. Site names are checked and
    /// normalised; downloads waiting for a login go again.
    pub async fn set_windows_sign_in(&self, policy: crate::dto::WindowsSignIn) -> ApiResult<crate::dto::WindowsSignIn> {
        let policy = normalise_sign_in(policy)?;
        self.inner.lock().await.settings.windows_sign_in = policy.clone();
        self.persist().await?;
        self.emit(CoreEvent::ConfigurationChanged);
        self.wake_credential_waits(Some(crate::retry::ANY_ORIGIN), false).await;
        Ok(policy)
    }

    /// The saved login for the site of `url`, unsealed, if there is one.
    pub(crate) async fn site_login_for(&self, url: &str) -> Option<Login> {
        let origin = origin_of(url).ok()?;
        let inner = self.inner.lock().await;
        let l = inner.site_logins.iter().find(|l| l.origin == origin)?;
        let password = secret::open(secret::Purpose::SiteLogin, &hex::decode(&l.sealed_password).ok()?).ok()?;
        Some(Login { username: l.username.clone(), password: String::from_utf8(password).ok()? })
    }
}

/// Take a `user:password@` out of a mirror's address: the address without
/// it, and the login, if there was one. A malformed one is refused.
pub fn lift_mirror_userinfo(url: &str) -> ApiResult<(String, Option<crate::dto::LoginRequest>)> {
    let mut parsed = url::Url::parse(url.trim()).map_err(|_| CoreApiError::InvalidRequest("that is not an address".into()))?;
    if parsed.username().is_empty() && parsed.password().is_none() {
        return Ok((url.trim().to_string(), None));
    }
    let decode = |s: &str| urlencoding::decode(s).map(|c| c.into_owned()).map_err(|_| CoreApiError::InvalidRequest("a malformed login in the address".into()));
    let login = crate::dto::LoginRequest { username: decode(parsed.username())?, password: decode(parsed.password().unwrap_or(""))? };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    Ok((parsed.to_string(), Some(login)))
}

/// Most sites a Windows sign-in list may hold.
pub const MAX_SIGN_IN_SITES: usize = 64;

/// Check and normalise a Windows sign-in policy: host names only (letters,
/// digits, `-` and `.`, with an optional leading `*.`), lower case, no
/// duplicates.
pub fn normalise_sign_in(mut p: crate::dto::WindowsSignIn) -> ApiResult<crate::dto::WindowsSignIn> {
    let mut sites: Vec<String> = Vec::new();
    for raw in &p.sites {
        let s = raw.trim().trim_end_matches('.').to_ascii_lowercase();
        if s.is_empty() {
            continue;
        }
        let host = s.strip_prefix("*.").unwrap_or(&s);
        let ok = !host.is_empty()
            && host.len() <= 253
            && !host.starts_with('.')
            && !host.contains("..")
            && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
        if !ok {
            return Err(CoreApiError::InvalidRequest(format!("not a site name: {raw}")));
        }
        if !sites.contains(&s) {
            sites.push(s);
        }
    }
    if sites.len() > MAX_SIGN_IN_SITES {
        return Err(CoreApiError::InvalidRequest(format!("at most {MAX_SIGN_IN_SITES} sites")));
    }
    p.sites = sites;
    Ok(p)
}

/// Whether `host` is an intranet site as Windows' Local intranet zone has it
/// by default: a name without dots, `localhost`, or this computer's own
/// loopback address. A private or link-local address, or a `.local` name, is
/// not (SEC-03): anyone on the same network can answer for one, and Windows
/// puts it in the Internet zone. The user lists such a server under
/// `sites` to offer it the logon.
pub fn is_intranet(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    host == "localhost" || !host.contains('.')
}

/// Whether the policy offers the Windows logon to `host`.
pub fn signs_in_to(policy: &crate::dto::WindowsSignIn, host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (policy.intranet && is_intranet(&host))
        || policy.sites.iter().any(|s| match s.strip_prefix("*.") {
            Some(domain) => host == domain || host.ends_with(&format!(".{domain}")),
            None => host == *s,
        })
}

/// Whose credentials answer a Windows sign-in challenge from the site of
/// `url`: the login the user gave for it, else the Windows logon when the
/// policy offers it to that site, else nobody.
pub fn windows_identity(url: &str, login: Option<&Login>, policy: &crate::dto::WindowsSignIn) -> Option<voltget_core::net::sspi::Identity> {
    if let Some(l) = login {
        return Some(voltget_core::net::sspi::Identity::Explicit(l.clone()));
    }
    let host = url::Url::parse(url).ok()?.host_str()?.to_string();
    signs_in_to(policy, &host).then_some(voltget_core::net::sspi::Identity::CurrentUser)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::WindowsSignIn;

    #[test]
    fn the_windows_logon_goes_to_intranet_and_listed_sites_only() {
        let p = WindowsSignIn::default();
        for host in ["fileserver", "localhost", "127.0.0.1", "[::1]"] {
            assert!(signs_in_to(&p, host), "{host} is intranet");
        }
        // SEC-03: an address or `.local` name anyone on the network can
        // claim is not, unless listed.
        for host in ["files.example", "8.8.8.8", "evil.example.com", "2606:4700::1111", "nas.local", "10.1.2.3", "192.168.0.9", "172.20.0.1", "169.254.3.4", "[fe80::1]", "fd00::5"] {
            assert!(!signs_in_to(&p, host), "{host} is not intranet");
        }
        let listed = normalise_sign_in(WindowsSignIn { intranet: false, sites: vec![" *.Corp.Example ".into(), "portal.partner.example".into()] }).unwrap();
        assert!(signs_in_to(&listed, "corp.example") && signs_in_to(&listed, "sp.eu.corp.example"));
        assert!(signs_in_to(&listed, "portal.partner.example"));
        assert!(!signs_in_to(&listed, "evilcorp.example"), "a suffix is not a domain");
        assert!(!signs_in_to(&listed, "fileserver"), "intranet was turned off");
        let nas = normalise_sign_in(WindowsSignIn { intranet: true, sites: vec!["192.168.0.9".into()] }).unwrap();
        assert!(signs_in_to(&nas, "192.168.0.9"), "a listed LAN server is offered it");
    }

    #[test]
    fn a_given_login_is_used_before_the_windows_logon() {
        let p = WindowsSignIn::default();
        let login = Login { username: r"CORP\bob".into(), password: "x".into() };
        assert!(matches!(windows_identity("http://fileserver/a", Some(&login), &p), Some(voltget_core::net::sspi::Identity::Explicit(_))));
        assert!(matches!(windows_identity("http://fileserver/a", None, &p), Some(voltget_core::net::sspi::Identity::CurrentUser)));
        assert!(windows_identity("https://files.example/a", None, &p).is_none());
    }

    #[test]
    fn sign_in_sites_are_checked() {
        for bad in ["https://x.example", "x.example/path", "*x.example", "a..b", "x y", "*."] {
            assert!(normalise_sign_in(WindowsSignIn { intranet: true, sites: vec![bad.into()] }).is_err(), "{bad}");
        }
        let many = (0..65).map(|i| format!("h{i}.example")).collect();
        assert!(normalise_sign_in(WindowsSignIn { intranet: true, sites: many }).is_err());
        let p = normalise_sign_in(WindowsSignIn { intranet: true, sites: vec!["A.example".into(), "a.example.".into(), "".into()] }).unwrap();
        assert_eq!(p.sites, ["a.example"]);
    }

    fn req() -> CreateDownloadRequest {
        CreateDownloadRequest::new("https://files.example/a.bin", "")
    }

    #[test]
    fn custom_headers_cannot_replace_what_the_engine_controls() {
        for name in ["Range", "host", "Cookie", "Authorization", "Accept-Encoding", "Proxy-Authorization", "Sec-Fetch-Mode", "Connection"] {
            let mut r = req();
            r.headers = vec![(name.into(), "x".into())];
            assert!(validate(&r).is_err(), "{name}");
        }
        let mut r = req();
        r.headers = vec![("X-Api-Key".into(), "abc".into()), ("Accept-Language".into(), "fr".into())];
        assert!(validate(&r).is_ok());
        r.headers = vec![("X-Evil".into(), "a\r\nHost: other".into())];
        assert!(validate(&r).is_err(), "no header injection");
        r.headers = vec![("Bad Name".into(), "x".into())];
        assert!(validate(&r).is_err());
    }

    #[test]
    fn origins_are_normalised() {
        assert_eq!(origin_of("HTTPS://Files.Example/a/b?c").unwrap(), "https://files.example");
        assert_eq!(origin_of("http://nas.local:8080/x").unwrap(), "http://nas.local:8080");
        assert!(origin_of("not a url").is_err());
    }
}
