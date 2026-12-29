// SPDX-License-Identifier: AGPL-3.0-only
//! A per-job proxy that enforces VoltGet's destination policy on yt-dlp.
//!
//! yt-dlp fetches pages, APIs and manifests itself, following redirects. A
//! page (or a redirect) could point it at a service on this computer. Rather
//! than trust yt-dlp to refuse, every connection it makes goes through this
//! proxy ([`environment`]), which resolves the destination itself and refuses
//! any address the policy forbids — after DNS, so a public name that resolves
//! to 127.0.0.1 is refused too, and for every hop, since each is a new request.
//!
//! * Listens on 127.0.0.1 only, on a random port, for one job's lifetime.
//! * Requires a random per-job credential (`Proxy-Authorization`), so no other
//!   program on this computer can borrow it.
//! * `CONNECT` for HTTPS (end-to-end TLS stays between yt-dlp and the server;
//!   the proxy sees only the host), absolute-form requests for plain HTTP.
//! * One request per connection, bounded request head, idle timeouts.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MAX_HEAD: usize = 16 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

pub type AddressPolicy = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// Opens a connection to `host:port` on someone else's behalf, for a job whose
/// downloads go through a proxy: the caller tunnels through it and hands back
/// the tunnelled stream.
///
/// With one of these, this proxy does **not** resolve the destination itself —
/// the upstream proxy does, which is the whole point of using one — so the
/// caller also owns the destination policy and reports a refusal as
/// [`std::io::ErrorKind::PermissionDenied`]. Anything else counts as the
/// upstream being unreachable.
pub type UpstreamConnect = Arc<
    dyn Fn(String, u16) -> Pin<Box<dyn Future<Output = std::io::Result<Upstream>> + Send>>
        + Send
        + Sync,
>;

/// A connection this proxy relays to. Whoever opens it may count what it
/// carries (VoltGet's data quotas do, 104).
pub type Upstream = Box<dyn Connection>;

pub trait Connection: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Connection for T {}

/// The environment that sends every request yt-dlp makes through the proxy at
/// `url` ([`PolicyProxy::url`]), whatever the address's scheme, as `--proxy`
/// would. Not `--proxy` itself: a program's arguments can be read by every
/// account on the computer while it runs (Linux), its environment by its own
/// account only. A helper starts with an empty environment, so no inherited
/// setting (`NO_PROXY`, the other case) is there to make an exception.
pub fn environment(url: &str) -> Vec<(String, String)> {
    ["http_proxy", "https_proxy", "all_proxy"].iter().map(|name| (name.to_string(), url.to_string())).collect()
}

pub struct PolicyProxy {
    addr: SocketAddr,
    token: String,
    task: tokio::task::JoinHandle<()>,
    refused: Arc<AtomicU64>,
}

impl PolicyProxy {
    /// Start a proxy that connects only to addresses `allow` accepts.
    pub async fn start(allow: AddressPolicy) -> std::io::Result<Self> {
        Self::start_with_upstream(allow, None).await
    }

    /// The same, but reaching every destination through `upstream` when the
    /// job's downloads go through a proxy: yt-dlp's own requests must not be
    /// the one thing that still goes direct.
    pub async fn start_with_upstream(
        allow: AddressPolicy,
        upstream: Option<UpstreamConnect>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let token: String = {
            use rand::Rng;
            let bytes: [u8; 24] = rand::thread_rng().gen();
            hex::encode(bytes)
        };
        let expected = format!("Basic {}", base64(format!("voltget:{token}").as_bytes()));
        let refused = Arc::new(AtomicU64::new(0));
        let task_refused = refused.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, peer)) = listener.accept().await else { return };
                if !peer.ip().is_loopback() {
                    continue;
                }
                let (allow, expected, refused) = (allow.clone(), expected.clone(), task_refused.clone());
                let upstream = upstream.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, &allow, &expected, &refused, upstream.as_ref()).await;
                });
            }
        });
        Ok(Self { addr, token, task, refused })
    }

    /// The proxy's address. Contains the per-job credential; never log it, and
    /// never give it to a helper as an argument ([`environment`]).
    pub fn url(&self) -> String {
        format!("http://voltget:{}@{}", self.token, self.addr)
    }

    /// Destinations refused so far (for tests and diagnostics).
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }
}

impl Drop for PolicyProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    mut client: TcpStream,
    allow: &AddressPolicy,
    expected_auth: &str,
    refused: &AtomicU64,
    upstream: Option<&UpstreamConnect>,
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(2048);
    let head_end: std::io::Result<Option<usize>> = tokio::time::timeout(HEAD_TIMEOUT, async {
        let mut chunk = [0u8; 2048];
        loop {
            if let Some(i) = find(&buf, b"\r\n\r\n") {
                return Ok(Some(i + 4));
            }
            if buf.len() > MAX_HEAD {
                return Ok(None);
            }
            let n = client.read(&mut chunk).await?;
            if n == 0 {
                return Ok(None);
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    })
    .await
    .unwrap_or(Ok(None));
    let Some(head_end) = head_end? else { return Ok(()) };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let rest = buf[head_end..].to_vec();

    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split(' ');
    let (method, target, version) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let headers: Vec<(String, String)> = lines
        .filter(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
        .collect();

    let authorised = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("proxy-authorization") && constant_time_eq(v.as_bytes(), expected_auth.as_bytes()));
    if !authorised {
        client
            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"voltget\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = split_host_port(target, 443) else {
            return reply(&mut client, 400).await;
        };
        let Some(mut server) = connect_allowed(&host, port, allow, refused, upstream).await else {
            return reply(&mut client, 403).await;
        };
        client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
        if !rest.is_empty() {
            server.write_all(&rest).await?;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
        return Ok(());
    }

    // Plain HTTP in absolute form: `GET http://host[:port]/path HTTP/1.1`.
    let Some(after_scheme) = target.strip_prefix("http://") else {
        return reply(&mut client, 400).await;
    };
    let (authority, path) = match after_scheme.find('/') {
        Some(i) => (&after_scheme[..i], &after_scheme[i..]),
        None => (after_scheme, "/"),
    };
    if authority.contains('@') {
        return reply(&mut client, 400).await;
    }
    let Some((host, port)) = split_host_port(authority, 80) else {
        return reply(&mut client, 400).await;
    };
    let Some(mut server) = connect_allowed(&host, port, allow, refused, upstream).await else {
        return reply(&mut client, 403).await;
    };
    let mut out = format!("{method} {path} {version}\r\n");
    for (k, v) in &headers {
        let lower = k.to_ascii_lowercase();
        if lower.starts_with("proxy-") || lower == "connection" || lower == "keep-alive" {
            continue;
        }
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("Connection: close\r\n\r\n");
    server.write_all(out.as_bytes()).await?;
    if !rest.is_empty() {
        server.write_all(&rest).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
    Ok(())
}

async fn connect_allowed(
    host: &str,
    port: u16,
    allow: &AddressPolicy,
    refused: &AtomicU64,
    upstream: Option<&UpstreamConnect>,
) -> Option<Upstream> {
    // Through an upstream proxy the destination is not resolved here: the
    // upstream resolves it, and the caller owns the policy.
    if let Some(connect) = upstream {
        return match tokio::time::timeout(CONNECT_TIMEOUT, connect(host.to_string(), port)).await {
            Ok(Ok(s)) => Some(s),
            Ok(Err(e)) => {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    refused.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(host, "helper proxy refused a destination by policy");
                } else {
                    tracing::debug!(host, error = %e, "helper proxy could not reach the upstream proxy");
                }
                None
            }
            Err(_) => None,
        };
    }
    let lookup = tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((host, port))).await.ok()?.ok()?;
    let addrs: Vec<SocketAddr> = lookup.collect();
    let allowed: Vec<SocketAddr> = addrs.iter().copied().filter(|a| allow(a.ip())).collect();
    if allowed.is_empty() {
        refused.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(host, "helper proxy refused a destination by policy");
        return None;
    }
    for a in allowed {
        if let Ok(Ok(s)) = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(a)).await {
            return Some(Box::new(s));
        }
    }
    None
}

async fn reply(client: &mut TcpStream, status: u16) -> std::io::Result<()> {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        _ => "Error",
    };
    client
        .write_all(format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes())
        .await
}

fn split_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    if authority.is_empty() || authority.len() > 300 {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (h, tail) = rest.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if tail.is_empty() => default_port,
            None => return None,
        };
        return Some((h.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => Some((h.to_string(), p.parse().ok()?)),
        Some(_) => None,
        None => Some((authority.to_string(), default_port)),
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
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
    use super::*;

    fn allow_public() -> AddressPolicy {
        Arc::new(|ip: IpAddr| !ip.is_loopback())
    }

    async fn send(proxy: &PolicyProxy, request: String) -> String {
        let mut s = TcpStream::connect(proxy.addr).await.unwrap();
        s.write_all(request.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    fn auth(p: &PolicyProxy) -> String {
        format!("Proxy-Authorization: Basic {}\r\n", base64(format!("voltget:{}", p.token).as_bytes()))
    }

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b"voltget:abc"), "dm9sdGdldDphYmM=");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b""), "");
    }

    #[test]
    fn authorities_parse_strictly() {
        assert_eq!(split_host_port("example.com:8443", 443), Some(("example.com".into(), 8443)));
        assert_eq!(split_host_port("example.com", 80), Some(("example.com".into(), 80)));
        assert_eq!(split_host_port("[::1]:443", 443), Some(("::1".into(), 443)));
        assert_eq!(split_host_port("a:b:c", 80), None);
        assert_eq!(split_host_port("host:notaport", 80), None);
    }

    #[tokio::test]
    async fn requests_without_the_job_credential_are_refused() {
        let p = PolicyProxy::start(allow_public()).await.unwrap();
        let r = send(&p, "CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n".into()).await;
        assert!(r.starts_with("HTTP/1.1 407"), "{r}");
        let wrong = format!("CONNECT example.com:443 HTTP/1.1\r\nProxy-Authorization: Basic {}\r\n\r\n", base64(b"voltget:guess"));
        assert!(send(&p, wrong).await.starts_with("HTTP/1.1 407"));
    }

    #[tokio::test]
    async fn local_destinations_are_refused_after_resolution() {
        // A real service on loopback that must stay unreachable.
        let service = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = service.local_addr().unwrap().port();
        let p = PolicyProxy::start(allow_public()).await.unwrap();

        let r = send(&p, format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n{}\r\n", auth(&p))).await;
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        // A name that resolves to loopback is refused the same way.
        let r = send(&p, format!("GET http://localhost:{port}/admin HTTP/1.1\r\nHost: localhost\r\n{}\r\n", auth(&p))).await;
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        assert_eq!(p.refused(), 2);
        // Nothing connected to the service.
        assert!(tokio::time::timeout(Duration::from_millis(300), service.accept()).await.is_err());
    }

    #[tokio::test]
    async fn allowed_destinations_are_relayed_without_the_proxy_credential() {
        let service = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = service.local_addr().unwrap().port();
        // This test's policy allows loopback, to observe what is forwarded.
        let p = PolicyProxy::start(Arc::new(|_| true)).await.unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = service.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await.unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let r = send(&p, format!("GET http://127.0.0.1:{port}/page?x=1 HTTP/1.1\r\nHost: 127.0.0.1\r\n{}Proxy-Connection: keep-alive\r\n\r\n", auth(&p))).await;
        let seen = server.await.unwrap();
        assert!(r.ends_with("ok"), "{r}");
        assert!(seen.starts_with("GET /page?x=1 HTTP/1.1\r\n"), "{seen}");
        assert!(!seen.to_ascii_lowercase().contains("proxy-"), "the credential never reaches the server: {seen}");
    }
}
