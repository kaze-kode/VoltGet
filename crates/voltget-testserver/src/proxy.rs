// SPDX-License-Identifier: AGPL-3.0-only
//! Local test proxies: HTTP CONNECT and SOCKS5, with optional credentials.
//!
//! They resolve the target themselves (so tests can check that VoltGet sent a
//! name, not an address) and record what they were asked for.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestProxyKind {
    Http,
    Socks5,
    /// SOCKS4 and SOCKS4a; a configured user name must match the user id.
    Socks4,
}

#[derive(Default, Debug)]
pub struct ProxyStats {
    /// Connections from these addresses are closed as soon as they are
    /// accepted: an adapter that cannot use the proxy.
    pub refuse_clients: Mutex<Vec<std::net::IpAddr>>,
    /// Tunnels opened to a target.
    pub tunnels: AtomicU64,
    /// Requests refused for missing or wrong credentials.
    pub auth_failures: AtomicU64,
    /// Every CONNECT target asked for, as `host:port` in the form it arrived.
    pub targets: Mutex<Vec<String>>,
    /// SOCKS5 UDP ASSOCIATE (and BIND) requests: refused, as by a proxy that
    /// carries TCP only; counted, so a test can say no UDP relay was set up.
    pub other_commands: AtomicU64,
    /// Grant UDP ASSOCIATE (a UDP relay on loopback) instead of refusing it,
    /// and count every datagram a client sends through it.
    pub accept_udp: std::sync::atomic::AtomicBool,
    /// Datagrams received on granted UDP relays.
    pub udp_datagrams: AtomicU64,
    /// Host names only this proxy can resolve (name -> where it leads). A
    /// client reaching one of these must have handed the name to the proxy:
    /// no resolver on the computer knows it.
    pub names: Mutex<std::collections::HashMap<String, SocketAddr>>,
    /// The most tunnels open at once.
    pub peak_open: AtomicU64,
    open: AtomicU64,
    /// Client connections per source address: which of the client's adapters
    /// actually reached the proxy.
    clients: Mutex<std::collections::BTreeMap<std::net::IpAddr, u64>>,
    /// The scheme of every `Proxy-Authorization` an authenticating proxy
    /// ([`ProxyAuthMode`]) received, in order (`Basic`, `Digest`, `NTLM`,
    /// `Negotiate`); never a token or a password.
    pub auth_schemes: Mutex<Vec<String>>,
    /// `407`s an authenticating proxy sent.
    pub challenges_sent: AtomicU64,
    /// `CONNECT` to these ports is answered with this status (a proxy that
    /// tunnels only to 443, ENG-053).
    pub refuse_connect_to: Mutex<Vec<(u16, u16)>>,
    /// Take plain-HTTP requests as they are (absolute-form), forwarding them
    /// (an HTTP proxy's other way of working).
    pub forward_plain: std::sync::atomic::AtomicBool,
    /// The absolute URIs of the requests forwarded that way.
    pub forwarded: Mutex<Vec<String>>,
    /// What Windows decided, for [`ProxyAuthMode::Windows`].
    pub windows: crate::windows_auth::WindowsAuthStats,
    /// For [`ProxyAuthMode::Login`].
    pub login: crate::login::LoginStats,
}

/// How an authenticating HTTP proxy ([`TestProxy::start_authenticating`])
/// signs clients in. Every mode answers a `407` with `Content-Length: 0` and
/// keeps the connection, as a real proxy does.
#[derive(Clone, Debug)]
pub enum ProxyAuthMode {
    /// Basic or Digest, checked as an origin checks a login (Digest over
    /// `CONNECT` and the authority).
    Login(crate::login::TestLogin),
    /// NTLM / Negotiate, every token checked by Windows, per connection.
    Windows(crate::windows_auth::WindowsAuth),
    /// Answer every request `407` with these challenges, whatever it carries:
    /// a proxy that never lets anyone in.
    Hostile(Vec<String>),
}

impl ProxyStats {
    /// Client connections accepted, per source address.
    pub fn clients(&self) -> std::collections::BTreeMap<std::net::IpAddr, u64> {
        self.clients.lock().unwrap().clone()
    }
}

pub struct TestProxy {
    pub addr: SocketAddr,
    pub stats: Arc<ProxyStats>,
    task: tokio::task::JoinHandle<()>,
    tunnels: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
}

/// Dropping a proxy stops it as a killed process would: nothing more is
/// accepted and every tunnel it carries is cut.
impl Drop for TestProxy {
    fn drop(&mut self) {
        self.task.abort();
        for t in self.tunnels.lock().unwrap().drain(..) {
            t.abort();
        }
    }
}

impl TestProxy {
    /// An HTTP proxy on loopback that signs clients in as `mode` says
    /// (ENG-052).
    pub async fn start_authenticating(mode: ProxyAuthMode) -> std::io::Result<Self> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let stats = Arc::new(ProxyStats::default());
        let task_stats = stats.clone();
        let tunnels: Arc<Mutex<Vec<tokio::task::AbortHandle>>> = Arc::default();
        let spawned = tunnels.clone();
        let task = tokio::spawn(async move {
            let mut conns = tokio::task::JoinSet::new();
            loop {
                while conns.try_join_next().is_some() {}
                let Ok((client, peer)) = listener.accept().await else { return };
                *task_stats.clients.lock().unwrap().entry(peer.ip()).or_insert(0) += 1;
                let (stats, mode) = (task_stats.clone(), mode.clone());
                let tunnel = conns.spawn(async move {
                    let _ = serve_http_auth(client, mode, stats).await;
                });
                spawned.lock().unwrap().push(tunnel);
            }
        });
        Ok(Self { addr, stats, task, tunnels })
    }

    /// An HTTP proxy reached over TLS (an `https://` proxy, ENG-053),
    /// presenting `cert`, with optional Basic credentials.
    pub async fn start_https(cert: &crate::pki::ServerCert, credentials: Option<(&str, &str)>) -> std::io::Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                cert.chain.iter().map(|c| rustls::pki_types::CertificateDer::from(c.clone())).collect(),
                rustls::pki_types::PrivateKeyDer::Pkcs8(cert.key_der.clone().into()),
            )
            .map_err(|e| std::io::Error::other(format!("test proxy TLS: {e}")))?;
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let stats = Arc::new(ProxyStats::default());
        let creds = credentials.map(|(u, p)| (u.to_string(), p.to_string()));
        let task_stats = stats.clone();
        let tunnels: Arc<Mutex<Vec<tokio::task::AbortHandle>>> = Arc::default();
        let spawned = tunnels.clone();
        let task = tokio::spawn(async move {
            let mut conns = tokio::task::JoinSet::new();
            loop {
                while conns.try_join_next().is_some() {}
                let Ok((client, peer)) = listener.accept().await else { return };
                *task_stats.clients.lock().unwrap().entry(peer.ip()).or_insert(0) += 1;
                let (stats, creds, acceptor) = (task_stats.clone(), creds.clone(), acceptor.clone());
                let tunnel = conns.spawn(async move {
                    // A client that will not do TLS with the proxy gets nothing.
                    if let Ok(tls) = acceptor.accept(client).await {
                        let _ = serve_http(tls, creds, stats).await;
                    }
                });
                spawned.lock().unwrap().push(tunnel);
            }
        });
        Ok(Self { addr, stats, task, tunnels })
    }

    pub async fn start(kind: TestProxyKind, credentials: Option<(&str, &str)>) -> std::io::Result<Self> {
        Self::start_on(std::net::Ipv4Addr::LOCALHOST.into(), kind, credentials).await
    }

    /// Listen on `ip`, for a client that cannot reach loopback.
    pub async fn start_on(
        ip: std::net::IpAddr,
        kind: TestProxyKind,
        credentials: Option<(&str, &str)>,
    ) -> std::io::Result<Self> {
        Self::start_at((ip, 0).into(), kind, credentials).await
    }

    /// Listen on `addr` exactly: a proxy started again on the port an
    /// earlier one (since dropped) had.
    pub async fn start_at(
        addr: SocketAddr,
        kind: TestProxyKind,
        credentials: Option<(&str, &str)>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        let addr = listener.local_addr()?;
        let stats = Arc::new(ProxyStats::default());
        let creds = credentials.map(|(u, p)| (u.to_string(), p.to_string()));
        let task_stats = stats.clone();
        let tunnels: Arc<Mutex<Vec<tokio::task::AbortHandle>>> = Arc::default();
        let spawned = tunnels.clone();
        let task = tokio::spawn(async move {
            // Owned by this task, so aborting it aborts every tunnel too.
            let mut conns = tokio::task::JoinSet::new();
            loop {
                while conns.try_join_next().is_some() {}
                let Ok((client, peer)) = listener.accept().await else { return };
                *task_stats.clients.lock().unwrap().entry(peer.ip()).or_insert(0) += 1;
                if task_stats.refuse_clients.lock().unwrap().contains(&peer.ip()) {
                    drop(client);
                    continue;
                }
                let (stats, creds) = (task_stats.clone(), creds.clone());
                let tunnel = conns.spawn(async move {
                    let _ = match kind {
                        TestProxyKind::Http => serve_http(client, creds, stats).await,
                        TestProxyKind::Socks5 => serve_socks(client, creds, stats).await,
                        TestProxyKind::Socks4 => serve_socks4(client, creds, stats).await,
                    };
                });
                spawned.lock().unwrap().push(tunnel);
            }
        });
        Ok(Self { addr, stats, task, tunnels })
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }
}

/// Connect to the first address of `target` that answers. `localhost` is both
/// ::1 and 127.0.0.1, and a test origin listens on one of them.
async fn dial(target: &str, stats: &ProxyStats) -> Option<TcpStream> {
    let known = target.rsplit_once(':').and_then(|(host, _)| stats.names.lock().unwrap().get(host).copied());
    if let Some(addr) = known {
        return TcpStream::connect(addr).await.ok();
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(target).await.ok()?.collect();
    for a in addrs {
        if let Ok(s) = TcpStream::connect(a).await {
            return Some(s);
        }
    }
    None
}

async fn relay<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(mut client: S, mut upstream: TcpStream, stats: &ProxyStats) -> std::io::Result<()> {
    stats.tunnels.fetch_add(1, Ordering::Relaxed);
    let now = stats.open.fetch_add(1, Ordering::Relaxed) + 1;
    stats.peak_open.fetch_max(now, Ordering::Relaxed);
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    stats.open.fetch_sub(1, Ordering::Relaxed);
    Ok(())
}

async fn serve_http<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(mut client: S, creds: Option<(String, String)>, stats: Arc<ProxyStats>) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if client.read(&mut byte).await? == 0 || head.len() > 16 * 1024 {
            return Ok(());
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or("").to_string());
    stats.targets.lock().unwrap().push(target.clone());
    if let Some((u, p)) = &creds {
        let expected = format!("Basic {}", b64(format!("{u}:{p}").as_bytes()));
        let ok = lines.any(|l| l.split_once(':').is_some_and(|(k, v)| k.eq_ignore_ascii_case("proxy-authorization") && v.trim() == expected));
        if !ok {
            stats.auth_failures.fetch_add(1, Ordering::Relaxed);
            client.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"test\"\r\nContent-Length: 0\r\n\r\n").await?;
            return Ok(());
        }
    }
    if method != "CONNECT" {
        if target.starts_with("http://") && stats.forward_plain.load(Ordering::Relaxed) {
            return forward(client, &text, &target, &stats).await;
        }
        client.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n").await?;
        return Ok(());
    }
    let port: u16 = target.rsplit_once(':').and_then(|(_, p)| p.parse().ok()).unwrap_or(0);
    let refused = stats.refuse_connect_to.lock().unwrap().iter().find(|(p, _)| *p == port).map(|(_, s)| *s);
    if let Some(status) = refused {
        client.write_all(format!("HTTP/1.1 {status} Refused\r\nContent-Length: 0\r\n\r\n").as_bytes()).await?;
        return Ok(());
    }
    // Resolve here, as a real proxy does.
    let Some(upstream) = dial(target.as_str(), &stats).await else {
        client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await?;
        return Ok(());
    };
    client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
    relay(client, upstream, &stats).await
}

/// A plain-HTTP request taken as it is: sent on to its origin in origin form,
/// without the proxy's own headers, and the connection then relays.
async fn forward<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(client: S, head: &str, target: &str, stats: &ProxyStats) -> std::io::Result<()> {
    stats.forwarded.lock().unwrap().push(target.to_string());
    let rest = target.trim_start_matches("http://");
    let (authority, path) = rest.split_once('/').map_or((rest, "/".to_string()), |(a, p)| (a, format!("/{p}")));
    let hostport = if authority.contains(':') { authority.to_string() } else { format!("{authority}:80") };
    let Some(mut upstream) = dial(&hostport, stats).await else {
        let mut client = client;
        client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await?;
        return Ok(());
    };
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let method = first.split(' ').next().unwrap_or("GET");
    let mut out = format!("{method} {path} HTTP/1.1\r\n");
    for l in lines.filter(|l| !l.is_empty()) {
        let name = l.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
        if name == "proxy-authorization" || name == "proxy-connection" {
            continue;
        }
        out.push_str(l);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    upstream.write_all(out.as_bytes()).await?;
    relay(client, upstream, stats).await
}

/// One client connection of an authenticating proxy: requests until one is
/// let through (then the tunnel) or the client goes.
async fn serve_http_auth(mut client: TcpStream, mode: ProxyAuthMode, stats: Arc<ProxyStats>) -> std::io::Result<()> {
    let conn = Mutex::new(crate::windows_auth::ConnState::default());
    loop {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if client.read(&mut byte).await? == 0 || head.len() > 16 * 1024 {
                return Ok(());
            }
            head.push(byte[0]);
        }
        let text = String::from_utf8_lossy(&head).into_owned();
        let mut lines = text.split("\r\n");
        let mut first = lines.next().unwrap_or("").split(' ');
        let (method, target) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
        let authorization = lines
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("proxy-authorization")).map(|(_, v)| v.trim().to_string()));
        if let Some(a) = &authorization {
            stats.auth_schemes.lock().unwrap().push(a.split(' ').next().unwrap_or("").to_string());
        }
        stats.targets.lock().unwrap().push(target.clone());
        let challenges: Vec<String> = match &mode {
            ProxyAuthMode::Hostile(c) => c.clone(),
            ProxyAuthMode::Login(login) => match crate::login::check(login, &stats.login, authorization.as_deref(), "CONNECT", &target) {
                crate::login::Verdict::Admit => Vec::new(),
                crate::login::Verdict::Challenge(c) => vec![c],
            },
            ProxyAuthMode::Windows(cfg) => match crate::windows_auth::check(cfg, &conn, &stats.windows, authorization.as_deref()) {
                crate::windows_auth::Verdict::Allow(_) => Vec::new(),
                crate::windows_auth::Verdict::Challenge(c) => c,
            },
        };
        if !challenges.is_empty() {
            stats.auth_failures.fetch_add(1, Ordering::Relaxed);
            stats.challenges_sent.fetch_add(1, Ordering::Relaxed);
            let mut reply = String::from("HTTP/1.1 407 Proxy Authentication Required\r\n");
            for c in &challenges {
                reply.push_str(&format!("Proxy-Authenticate: {c}\r\n"));
            }
            reply.push_str("Content-Length: 0\r\n\r\n");
            client.write_all(reply.as_bytes()).await?;
            continue;
        }
        if method != "CONNECT" {
            client.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n").await?;
            continue;
        }
        let Some(upstream) = dial(target.as_str(), &stats).await else {
            client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await?;
            return Ok(());
        };
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
        return relay(client, upstream, &stats).await;
    }
}

async fn serve_socks(mut client: TcpStream, creds: Option<(String, String)>, stats: Arc<ProxyStats>) -> std::io::Result<()> {
    let mut g = [0u8; 2];
    client.read_exact(&mut g).await?;
    let mut methods = vec![0u8; g[1] as usize];
    client.read_exact(&mut methods).await?;
    match &creds {
        None => client.write_all(&[5, 0]).await?,
        Some((u, p)) => {
            if !methods.contains(&2) {
                stats.auth_failures.fetch_add(1, Ordering::Relaxed);
                client.write_all(&[5, 0xFF]).await?;
                return Ok(());
            }
            client.write_all(&[5, 2]).await?;
            let mut v = [0u8; 2];
            client.read_exact(&mut v).await?;
            let mut user = vec![0u8; v[1] as usize];
            client.read_exact(&mut user).await?;
            let mut plen = [0u8; 1];
            client.read_exact(&mut plen).await?;
            let mut pass = vec![0u8; plen[0] as usize];
            client.read_exact(&mut pass).await?;
            if user != u.as_bytes() || pass != p.as_bytes() {
                stats.auth_failures.fetch_add(1, Ordering::Relaxed);
                client.write_all(&[1, 1]).await?;
                return Ok(());
            }
            client.write_all(&[1, 0]).await?;
        }
    }
    let mut head = [0u8; 4];
    client.read_exact(&mut head).await?;
    let host = match head[3] {
        1 => {
            let mut a = [0u8; 4];
            client.read_exact(&mut a).await?;
            std::net::Ipv4Addr::from(a).to_string()
        }
        4 => {
            let mut a = [0u8; 16];
            client.read_exact(&mut a).await?;
            format!("[{}]", std::net::Ipv6Addr::from(a))
        }
        3 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            client.read_exact(&mut name).await?;
            String::from_utf8_lossy(&name).into_owned()
        }
        _ => return Ok(()),
    };
    let mut port = [0u8; 2];
    client.read_exact(&mut port).await?;
    if head[1] == 3 && stats.accept_udp.load(Ordering::Relaxed) {
        // UDP ASSOCIATE, granted: a relay on loopback that counts what it gets
        // for as long as the control connection stays open.
        stats.other_commands.fetch_add(1, Ordering::Relaxed);
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
        let at = udp.local_addr()?;
        let mut reply = vec![5, 0, 0, 1, 127, 0, 0, 1];
        reply.extend_from_slice(&at.port().to_be_bytes());
        client.write_all(&reply).await?;
        let counting = stats.clone();
        let relay = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while udp.recv_from(&mut buf).await.is_ok() {
                counting.udp_datagrams.fetch_add(1, Ordering::Relaxed);
            }
        });
        let mut sink = [0u8; 64];
        while client.read(&mut sink).await.unwrap_or(0) > 0 {}
        relay.abort();
        return Ok(());
    }
    if head[1] != 1 {
        // Not CONNECT: "command not supported".
        stats.other_commands.fetch_add(1, Ordering::Relaxed);
        client.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Ok(());
    }
    let target = format!("{host}:{}", u16::from_be_bytes(port));
    stats.targets.lock().unwrap().push(target.clone());
    let Some(upstream) = dial(target.as_str(), &stats).await else {
        client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Ok(());
    };
    client.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).await?;
    relay(client, upstream, &stats).await
}

/// Read a NUL-terminated SOCKS4 field.
async fn read_cstr(client: &mut TcpStream) -> std::io::Result<String> {
    let mut out = Vec::new();
    loop {
        let mut b = [0u8; 1];
        client.read_exact(&mut b).await?;
        if b[0] == 0 || out.len() > 1024 {
            return Ok(String::from_utf8_lossy(&out).into_owned());
        }
        out.push(b[0]);
    }
}

async fn serve_socks4(mut client: TcpStream, creds: Option<(String, String)>, stats: Arc<ProxyStats>) -> std::io::Result<()> {
    let mut head = [0u8; 8];
    client.read_exact(&mut head).await?;
    if head[0] != 4 || head[1] != 1 {
        return Ok(());
    }
    let port = u16::from_be_bytes([head[2], head[3]]);
    let ip = [head[4], head[5], head[6], head[7]];
    let user = read_cstr(&mut client).await?;
    // 0.0.0.x with x != 0: SOCKS4a, the name follows.
    let host = if ip[..3] == [0, 0, 0] && ip[3] != 0 {
        read_cstr(&mut client).await?
    } else {
        std::net::Ipv4Addr::from(ip).to_string()
    };
    if let Some((u, _)) = &creds {
        if &user != u {
            stats.auth_failures.fetch_add(1, Ordering::Relaxed);
            client.write_all(&[0, 93, 0, 0, 0, 0, 0, 0]).await?;
            return Ok(());
        }
    }
    let target = format!("{host}:{port}");
    stats.targets.lock().unwrap().push(target.clone());
    let Some(upstream) = dial(target.as_str(), &stats).await else {
        client.write_all(&[0, 91, 0, 0, 0, 0, 0, 0]).await?;
        return Ok(());
    };
    client.write_all(&[0, 90, 0, 0, 0, 0, 0, 0]).await?;
    relay(client, upstream, &stats).await
}

fn b64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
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
    use super::*;
    use crate::{Behaviour, TestOrigin};

    /// Everything the proxy relays reaches the origin and comes back.
    async fn through_http(proxy: &TestProxy, target: &str, auth: Option<&str>) -> String {
        let mut s = TcpStream::connect(proxy.addr).await.unwrap();
        let auth = auth.map(|a| format!("Proxy-Authorization: Basic {a}\r\n")).unwrap_or_default();
        s.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{auth}\r\n").as_bytes())
            .await
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if s.read(&mut byte).await.unwrap() == 0 {
                break;
            }
            head.push(byte[0]);
        }
        let status = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_string();
        if status.contains(" 200") {
            // The tunnel really carries bytes: ask the origin for the file.
            s.write_all(format!("GET /file HTTP/1.1\r\nHost: {target}\r\nConnection: close\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut body = Vec::new();
            s.read_to_end(&mut body).await.unwrap();
            assert!(String::from_utf8_lossy(&body).contains("200 OK"), "tunnel did not reach the origin");
        }
        status
    }

    #[tokio::test]
    async fn http_connect_tunnels_to_the_origin_and_counts_one_connection() {
        let origin = TestOrigin::start(Behaviour::serving(vec![7u8; 1024])).await.unwrap();
        let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
        let target = format!("localhost:{}", origin.addr().port());
        assert!(through_http(&proxy, &target, None).await.contains(" 200"));
        assert_eq!(proxy.stats.tunnels.load(Ordering::Relaxed), 1);
        assert_eq!(proxy.stats.peak_open.load(Ordering::Relaxed), 1);
        assert_eq!(proxy.stats.targets.lock().unwrap().as_slice(), [target]);
        assert_eq!(proxy.stats.auth_failures.load(Ordering::Relaxed), 0);
        let seen: u64 = origin.stats().sources().values().sum();
        assert_eq!(seen, 1, "the tunnelled request reached the origin exactly once");
        assert_eq!(origin.stats().peak_concurrency(), 1, "one upstream connection per tunnel");
    }

    #[tokio::test]
    async fn http_credentials_are_required_when_configured() {
        let origin = TestOrigin::start(Behaviour::serving(vec![1u8; 16])).await.unwrap();
        let proxy = TestProxy::start(TestProxyKind::Http, Some(("u", "p w"))).await.unwrap();
        let target = format!("localhost:{}", origin.addr().port());
        assert!(through_http(&proxy, &target, None).await.contains("407"));
        assert!(through_http(&proxy, &target, Some("bm9wZQ==")).await.contains("407"));
        assert_eq!(proxy.stats.auth_failures.load(Ordering::Relaxed), 2);
        assert_eq!(proxy.stats.tunnels.load(Ordering::Relaxed), 0);
        assert!(through_http(&proxy, &target, Some(&b64(b"u:p w"))).await.contains(" 200"));
        assert_eq!(proxy.stats.tunnels.load(Ordering::Relaxed), 1);
    }

    /// A SOCKS5 greeting, optional sign-in and CONNECT, byte by byte.
    async fn through_socks(proxy: &TestProxy, host: &str, port: u16, creds: Option<(&str, &str)>) -> u8 {
        let mut s = TcpStream::connect(proxy.addr).await.unwrap();
        match creds {
            None => s.write_all(&[5, 1, 0]).await.unwrap(),
            Some(_) => s.write_all(&[5, 2, 0, 2]).await.unwrap(),
        }
        let mut choice = [0u8; 2];
        s.read_exact(&mut choice).await.unwrap();
        if choice[1] == 0xFF {
            return 0xFF;
        }
        if choice[1] == 2 {
            let (u, p) = creds.unwrap();
            let mut auth = vec![1, u.len() as u8];
            auth.extend_from_slice(u.as_bytes());
            auth.push(p.len() as u8);
            auth.extend_from_slice(p.as_bytes());
            s.write_all(&auth).await.unwrap();
            let mut r = [0u8; 2];
            s.read_exact(&mut r).await.unwrap();
            if r[1] != 0 {
                return 0xFE;
            }
        }
        let mut req = vec![5, 1, 0, 3, host.len() as u8];
        req.extend_from_slice(host.as_bytes());
        req.extend_from_slice(&port.to_be_bytes());
        s.write_all(&req).await.unwrap();
        let mut reply = [0u8; 10];
        s.read_exact(&mut reply).await.unwrap();
        if reply[1] == 0 {
            s.write_all(format!("GET /file HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut body = Vec::new();
            s.read_to_end(&mut body).await.unwrap();
            assert!(String::from_utf8_lossy(&body).contains("200 OK"), "tunnel did not reach the origin");
        }
        reply[1]
    }

    #[tokio::test]
    async fn socks5_tunnels_with_and_without_a_sign_in() {
        let origin = TestOrigin::start(Behaviour::serving(vec![3u8; 512])).await.unwrap();
        let open = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
        assert_eq!(through_socks(&open, "localhost", origin.addr().port(), None).await, 0);
        assert_eq!(open.stats.tunnels.load(Ordering::Relaxed), 1);
        assert_eq!(open.stats.targets.lock().unwrap()[0], format!("localhost:{}", origin.addr().port()));

        let guarded = TestProxy::start(TestProxyKind::Socks5, Some(("bob", "s3cret"))).await.unwrap();
        assert_eq!(through_socks(&guarded, "localhost", origin.addr().port(), Some(("bob", "nope"))).await, 0xFE);
        assert_eq!(through_socks(&guarded, "localhost", origin.addr().port(), None).await, 0xFF, "no-auth is refused");
        assert_eq!(guarded.stats.auth_failures.load(Ordering::Relaxed), 2);
        assert_eq!(guarded.stats.tunnels.load(Ordering::Relaxed), 0);
        assert_eq!(through_socks(&guarded, "localhost", origin.addr().port(), Some(("bob", "s3cret"))).await, 0);
        assert_eq!(guarded.stats.tunnels.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn an_unreachable_target_is_reported_not_relayed() {
        let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
        // Port 1 on loopback: nothing listens there.
        let mut s = TcpStream::connect(proxy.addr).await.unwrap();
        s.write_all(b"CONNECT 127.0.0.1:1 HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
        let mut buf = vec![0u8; 128];
        let n = s.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("502"));
        assert_eq!(proxy.stats.tunnels.load(Ordering::Relaxed), 0);
    }
}
