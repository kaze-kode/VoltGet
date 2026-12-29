// SPDX-License-Identifier: AGPL-3.0-only
//! Downloading through a proxy: HTTP (CONNECT), SOCKS5 and SOCKS4/4a.
//!
//! # How a connection is made
//!
//! The adapter's socket connects to the **proxy**, bound to that adapter's
//! source address like any other connection. Over it, VoltGet asks the proxy
//! for a tunnel to the origin — `CONNECT host:port` for an HTTP proxy, a
//! SOCKS5 `CONNECT` for SOCKS — and then speaks to the origin through the
//! tunnel exactly as it would directly: TLS for HTTPS (certificates checked
//! against the origin's name, end to end; the proxy sees only host and port),
//! plain HTTP otherwise. Plain-HTTP downloads also use CONNECT, so one code
//! path carries every request and the proxy never sees paths or headers.
//!
//! # DNS
//!
//! The **origin's name is never looked up on this computer**: it is sent to
//! the proxy, which resolves it. Only the proxy's own address is looked up
//! locally. A proxy used for privacy therefore does not leak the sites being
//! downloaded to the local resolver.
//!
//! The one exception is deliberate: a download that may not reach this
//! computer (one from a web page) through a proxy *running on this computer*
//! (entered as 127.0.0.1, `localhost`, or this PC's own LAN address or name)
//! has its origin looked up locally, so a public name pointing at 127.0.0.1
//! cannot use the local proxy to reach local services. That proxy is then
//! asked for the very addresses that lookup gave and the policy was judged
//! on, never for the name ([`tunnel_addresses`]): a name that answers a
//! public address to VoltGet and 127.0.0.1 to the proxy's own lookup a
//! moment later (DNS rebinding) is not resolved a second time (audit run 3,
//! F23). The origin's name still travels inside the tunnel — TLS SNI and the
//! certificate check, and the request's `Host` — so HTTPS is verified
//! against the name exactly as without a proxy. Literal local addresses and
//! `localhost` names are refused for such downloads whatever the proxy.
//!
//! # Credentials
//!
//! User name and password live only in [`Proxy`], whose `Debug` output
//! redacts them. They are sent only to the proxy, never to an origin, and no
//! error message includes them.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::net::context::{is_local_address, LocalDestinations};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyKind {
    Http,
    /// An HTTP proxy reached over TLS (an `https://` proxy, ENG-053): its
    /// certificate is checked as an origin's is, and `CONNECT` and any
    /// sign-in travel encrypted. The origin's own TLS runs inside the tunnel.
    Https,
    Socks5,
    /// SOCKS4, or SOCKS4a for a host name (which the proxy then resolves):
    /// IPv4 only, a user id but no password.
    Socks4,
}

/// Decides, host by host, whether a connection goes through a proxy and
/// which one. "Follow Windows" is one: a PAC script, or Windows' bypass
/// list, can answer differently for every address a download reaches — its
/// redirects and mirrors included (NET-D4).
pub trait ProxyRoute: Send + Sync {
    /// The proxy for a connection to `scheme://host:port`, or `None` to
    /// connect directly. May block (a PAC script may be fetched and run), so
    /// it is called off the async threads. An error fails the connection: it
    /// never means "direct".
    fn route(&self, scheme: &str, host: &str, port: u16) -> std::result::Result<Option<Arc<Proxy>>, String>;

    /// What decides this route's answers, when two routes built from the
    /// same settings answer alike (GUI-015): clients made with either may
    /// then be used for the other, so the Add dialog's probe's connection
    /// is kept for a download with "follow Windows". `None`: only this very
    /// route is the same.
    fn identity(&self) -> Option<String> {
        None
    }
}

/// A [`ProxyRoute`] as client options hold it: compared by identity.
#[derive(Clone)]
pub struct RouteRef(pub Arc<dyn ProxyRoute>);

impl PartialEq for RouteRef {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(&self.0), Arc::as_ptr(&other.0))
            || self.0.identity().is_some_and(|a| other.0.identity().is_some_and(|b| a == b))
    }
}

impl std::fmt::Debug for RouteRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProxyRoute")
    }
}

/// A proxy server and its credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct Proxy {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    credentials: Option<(String, String)>,
    /// Hosts reached directly rather than through this proxy, as the user
    /// listed them. See [`Proxy::bypasses`].
    bypass: Vec<String>,
    /// The user allowed this proxy to be answered with their Windows sign-in
    /// (NTLM, Negotiate) when it asks and no account is configured for it.
    /// Set only for a proxy the user configured and marked so
    /// ([`Proxy::with_windows_sign_in`]); never for one Windows or a PAC
    /// script names (ENG-052: no Windows credentials to a proxy the network
    /// chose).
    windows_sign_in: bool,
    /// Where to go when this proxy cannot be reached or cannot open the
    /// tunnel: the next entry of the PAC script's list (ENG-053). Only
    /// "follow Windows" builds one; a proxy the user entered has none, and
    /// nothing goes around it.
    fallback: Option<Fallback>,
    /// The user allowed plain-HTTP requests to go to this proxy as they are
    /// (absolute-form `GET`), when it refuses to tunnel to port 80 (ENG-053).
    /// The proxy then sees the address, path and headers of those requests;
    /// HTTPS is never sent this way.
    plain_http_forward: bool,
}

/// The next entry of a proxy list: another proxy, or `DIRECT` where the
/// script lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fallback {
    Proxy(Arc<Proxy>),
    Direct,
}

impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Proxy")
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("credentials", &self.credentials.as_ref().map(|_| "<redacted>"))
            .field("windows_sign_in", &self.windows_sign_in)
            .finish()
    }
}

impl Proxy {
    pub fn new(kind: ProxyKind, host: impl Into<String>, port: u16) -> Self {
        Self {
            kind,
            host: host.into(),
            port,
            credentials: None,
            bypass: Vec::new(),
            windows_sign_in: false,
            fallback: None,
            plain_http_forward: false,
        }
    }

    /// Let plain-HTTP requests go to this proxy as they are when it refuses
    /// a tunnel to port 80. See the field.
    pub fn with_plain_http_forward(mut self) -> Self {
        self.plain_http_forward = true;
        self
    }

    pub fn plain_http_forward(&self) -> bool {
        self.plain_http_forward
    }

    /// `Proxy-Authorization` for a request sent to this proxy as it is (no
    /// tunnel): what the proxy has asked for before (Digest), else Basic,
    /// with the configured account. `None` without one.
    pub fn forward_authorization(&self, method: &str, uri: &str) -> Option<String> {
        let (user, password) = self.credentials.as_ref()?;
        let login = crate::net::auth::Login { username: user.clone(), password: password.clone() };
        match wants().lock().unwrap().get(&proxy_key(self)).cloned() {
            // A proxy that asked for Digest or Windows sign-in is never sent
            // the password in clear (SEC-15).
            Some(Wants::Digest(state)) => state.authorization(&login, method, uri),
            Some(Wants::Windows) => None,
            // Plain forwarding is the user's opt-in for a proxy that takes
            // plain HTTP as it is; the request itself goes in clear.
            Some(Wants::Basic) | None => Some(format!("Basic {}", base64(format!("{user}:{password}").as_bytes()))),
        }
    }

    /// What to try when this proxy fails: the rest of a PAC list.
    pub fn with_fallback(mut self, next: Fallback) -> Self {
        self.fallback = Some(next);
        self
    }

    pub fn fallback(&self) -> Option<&Fallback> {
        self.fallback.as_ref()
    }

    /// Let this proxy be answered with the Windows sign-in of the user
    /// running VoltGet. Only for a proxy the user configured and trusts:
    /// see the field.
    pub fn with_windows_sign_in(mut self) -> Self {
        self.windows_sign_in = true;
        self
    }

    /// Hosts to reach directly: a name (`files.example`), a suffix
    /// (`.example.com` for it and every subdomain, `*.example.com` for
    /// subdomains only), a wildcard (`192.168.*`), an IP address or range
    /// (`10.0.0.0/8`), or `<local>` for names without a dot — the forms the
    /// Windows proxy settings use.
    pub fn with_bypass(mut self, list: Vec<String>) -> Self {
        self.bypass = list;
        self
    }

    /// Whether `host` is on the bypass list. Deliberate: the user listed it.
    /// Nothing else ever sends a connection around the proxy.
    pub fn bypasses(&self, host: &str) -> bool {
        let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
        self.bypass.iter().any(|rule| bypass_matches(rule, &host))
    }

    pub fn with_credentials(mut self, user: impl Into<String>, password: impl Into<String>) -> Self {
        self.credentials = Some((user.into(), password.into()));
        self
    }

    /// The proxy as a `socks5://` address, for the torrent engine; `Ok(None)`
    /// for any other kind.
    ///
    /// The engine reads the account from the address as it is written and
    /// does not decode it, so an account is passed only when every character
    /// can be written there plainly. One that cannot (`:`, `@`, `/`, a space
    /// and the like) is an error: torrents then do not start, rather than go
    /// around the proxy or offer it the wrong password.
    pub fn socks5_url(&self) -> std::result::Result<Option<String>, String> {
        if self.kind != ProxyKind::Socks5 {
            return Ok(None);
        }
        let plain = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,".contains(&b));
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        Ok(Some(match &self.credentials {
            Some((u, p)) if plain(u) && plain(p) => format!("socks5://{u}:{p}@{host}:{}", self.port),
            Some(_) => {
                return Err(concat!(
                    "the proxy's user name or password has characters the torrent engine cannot send ",
                    "(only letters, digits and - . _ ~ ! $ & ' ( ) * + , work); torrents will not start through it"
                )
                .into())
            }
            None => format!("socks5://{host}:{}", self.port),
        }))
    }

    /// Whether the proxy's own address is on this computer: a loopback or
    /// link-local address, or one of this computer's own on any network. A
    /// proxy that listens on every interface is often entered by the PC's
    /// LAN address or name; its 127.0.0.1 is this computer all the same.
    pub fn is_local(&self, resolved: &[IpAddr]) -> bool {
        self.host.eq_ignore_ascii_case("localhost") || resolved.iter().any(|ip| is_local_address(*ip) || is_own_address(*ip))
    }
}

/// Whether `ip` is assigned to this computer now. The system is asked by
/// binding a TCP socket to it, which nothing listens on and nothing is sent
/// from: only an address of this computer can be bound. Asked at each
/// connection, because a lease or a VPN changes the answer. Any refusal but
/// "not this computer's address" counts as local: the caller then checks the
/// origin's address instead of trusting the proxy's lookup.
fn is_own_address(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    let socket = match ip {
        IpAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
        IpAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
    };
    match socket.and_then(|s| s.bind(std::net::SocketAddr::new(ip, 0))) {
        Ok(()) => true,
        Err(e) => e.kind() != std::io::ErrorKind::AddrNotAvailable,
    }
}

/// Longest reply header accepted from a proxy.
const MAX_REPLY: usize = 16 * 1024;

/// Refuse origins a download may not reach, from their name alone. Used for
/// every proxied connection; see the module notes for the local-proxy case.
pub fn check_target(host: &str, policy: LocalDestinations) -> Result<()> {
    if policy == LocalDestinations::Allow {
        return Ok(());
    }
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let named_local = bare.eq_ignore_ascii_case("localhost") || bare.to_ascii_lowercase().ends_with(".localhost");
    let literal_local = bare.parse::<IpAddr>().is_ok_and(|ip| !policy.permits(ip));
    if named_local || literal_local {
        return Err(Error::BlockedDestination(host.to_string()));
    }
    Ok(())
}

/// What `proxy` (whose own addresses are `proxy_ips`) is asked to open a
/// tunnel to for `host:port` under `policy`: `None` for the name, which the
/// proxy resolves; `Some` for these addresses, in the order the resolver gave
/// them, and nothing else.
///
/// The name is handed over unless the download may not reach this computer
/// *and* the proxy runs on this computer. Then the name is resolved here, the
/// policy is judged on every address of the answer (one this computer's, and
/// the download is refused before the proxy hears of it), and the proxy is
/// asked for exactly those addresses: the address checked is the address
/// connected to (audit run 3, F23). A proxy elsewhere resolves the name
/// itself, as before: its own 127.0.0.1 is not this computer, and the
/// origin's name is not looked up here. See the module notes.
pub async fn tunnel_addresses(proxy: &Proxy, proxy_ips: &[IpAddr], host: &str, port: u16, policy: LocalDestinations) -> Result<Option<Vec<IpAddr>>> {
    tunnel_addresses_on(proxy, proxy_ips, host, port, policy, None).await
}

/// [`tunnel_addresses`], resolving as a connection over `iface` does.
pub(crate) async fn tunnel_addresses_on(
    proxy: &Proxy,
    proxy_ips: &[IpAddr],
    host: &str,
    port: u16,
    policy: LocalDestinations,
    iface: Option<&crate::interfaces::NetInterface>,
) -> Result<Option<Vec<IpAddr>>> {
    if policy == LocalDestinations::Allow || !proxy.is_local(proxy_ips) {
        return Ok(None);
    }
    let mut checked: Vec<IpAddr> = Vec::new();
    for a in crate::net::dns::resolve(host, port, iface).await? {
        if !checked.contains(&a.ip()) {
            checked.push(a.ip());
        }
    }
    if checked.is_empty() || checked.iter().any(|ip| !policy.permits(*ip)) {
        return Err(Error::BlockedDestination(host.to_string()));
    }
    Ok(Some(checked))
}

/// Ask `proxy`, over `stream` (already connected to it), for a tunnel to
/// `host:port`. On success the stream carries bytes to and from the origin.
pub async fn open_tunnel<S>(stream: &mut S, proxy: &Proxy, host: &str, port: u16, timeout: Duration) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let work = async {
        match proxy.kind {
            ProxyKind::Http | ProxyKind::Https => http_connect(stream, proxy, host, port).await,
            ProxyKind::Socks5 => socks5_connect(stream, proxy, host, port).await,
            ProxyKind::Socks4 => socks4_connect(stream, proxy, host, port).await,
        }
    };
    match tokio::time::timeout(timeout, work).await {
        Ok(r) => r,
        Err(_) => Err(Error::Proxy(format!("the proxy did not answer within {}s", timeout.as_secs()))),
    }
}

/// Rounds of `407` one tunnel answers before the proxy's refusal stands: a
/// three-leg NTLM handshake, a stale Digest nonce, and one more.
const MAX_AUTH_ROUNDS: usize = 4;

/// What a proxy asked to be answered with, kept for its later tunnels
/// (ENG-052): a proxy that wants Digest or Windows sign-in is not sent the
/// password in clear again, and one that closes the connection after its
/// `407` is answered at once on the next.
#[derive(Clone)]
enum Wants {
    Basic,
    Digest(crate::net::auth::AuthState),
    Windows,
}

type ProxyKey = (String, u16, String);

fn wants() -> &'static std::sync::Mutex<std::collections::HashMap<ProxyKey, Wants>> {
    static W: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<ProxyKey, Wants>>> = std::sync::OnceLock::new();
    W.get_or_init(Default::default)
}

/// Whether this proxy has said, in this run, how it wants to be answered.
/// A tunnel that ended because the proxy asked and then closed is opened
/// again once, and answered at once on the new connection (SEC-15).
pub fn has_asked(proxy: &Proxy) -> bool {
    wants().lock().unwrap().contains_key(&proxy_key(proxy))
}

fn proxy_key(proxy: &Proxy) -> ProxyKey {
    let user = proxy.credentials.as_ref().map(|(u, _)| u.clone()).unwrap_or_default();
    (proxy.host.to_ascii_lowercase(), proxy.port, user)
}

/// A proxy's reply: its status, its challenges, and whether the connection
/// can carry another request (the body, if any, read past).
struct Reply {
    status: u16,
    challenges: Vec<String>,
    closes: bool,
}

async fn read_reply<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Reply> {
    // Read the head byte by byte: anything after it belongs to the tunnel
    // and must not be consumed here.
    let mut head = Vec::with_capacity(256);
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_REPLY {
            return Err(Error::Proxy("the proxy sent an oversized reply".into()));
        }
        let mut byte = [0u8; 1];
        if stream.read(&mut byte).await? == 0 {
            return Err(Error::Proxy("the proxy closed the connection".into()));
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| Error::Proxy("the proxy's reply was not HTTP".into()))?;
    let (mut challenges, mut length, mut closes, mut chunked) = (Vec::new(), None, false, false);
    for line in lines {
        let Some((k, v)) = line.split_once(':') else { continue };
        let (k, v) = (k.trim(), v.trim());
        if k.eq_ignore_ascii_case("proxy-authenticate") {
            challenges.push(v.to_string());
        } else if k.eq_ignore_ascii_case("content-length") {
            length = v.parse::<u64>().ok();
        } else if (k.eq_ignore_ascii_case("connection") || k.eq_ignore_ascii_case("proxy-connection")) && v.eq_ignore_ascii_case("close") {
            closes = true;
        } else if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
            chunked = true;
        }
    }
    // A 2xx to CONNECT has no body: what follows is the tunnel. Any other
    // reply's body is read past, so the connection can carry the next round.
    if !(200..300).contains(&status) {
        match (length, chunked) {
            (Some(n), false) if n <= MAX_REPLY as u64 => {
                let mut body = vec![0u8; n as usize];
                stream.read_exact(&mut body).await?;
            }
            // No length on an HTTP/1.1 reply that is not chunked: it ends
            // when the proxy closes, and nothing more can be sent on it.
            _ => closes = true,
        }
    }
    Ok(Reply { status, challenges, closes })
}

/// Ask an HTTP proxy for a tunnel, answering its `407`s (ENG-052):
///
/// * configured credentials answer Basic, Digest (on `CONNECT` and the
///   authority, as RFC 7616 has it), NTLM and Negotiate;
/// * the user's Windows sign-in answers NTLM or Negotiate only for a proxy
///   marked [`Proxy::with_windows_sign_in`];
/// * Basic is sent unasked only while the proxy has not asked for anything
///   else; a Windows handshake continues on the same connection;
/// * a refusal of what was sent, a challenge nothing here may answer, or
///   more than [`MAX_AUTH_ROUNDS`] rounds is [`Error::ProxyAuth`].
async fn http_connect<S>(stream: &mut S, proxy: &Proxy, host: &str, port: u16) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use crate::net::auth::{AuthState, ChallengeOutcome, Login};
    use crate::net::sspi;

    let authority = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    if authority.chars().any(|c| c.is_control() || c == ' ') {
        return Err(Error::InvalidUrl(host.to_string()));
    }
    let login = proxy.credentials.as_ref().map(|(u, p)| Login { username: u.clone(), password: p.clone() });
    let key = proxy_key(proxy);
    let known = wants().lock().unwrap().get(&key).cloned();
    // What the first CONNECT carries: nothing until the proxy has asked
    // (SEC-15). Basic only to a proxy that asked for Basic; the password is
    // never sent in clear to one that may want Digest or Windows sign-in.
    let mut digest = AuthState::default();
    let mut header = match (&login, &known) {
        (Some(l), Some(Wants::Basic)) => Some(format!("Basic {}", base64(format!("{}:{}", l.username, l.password).as_bytes()))),
        (Some(l), Some(Wants::Digest(state))) => {
            digest = state.clone();
            digest.authorization(l, "CONNECT", &authority)
        }
        _ => None,
    };
    let mut sent_basic = header.as_deref().is_some_and(|h| h.starts_with("Basic "));
    // Once Digest or Windows sign-in was asked for, Basic is a downgrade.
    let mut stronger = matches!(known, Some(Wants::Digest(_) | Wants::Windows));
    let mut windows: Option<sspi::Handshake> = None;
    let mut tried_windows = false;

    for round in 0..=MAX_AUTH_ROUNDS {
        let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
        if let Some(h) = &header {
            request.push_str("Proxy-Authorization: ");
            request.push_str(h);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;

        let reply = read_reply(stream).await?;
        match reply.status {
            200..=299 => {
                if let Some(hs) = &windows {
                    tracing::info!(
                        proxy = %proxy.host,
                        scheme = hs.package().scheme(),
                        mechanism = hs.mechanism().name(),
                        "Windows sign-in to the proxy accepted"
                    );
                }
                return Ok(());
            }
            407 => {}
            s => return Err(Error::ProxyRefused { status: s }),
        }
        if round == MAX_AUTH_ROUNDS {
            return Err(Error::ProxyAuth);
        }
        let challenges = || reply.challenges.iter().map(String::as_str);

        // A Windows handshake under way: the proxy's next token, on this
        // connection, or its refusal.
        if let Some(hs) = windows.as_mut() {
            let token = sspi::offered(challenges()).filter(|(p, _)| *p == hs.package()).and_then(|(_, t)| t);
            let Some(token) = token else { return Err(Error::ProxyAuth) };
            if reply.closes {
                return Err(Error::Proxy("the proxy closed the connection in the middle of signing in".into()));
            }
            match hs.step(Some(&token)).map_err(|_| Error::Proxy("the proxy's sign-in challenge could not be answered".into()))? {
                sspi::Step::Send(out) => {
                    header = Some(sspi::authorization(hs.package(), &out));
                    continue;
                }
                // Windows is done; another 407 is a refusal.
                sspi::Step::Done => return Err(Error::ProxyAuth),
            }
        }

        // A new challenge. Windows sign-in first, with the account the user
        // configured for this proxy, or their own logon where they allowed it.
        let identity = match (&login, proxy.windows_sign_in) {
            (Some(l), _) => Some(sspi::Identity::Explicit(l.clone())),
            (None, true) => Some(sspi::Identity::CurrentUser),
            (None, false) => None,
        };
        if let (Some((package, _)), Some(identity), false) = (sspi::offered(challenges()), identity, tried_windows) {
            tried_windows = true;
            stronger = true;
            wants().lock().unwrap().insert(key.clone(), Wants::Windows);
            if reply.closes {
                return Err(Error::Proxy("the proxy closes the connection before Windows sign-in can finish".into()));
            }
            let mut hs = sspi::Handshake::new(package, &proxy.host, &identity, None)
                .map_err(|_| Error::Proxy("Windows sign-in for the proxy could not start".into()))?;
            match hs.step(None).map_err(|_| Error::Proxy("Windows sign-in for the proxy could not start".into()))? {
                sspi::Step::Send(out) => {
                    header = Some(sspi::authorization(package, &out));
                    windows = Some(hs);
                    continue;
                }
                sspi::Step::Done => return Err(Error::ProxyAuth),
            }
        }

        // Digest or Basic, with the configured account only.
        let Some(l) = &login else { return Err(Error::ProxyAuth) };
        let digest_offered = reply.challenges.iter().any(|c| c.trim_start().get(..7).is_some_and(|s| s.eq_ignore_ascii_case("digest ")));
        let basic_offered = reply.challenges.iter().any(|c| c.trim_start().get(..5).is_some_and(|s| s.eq_ignore_ascii_case("basic")));
        if digest_offered {
            let offered = reply.challenges.iter().filter(|c| c.trim_start().get(..7).is_some_and(|s| s.eq_ignore_ascii_case("digest "))).map(String::as_str);
            if digest.on_challenge(offered) == ChallengeOutcome::GiveUp {
                return Err(Error::ProxyAuth);
            }
            wants().lock().unwrap().insert(key.clone(), Wants::Digest(digest.clone()));
            header = digest.authorization(l, "CONNECT", &authority);
            stronger = true;
        } else if basic_offered && !sent_basic && !stronger {
            wants().lock().unwrap().insert(key.clone(), Wants::Basic);
            header = Some(format!("Basic {}", base64(format!("{}:{}", l.username, l.password).as_bytes())));
            sent_basic = true;
        } else {
            // Nothing this client may answer, or Basic refused.
            return Err(Error::ProxyAuth);
        }
        if reply.closes {
            // Answered on the next connection: the proxy's wish is kept.
            return Err(Error::Proxy("the proxy closed the connection after asking to sign in; it is answered on the next one".into()));
        }
    }
    Err(Error::ProxyAuth)
}

/// Whether one bypass rule covers `host` (lower case, no brackets).
pub(crate) fn bypass_matches(rule: &str, host: &str) -> bool {
    let rule = rule.trim().to_ascii_lowercase();
    if rule.is_empty() {
        return false;
    }
    if rule == "<local>" {
        return !host.contains('.') && host.parse::<IpAddr>().is_err();
    }
    if let Some((net, bits)) = rule.split_once('/') {
        let (Ok(net), Ok(bits), Ok(ip)) = (net.parse::<IpAddr>(), bits.parse::<u32>(), host.parse::<IpAddr>()) else {
            return false;
        };
        return match (net, ip) {
            (IpAddr::V4(n), IpAddr::V4(i)) if bits <= 32 => {
                let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
                u32::from(n) & mask == u32::from(i) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(i)) if bits <= 128 => {
                let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
                u128::from(n) & mask == u128::from(i) & mask
            }
            _ => false,
        };
    }
    if let Some(suffix) = rule.strip_prefix('.') {
        return host == suffix || host.ends_with(&format!(".{suffix}"));
    }
    if rule.contains('*') {
        return glob(&rule, host);
    }
    host == rule
}

/// `*` matches any run of characters; nothing else is special.
fn glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = text;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return part.is_empty() || rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    rest.is_empty()
}

/// SOCKS4a for a name, so the proxy resolves it and the origin is never
/// looked up here; plain SOCKS4 for an IPv4 address. The user name, if any,
/// is the SOCKS4 user id; SOCKS4 has no password.
async fn socks4_connect<S>(stream: &mut S, proxy: &Proxy, host: &str, port: u16) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let user = proxy.credentials.as_ref().map(|(u, _)| u.as_str()).unwrap_or("");
    if user.len() > 255 || user.contains('\0') {
        return Err(Error::ProxyAuth);
    }
    let mut req = vec![4, 1];
    req.extend_from_slice(&port.to_be_bytes());
    let name = match bare.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            req.extend_from_slice(&v4.octets());
            None
        }
        Ok(IpAddr::V6(_)) => return Err(Error::Proxy("a SOCKS4 proxy cannot reach an IPv6 address".into())),
        Err(_) => {
            if bare.is_empty() || bare.len() > 255 || bare.contains('\0') {
                return Err(Error::InvalidUrl(host.to_string()));
            }
            // 0.0.0.x: "the name follows" (SOCKS4a).
            req.extend_from_slice(&[0, 0, 0, 1]);
            Some(bare)
        }
    };
    req.extend_from_slice(user.as_bytes());
    req.push(0);
    if let Some(name) = name {
        req.extend_from_slice(name.as_bytes());
        req.push(0);
    }
    stream.write_all(&req).await?;
    stream.flush().await?;
    let mut reply = [0u8; 8];
    stream.read_exact(&mut reply).await?;
    if reply[0] != 0 {
        return Err(Error::Proxy("the proxy is not a SOCKS4 proxy".into()));
    }
    match reply[1] {
        90 => Ok(()),
        92 | 93 => Err(Error::ProxyAuth),
        _ => Err(Error::Proxy("the proxy refused the connection (SOCKS4)".into())),
    }
}

async fn socks5_connect<S>(stream: &mut S, proxy: &Proxy, host: &str, port: u16) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Greeting: offer no-auth, and user/password when configured.
    let greeting: &[u8] = if proxy.credentials.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] };
    stream.write_all(greeting).await?;
    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice).await?;
    if choice[0] != 5 {
        return Err(Error::Proxy("the proxy is not a SOCKS5 proxy".into()));
    }
    match choice[1] {
        0 => {}
        2 => {
            let (user, password) = proxy.credentials.as_ref().ok_or(Error::ProxyAuth)?;
            if user.len() > 255 || password.len() > 255 {
                return Err(Error::ProxyAuth);
            }
            let mut auth = vec![1, user.len() as u8];
            auth.extend_from_slice(user.as_bytes());
            auth.push(password.len() as u8);
            auth.extend_from_slice(password.as_bytes());
            stream.write_all(&auth).await?;
            let mut reply = [0u8; 2];
            stream.read_exact(&mut reply).await?;
            if reply[1] != 0 {
                return Err(Error::ProxyAuth);
            }
        }
        0xFF if proxy.credentials.is_none() => return Err(Error::ProxyAuth),
        _ => return Err(Error::Proxy("the proxy accepts none of VoltGet's sign-in methods".into())),
    }

    // CONNECT, with the name for the proxy to resolve.
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let mut req = vec![5, 1, 0];
    match bare.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            req.push(1);
            req.extend_from_slice(&v4.octets());
        }
        Ok(IpAddr::V6(v6)) => {
            req.push(4);
            req.extend_from_slice(&v6.octets());
        }
        Err(_) => {
            if bare.is_empty() || bare.len() > 255 {
                return Err(Error::InvalidUrl(host.to_string()));
            }
            req.push(3);
            req.push(bare.len() as u8);
            req.extend_from_slice(bare.as_bytes());
        }
    }
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await?;

    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[0] != 5 {
        return Err(Error::Proxy("the proxy sent a malformed reply".into()));
    }
    if head[1] != 0 {
        let why = match head[1] {
            1 => "general failure",
            2 => "not allowed by the proxy's rules",
            3 => "network unreachable",
            4 => "host unreachable",
            5 => "connection refused",
            6 => "timed out",
            7 => "command not supported",
            8 => "address type not supported",
            _ => "unknown error",
        };
        return Err(Error::Proxy(format!("the proxy could not reach the server ({why})")));
    }
    // Skip the bound address the proxy reports.
    let skip = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            len[0] as usize
        }
        _ => return Err(Error::Proxy("the proxy sent a malformed reply".into())),
    };
    let mut rest = vec![0u8; skip + 2];
    stream.read_exact(&mut rest).await?;
    Ok(())
}

fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_socks5_proxy_becomes_an_address_only_when_its_account_can_be_written_plainly() {
        let p = Proxy::new(ProxyKind::Socks5, "proxy.lan", 1080).with_credentials("alice", "Pa55-w0rd!");
        assert_eq!(p.socks5_url().unwrap().as_deref(), Some("socks5://alice:Pa55-w0rd!@proxy.lan:1080"));
        assert_eq!(Proxy::new(ProxyKind::Socks5, "::1", 9050).socks5_url().unwrap().as_deref(), Some("socks5://[::1]:9050"));
        // A character the engine would get wrong: refused, never sent mangled.
        for bad in ["p@ss", "a:b", "with space", "sl/ash", "per%25cent"] {
            assert!(Proxy::new(ProxyKind::Socks5, "proxy.lan", 1080).with_credentials("alice", bad).socks5_url().is_err(), "{bad}");
        }
        assert_eq!(Proxy::new(ProxyKind::Http, "proxy.lan", 8080).socks5_url(), Ok(None));
        assert_eq!(Proxy::new(ProxyKind::Socks4, "proxy.lan", 1080).socks5_url(), Ok(None));
    }
    use super::*;

    #[test]
    fn debug_output_never_contains_credentials() {
        let p = Proxy::new(ProxyKind::Http, "proxy.example", 3128).with_credentials("alice", "hunter2-secret");
        let shown = format!("{p:?}");
        assert!(!shown.contains("alice") && !shown.contains("hunter2-secret"), "{shown}");
    }

    #[test]
    fn base64_matches_rfc_4648() {
        assert_eq!(base64(b"Aladdin:open sesame"), "QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        assert_eq!(base64(b"ab"), "YWI=");
    }

    #[test]
    fn local_targets_are_refused_by_name_for_downloads_that_may_not_reach_this_computer() {
        for host in ["localhost", "LOCALHOST", "api.localhost", "127.0.0.1", "[::1]", "0.0.0.0", "169.254.169.254"] {
            assert!(check_target(host, LocalDestinations::Deny).is_err(), "{host}");
            assert!(check_target(host, LocalDestinations::Allow).is_ok(), "{host}");
        }
        assert!(check_target("192.168.1.10", LocalDestinations::Deny).is_ok(), "LAN stays allowed");
        assert!(check_target("cdn.example", LocalDestinations::Deny).is_ok());
        // A private network typed as an address, for a destination that may not reach one.
        for host in ["192.168.1.10", "10.0.0.5", "[fd00::1]", "127.0.0.1"] {
            assert!(check_target(host, LocalDestinations::DenyPrivate).is_err(), "{host}");
        }
        assert!(check_target("cdn.example", LocalDestinations::DenyPrivate).is_ok());
    }

    /// SEC-15: the password goes to a proxy only when it asks, as Basic only
    /// to a proxy that asked for Basic, and never as Basic after Digest.
    #[tokio::test]
    async fn a_proxy_gets_the_password_in_clear_only_when_it_asks_for_basic() {
        // A Digest proxy: the first CONNECT carries nothing, then Digest.
        let proxy = Proxy::new(ProxyKind::Http, "sec15-digest", 1).with_credentials("u", "pw");
        let (mut ours, mut theirs) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for reply in [
                &b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Digest realm=\"r\", nonce=\"n1\", qop=\"auth\", algorithm=SHA-256\r\nContent-Length: 0\r\n\r\n"[..],
                // A downgrade: Basic only, after Digest was answered.
                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"r\"\r\nContent-Length: 0\r\n\r\n",
            ] {
                let mut buf = vec![0u8; 2048];
                let n = theirs.read(&mut buf).await.unwrap();
                seen.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                theirs.write_all(reply).await.unwrap();
            }
            seen
        });
        let r = open_tunnel(&mut ours, &proxy, "cdn.example", 443, Duration::from_secs(5)).await;
        let seen = server.await.unwrap();
        assert!(!seen[0].contains("Proxy-Authorization"), "nothing before the proxy asks: {}", seen[0]);
        assert!(seen[1].contains("Proxy-Authorization: Digest "), "{}", seen[1]);
        assert!(matches!(r, Err(Error::ProxyAuth)), "a Basic-only answer after Digest is refused: {r:?}");
        assert!(seen.iter().all(|s| !s.contains("Basic ")), "never Basic: {seen:?}");
        // Forwarding to it later is not Basic either.
        assert!(proxy.forward_authorization("GET", "http://x/").is_none_or(|h| !h.starts_with("Basic ")));

        // A Basic proxy: asked, then answered; known from then on.
        let proxy = Proxy::new(ProxyKind::Http, "sec15-basic", 1).with_credentials("u", "p w");
        let (mut ours, mut theirs) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for reply in [
                &b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"r\"\r\nContent-Length: 0\r\n\r\n"[..],
                b"HTTP/1.1 200 Connection established\r\n\r\n",
            ] {
                let mut buf = vec![0u8; 2048];
                let n = theirs.read(&mut buf).await.unwrap();
                seen.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                theirs.write_all(reply).await.unwrap();
            }
            seen
        });
        open_tunnel(&mut ours, &proxy, "cdn.example", 443, Duration::from_secs(5)).await.unwrap();
        let seen = server.await.unwrap();
        assert!(!seen[0].contains("Proxy-Authorization"), "{}", seen[0]);
        assert!(seen[1].contains("Proxy-Authorization: Basic dTpwIHc=\r\n"), "{}", seen[1]);
        assert!(has_asked(&proxy));
    }

    #[tokio::test]
    async fn http_connect_sends_credentials_only_to_the_proxy_and_maps_its_answers() {
        // Known to want Basic (it asked before), so answered at once.
        let proxy = Proxy::new(ProxyKind::Http, "p", 1).with_credentials("u", "p w");
        wants().lock().unwrap().insert(proxy_key(&proxy), Wants::Basic);
        for (reply, ok) in [
            (&b"HTTP/1.1 200 Connection established\r\n\r\nTUNNEL"[..], true),
            (b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n", false),
            (b"HTTP/1.0 403 Forbidden\r\n\r\n", false),
        ] {
            let (mut ours, mut theirs) = tokio::io::duplex(4096);
            let reply = reply.to_vec();
            let server = tokio::spawn(async move {
                let mut buf = vec![0u8; 1024];
                let n = theirs.read(&mut buf).await.unwrap();
                theirs.write_all(&reply).await.unwrap();
                String::from_utf8_lossy(&buf[..n]).into_owned()
            });
            let r = open_tunnel(&mut ours, &proxy, "cdn.example", 443, Duration::from_secs(5)).await;
            let sent = server.await.unwrap();
            assert!(sent.starts_with("CONNECT cdn.example:443 HTTP/1.1\r\n"), "{sent}");
            assert!(sent.contains("Proxy-Authorization: Basic dTpwIHc=\r\n"));
            assert_eq!(r.is_ok(), ok, "{r:?}");
            if ok {
                // The tunnel's first bytes were not swallowed.
                let mut t = [0u8; 6];
                ours.read_exact(&mut t).await.unwrap();
                assert_eq!(&t, b"TUNNEL");
            } else if reply_is_auth(&r) {
                assert!(matches!(r, Err(Error::ProxyAuth)));
            }
        }
    }

    fn reply_is_auth(r: &Result<()>) -> bool {
        matches!(r, Err(Error::ProxyAuth))
    }

    #[tokio::test]
    async fn socks5_sends_the_name_for_the_proxy_to_resolve() {
        let (mut ours, mut theirs) = tokio::io::duplex(4096);
        let server = tokio::spawn(async move {
            let mut g = [0u8; 3];
            theirs.read_exact(&mut g).await.unwrap();
            assert_eq!(g, [5, 1, 0]);
            theirs.write_all(&[5, 0]).await.unwrap();
            let mut head = [0u8; 5];
            theirs.read_exact(&mut head).await.unwrap();
            assert_eq!(&head[..4], &[5, 1, 0, 3], "domain name, not a locally resolved address");
            let mut name = vec![0u8; head[4] as usize + 2];
            theirs.read_exact(&mut name).await.unwrap();
            theirs.write_all(&[5, 0, 0, 1, 10, 0, 0, 1, 0, 80]).await.unwrap();
            String::from_utf8_lossy(&name[..name.len() - 2]).into_owned()
        });
        open_tunnel(&mut ours, &Proxy::new(ProxyKind::Socks5, "p", 1), "files.example", 443, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(server.await.unwrap(), "files.example");
    }
    #[test]
    fn bypass_rules_cover_what_they_say_and_nothing_more() {
        let p = Proxy::new(ProxyKind::Http, "proxy.example", 3128).with_bypass(
            ["files.example", ".corp.example", "*.cdn.example", "192.168.*", "10.0.0.0/8", "fd00::/8", "<local>"]
                .map(String::from)
                .to_vec(),
        );
        for yes in ["files.example", "FILES.example", "corp.example", "a.b.corp.example", "x.cdn.example", "192.168.4.2", "10.200.0.1", "[fd00::1]", "localhost", "nas"] {
            assert!(p.bypasses(yes), "{yes} should go direct");
        }
        for no in ["other.example", "files.example.evil", "notcorp.example", "cdn.example", "192.169.0.1", "11.0.0.1", "fe80::1", "127.0.0.1", "::1"] {
            assert!(!p.bypasses(no), "{no} must still use the proxy");
        }
        // A name is never resolved to decide a range.
        assert!(!bypass_matches("127.0.0.0/8", "localhost"));
        assert!(!bypass_matches("10.0.0.0/33", "10.0.0.1"));
        assert!(bypass_matches("0.0.0.0/0", "8.8.8.8"));
        assert!(!Proxy::new(ProxyKind::Http, "p", 1).bypasses("anything"), "no list, no bypass");
    }
}
