// SPDX-License-Identifier: AGPL-3.0-only
//! FTP and FTPS: enough of RFC 959 (and 2228, 2389, 2428, 3659, 4217) to
//! download one file well.
//!
//! * `ftp://` is plain FTP. `ftpes://` is explicit TLS (`AUTH TLS`), which
//!   must succeed — VoltGet never falls back to sending a password in the
//!   clear because a server refused TLS. `ftps://` is implicit TLS (port 990).
//!   With TLS the data connection is protected too (`PBSZ 0`, `PROT P`) and
//!   resumes the control connection's TLS session, which servers such as
//!   vsftpd require.
//! * Passive only: `EPSV`, then `PASV`. The address a `PASV` reply names is
//!   ignored and the control connection's host is used, so a server cannot
//!   point the data connection at another machine.
//! * `SIZE` and `MDTM` identify the file; `REST` resumes it.
//! * Every connection — control and data — is made by the download's
//!   adapter (`InterfaceClient::connect_raw`), under the same destination
//!   policy, and through the configured proxy when there is one.
//! * The password is never written to a log, an error or `Debug`.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio_rustls::TlsConnector;

use crate::net::auth::Login;
use crate::net::context::LocalDestinations;
use crate::net::traffic::Socket;
use crate::net::InterfaceClient;
use crate::{Error, Result};

/// The longest line of a reply, and the longest reply of several lines, that
/// is taken from a server.
const MAX_LINE: usize = 8192;
const MAX_REPLY: usize = 64 * 1024;

/// How an FTP URL asks for TLS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtpSecurity {
    Plain,
    /// `AUTH TLS` on the control connection, required.
    Explicit,
    /// TLS from the first byte.
    Implicit,
}

/// An FTP URL, parsed. `Debug` never shows the password.
#[derive(Clone, PartialEq, Eq)]
pub struct FtpUrl {
    pub security: FtpSecurity,
    pub host: String,
    pub port: u16,
    /// The file's path, percent-decoded, starting with `/`.
    pub path: String,
    pub login: Login,
    /// Whether the URL named a user (anything else is anonymous).
    pub named_user: bool,
}

impl std::fmt::Debug for FtpUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FtpUrl")
            .field("security", &self.security)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("path", &self.path)
            .field("user", &self.login.username)
            .finish()
    }
}

/// Whether `url` is one this module downloads.
pub fn is_ftp(url: &str) -> bool {
    let lower = url.trim_start().to_ascii_lowercase();
    lower.starts_with("ftp://") || lower.starts_with("ftps://") || lower.starts_with("ftpes://")
}

fn decode(s: &str) -> Result<String> {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
            match hex {
                Some(v) => {
                    out.push(v);
                    i += 3;
                    continue;
                }
                None => return Err(Error::InvalidUrl("a malformed %-escape in an FTP URL".into())),
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).map_err(|_| Error::InvalidUrl("an FTP URL that is not UTF-8".into()))
}

impl FtpUrl {
    pub fn parse(url: &str) -> Result<Self> {
        let url = url.trim();
        let (scheme, rest) = url.split_once("://").ok_or_else(|| Error::InvalidUrl(redact(url)))?;
        let (security, default_port) = match scheme.to_ascii_lowercase().as_str() {
            "ftp" => (FtpSecurity::Plain, 21),
            "ftpes" => (FtpSecurity::Explicit, 21),
            "ftps" => (FtpSecurity::Implicit, 990),
            other => return Err(Error::UnsupportedScheme(other.to_string())),
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        // `;type=i` and the like are FTP URL parameters, not part of the name.
        let path = path.split(['?', '#']).next().unwrap_or("/");
        let path = path.split(';').next().unwrap_or("/");
        let (userinfo, hostport) = match authority.rfind('@') {
            Some(i) => (Some(&authority[..i]), &authority[i + 1..]),
            None => (None, authority),
        };
        let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
            let end = v6.find(']').ok_or_else(|| Error::InvalidUrl(redact(url)))?;
            let port = v6[end + 1..].strip_prefix(':').map(str::parse).transpose().map_err(|_| Error::InvalidUrl(redact(url)))?;
            (v6[..end].to_string(), port.unwrap_or(default_port))
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), p.parse().map_err(|_| Error::InvalidUrl(redact(url)))?),
                None => (hostport.to_string(), default_port),
            }
        };
        if host.is_empty() {
            return Err(Error::InvalidUrl(redact(url)));
        }
        let path = decode(path)?;
        if path.contains(['\r', '\n', '\0']) || path.ends_with('/') {
            return Err(Error::InvalidUrl("an FTP URL must name a file".into()));
        }
        let (login, named_user) = match userinfo {
            Some(ui) => {
                let (u, p) = ui.split_once(':').unwrap_or((ui, ""));
                let (u, p) = (decode(u)?, decode(p)?);
                if u.contains(['\r', '\n']) || p.contains(['\r', '\n']) {
                    return Err(Error::InvalidUrl("line breaks in an FTP login".into()));
                }
                (Login { username: u, password: p }, true)
            }
            None => (Login { username: "anonymous".into(), password: "anonymous@".into() }, false),
        };
        Ok(FtpUrl { security, host: host.to_ascii_lowercase(), port, path, login, named_user })
    }

    /// The URL without its login: what may be shown and written down.
    pub fn display(&self) -> String {
        let scheme = match self.security {
            FtpSecurity::Plain => "ftp",
            FtpSecurity::Explicit => "ftpes",
            FtpSecurity::Implicit => "ftps",
        };
        let default = matches!((self.security, self.port), (FtpSecurity::Implicit, 990) | (FtpSecurity::Plain | FtpSecurity::Explicit, 21));
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if default {
            format!("{scheme}://{host}{}", self.path)
        } else {
            format!("{scheme}://{host}:{}{}", self.port, self.path)
        }
    }
}

/// An FTP URL with any login taken out, for messages.
pub fn redact(url: &str) -> String {
    match (url.find("://"), url.rfind('@')) {
        (Some(s), Some(at)) if at > s => format!("{}{}", &url[..s + 3], &url[at + 1..]),
        _ => url.to_string(),
    }
}

/// A connection that may or may not be TLS.
enum Stream {
    Plain(Socket),
    Tls(Box<tokio_rustls::client::TlsStream<Socket>>),
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_flush(cx),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// A file's data connection, being read.
pub struct DataStream(Stream);

impl AsyncRead for DataStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

/// What the file is, as the server describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FtpFacts {
    pub size: Option<u64>,
    /// `MDTM`'s `YYYYMMDDHHMMSS[.sss]`, as sent.
    pub modified: Option<String>,
    /// Whether the server answered `REST` in `FEAT`.
    pub rest: bool,
}

/// A logged-in control connection.
pub struct FtpSession {
    url: FtpUrl,
    /// Always present between calls; taken only while TLS is negotiated.
    control: Option<BufReader<Stream>>,
    tls: Option<Arc<ClientConfig>>,
    timeout: Duration,
    features: Vec<String>,
}

fn protocol(msg: impl Into<String>) -> Error {
    Error::Http(format!("FTP: {}", msg.into()))
}

impl FtpSession {
    /// Connect, secure as the URL asks, log in, and switch to binary.
    pub async fn open(client: &InterfaceClient, url: &FtpUrl, local: LocalDestinations, timeout: Duration) -> Result<Self> {
        let tcp = client.connect_raw(&url.host, url.port, local).await?;
        let tls = match url.security {
            FtpSecurity::Plain => None,
            _ => Some(client.plain_tls_config()),
        };
        let stream = match (url.security, &tls) {
            (FtpSecurity::Implicit, Some(cfg)) => Stream::Tls(Box::new(handshake(cfg, &url.host, tcp, timeout).await?)),
            _ => Stream::Plain(tcp),
        };
        let mut s = FtpSession { url: url.clone(), control: Some(BufReader::new(stream)), tls, timeout, features: Vec::new() };
        s.expect(&[220]).await?;
        if url.security == FtpSecurity::Explicit {
            let (code, _) = s.command("AUTH TLS").await?;
            if code != 234 {
                // Refused: the URL asked for TLS, so there is no plain
                // fallback that would send the password in the clear.
                return Err(Error::Tls(format!("the FTP server refused TLS ({code})")));
            }
            let Some(Stream::Plain(tcp)) = s.control.take().map(BufReader::into_inner) else {
                return Err(protocol("TLS negotiated twice"));
            };
            let cfg = s.tls.clone().expect("explicit has a TLS config");
            s.control = Some(BufReader::new(Stream::Tls(Box::new(handshake(&cfg, &url.host, tcp, timeout).await?))));
        }
        if s.tls.is_some() {
            s.expect_cmd("PBSZ 0", &[200]).await?;
            s.expect_cmd("PROT P", &[200]).await?;
        }
        s.login().await?;
        if let Ok((211, text)) = s.command("FEAT").await {
            s.features = text.lines().skip(1).map(|l| l.trim().to_ascii_uppercase()).filter(|l| !l.is_empty() && !l.starts_with("211")).collect();
        }
        s.expect_cmd("TYPE I", &[200]).await?;
        Ok(s)
    }

    async fn login(&mut self) -> Result<()> {
        let user = self.url.login.username.clone();
        let (code, _) = self.command(&format!("USER {user}")).await?;
        let code = match code {
            230 => return Ok(()),
            331 | 332 => {
                let pass = self.url.login.password.clone();
                self.send_secret(&format!("PASS {pass}")).await?;
                self.reply().await?.0
            }
            c => c,
        };
        match code {
            230 | 202 => Ok(()),
            // Not logged in: the user's to fix, not the network's.
            530 | 430 => Err(Error::Status { status: 530, context: "the FTP server refused the login".into() }),
            c => Err(protocol(format!("login answered {c}"))),
        }
    }

    /// What the server says about the file: size, modification time, and
    /// whether it can resume.
    pub async fn facts(&mut self) -> Result<FtpFacts> {
        let path = self.url.path.clone();
        let size = match self.command(&format!("SIZE {path}")).await? {
            (213, t) => t.trim().rsplit(' ').next().and_then(|n| n.trim().parse().ok()),
            (550, _) => return Err(Error::Status { status: 404, context: "the FTP server has no such file".into() }),
            _ => None,
        };
        let modified = match self.command(&format!("MDTM {path}")).await? {
            // `get`: what the server sent may be cut inside a character.
            (213, t) => t.trim().rsplit(' ').next().map(|s| s.trim().to_string()).filter(|s| s.get(..14).is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit()))),
            _ => None,
        };
        let rest = self.features.iter().any(|f| f.starts_with("REST"));
        Ok(FtpFacts { size, modified, rest })
    }

    /// Start sending the file from `offset`. `Err` naming `REST` when the
    /// server cannot resume, so the caller can start again from zero.
    pub async fn retrieve(&mut self, client: &InterfaceClient, local: LocalDestinations, offset: u64) -> Result<DataStream> {
        let port = self.passive().await?;
        let tcp = client.connect_raw(&self.url.host, port, local).await?;
        if offset > 0 {
            let (code, _) = self.command(&format!("REST {offset}")).await?;
            if code != 350 {
                return Err(Error::RangeIgnored);
            }
        }
        let path = self.url.path.clone();
        let (code, text) = self.command(&format!("RETR {path}")).await?;
        match code {
            125 | 150 => {}
            550 => return Err(Error::Status { status: 404, context: "the FTP server has no such file".into() }),
            c => return Err(protocol(format!("RETR answered {c}: {}", first_line(&text)))),
        }
        let data = match &self.tls {
            Some(cfg) => Stream::Tls(Box::new(handshake(cfg, &self.url.host, tcp, self.timeout).await?)),
            None => Stream::Plain(tcp),
        };
        Ok(DataStream(data))
    }

    /// After the data connection ended: the server's word that the file was
    /// sent in full.
    pub async fn finish(&mut self) -> Result<()> {
        let (code, text) = self.reply().await?;
        match code {
            226 | 250 => Ok(()),
            c => Err(protocol(format!("the transfer ended with {c}: {}", first_line(&text)))),
        }
    }

    pub async fn quit(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.command("QUIT")).await;
    }

    /// Enter passive mode; the port to connect to on the control host.
    async fn passive(&mut self) -> Result<u16> {
        if let Ok((229, text)) = self.command("EPSV").await {
            // `229 Entering Extended Passive Mode (|||6446|)`
            if let Some(port) = text.split('|').filter_map(|p| p.parse::<u16>().ok()).next() {
                return Ok(port);
            }
        }
        let (code, text) = self.command("PASV").await?;
        if code != 227 {
            return Err(protocol(format!("passive mode refused ({code})")));
        }
        let inner = text.split_once('(').and_then(|(_, r)| r.split_once(')')).map(|(i, _)| i).unwrap_or(&text);
        // Bytes, all six: anything larger is no address and no port.
        let nums: Vec<u8> = inner.split(',').filter_map(|n| n.trim().parse().ok()).collect();
        if nums.len() != 6 {
            return Err(protocol("a PASV reply that names no port"));
        }
        Ok(u16::from_be_bytes([nums[4], nums[5]]))
    }

    async fn expect(&mut self, codes: &[u16]) -> Result<String> {
        let (code, text) = self.reply().await?;
        if codes.contains(&code) {
            Ok(text)
        } else {
            Err(protocol(format!("expected {codes:?}, got {code}: {}", first_line(&text))))
        }
    }

    async fn expect_cmd(&mut self, cmd: &str, codes: &[u16]) -> Result<String> {
        self.send(cmd).await?;
        self.expect(codes).await
    }

    async fn command(&mut self, cmd: &str) -> Result<(u16, String)> {
        self.send(cmd).await?;
        self.reply().await
    }

    async fn send(&mut self, cmd: &str) -> Result<()> {
        // The user name is half of a credential: logged as a word, not a value.
        let shown = if cmd.get(..5).is_some_and(|c| c.eq_ignore_ascii_case("USER ")) { "USER <redacted>" } else { cmd };
        tracing::debug!(host = %self.url.host, command = %shown, "ftp");
        self.write_line(cmd).await
    }

    /// A command whose argument is a secret: never logged.
    async fn send_secret(&mut self, cmd: &str) -> Result<()> {
        tracing::debug!(host = %self.url.host, "ftp PASS <redacted>");
        self.write_line(cmd).await
    }

    fn ctl(&mut self) -> Result<&mut BufReader<Stream>> {
        self.control.as_mut().ok_or_else(|| protocol("the control connection was lost while securing it"))
    }

    async fn write_line(&mut self, cmd: &str) -> Result<()> {
        let timeout = self.timeout;
        let io = self.ctl()?.get_mut();
        let line = format!("{cmd}\r\n");
        tokio::time::timeout(timeout, async {
            io.write_all(line.as_bytes()).await?;
            io.flush().await
        })
        .await
        .map_err(|_| Error::Timeout(timeout))??;
        Ok(())
    }

    /// One reply, joining a multi-line one.
    async fn reply(&mut self) -> Result<(u16, String)> {
        let timeout = self.timeout;
        let control = self.ctl()?;
        tokio::time::timeout(timeout, async {
            let mut all = String::new();
            let mut raw = Vec::new();
            let mut code: Option<u16> = None;
            loop {
                raw.clear();
                // One byte past the limit and no further: a line without an
                // end never fills memory.
                let n = (&mut *control).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut raw).await?;
                if n == 0 {
                    return Err(protocol("the server closed the control connection"));
                }
                if raw.len() > MAX_LINE || all.len() > MAX_REPLY {
                    return Err(protocol("a reply too long to be an FTP reply"));
                }
                let line = std::str::from_utf8(&raw).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                all.push_str(line);
                let head = line.get(..3).and_then(|c| c.parse::<u16>().ok());
                let sep = line.as_bytes().get(3).copied();
                match (code, head, sep) {
                    (None, Some(c), Some(b' ')) | (None, Some(c), Some(b'\r')) | (None, Some(c), Some(b'\n')) | (None, Some(c), None) => {
                        return Ok((c, all));
                    }
                    (None, Some(c), Some(b'-')) => code = Some(c),
                    (Some(c), Some(h), Some(b' ')) if h == c => return Ok((c, all)),
                    (None, _, _) => return Err(protocol("a reply without a code")),
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| Error::Timeout(timeout))?
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("").trim()
}

/// TLS over `tcp`, waited for as long as a reply is.
async fn handshake(cfg: &Arc<ClientConfig>, host: &str, mut tcp: Socket, timeout: Duration) -> Result<tokio_rustls::client::TlsStream<Socket>> {
    tcp.hello_next();
    let name = ServerName::try_from(host.to_string()).map_err(|_| Error::Tls(format!("invalid server name {host}")))?;
    tokio::time::timeout(timeout, TlsConnector::from(cfg.clone()).connect(name, tcp))
        .await
        .map_err(|_| Error::Timeout(timeout))?
        .map_err(crate::net::certs::handshake_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_parsed_with_their_login_kept_out_of_sight() {
        let u = FtpUrl::parse("ftp://alice:p%40ss@Files.Example:2121/pub/a%20b.iso;type=i").unwrap();
        assert_eq!((u.security, u.host.as_str(), u.port, u.path.as_str()), (FtpSecurity::Plain, "files.example", 2121, "/pub/a b.iso"));
        assert_eq!((u.login.username.as_str(), u.login.password.as_str()), ("alice", "p@ss"));
        assert!(u.named_user);
        assert!(!format!("{u:?}").contains("p@ss"));
        assert_eq!(u.display(), "ftp://files.example:2121/pub/a b.iso");
        assert_eq!(redact("ftp://alice:secret@host/x"), "ftp://host/x");

        let a = FtpUrl::parse("ftps://host/f.bin").unwrap();
        assert_eq!((a.security, a.port, a.login.username.as_str(), a.named_user), (FtpSecurity::Implicit, 990, "anonymous", false));
        assert_eq!(FtpUrl::parse("ftpes://h/x").unwrap().security, FtpSecurity::Explicit);
        assert!(FtpUrl::parse("ftp://host/dir/").is_err(), "a folder is not a file");
        assert!(FtpUrl::parse("ftp://host/a%0d%0aDELE%20x").is_err(), "no command injection through the path");
        assert!(FtpUrl::parse("gopher://host/x").is_err());
        assert!(is_ftp("FTP://x/y") && is_ftp("ftpes://x/y") && !is_ftp("https://x/y"));
    }

    /// A session with a server that says `replies`, whatever it is asked,
    /// and then ends the connection (`closes`) or keeps it open in silence.
    async fn told(replies: &[u8], closes: bool) -> FtpSession {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let replies = replies.to_vec();
        tokio::spawn(async move {
            let _ = server.write_all(&replies).await;
            if closes {
                let _ = server.shutdown().await;
            }
            // Until the client goes: closed with a command unread, the
            // connection would be reset and the replies lost.
            let _ = tokio::io::copy(&mut server, &mut tokio::io::sink()).await;
        });
        let socket = Socket::new(client, Arc::default(), Duration::ZERO);
        FtpSession {
            url: FtpUrl::parse("ftp://host/f.bin").unwrap(),
            control: Some(BufReader::new(Stream::Plain(socket))),
            tls: None,
            timeout: Duration::from_secs(5),
            features: Vec::new(),
        }
    }

    /// A-08: a date reply with a character of several bytes across its 14th
    /// byte was cut inside that character, which ends the program where a
    /// panic aborts (Android) and leaves the download stuck where it does
    /// not (the desktop). It is a date the server did not give, no more.
    #[tokio::test]
    async fn a_malformed_date_reply_is_no_date_and_never_a_panic() {
        for (reply, date) in [
            ("213 20260924101500", Some("20260924101500")),
            ("213 20260924101500.123", Some("20260924101500.123")),
            ("213 modified 20260924101500", Some("20260924101500")),
            // Two, three and four bytes across the 14th.
            ("213 2026092410150\u{e9}", None),
            ("213 202609241015\u{20ac}0", None),
            ("213 20260924101\u{1f600}", None),
            // Digits, but not ASCII ones.
            ("213 \u{662}\u{660}\u{662}\u{666}\u{660}\u{669}\u{662}\u{664}", None),
            ("213 \u{e9}", None),
            ("213 2026", None),
            ("213 2026-09-24T10:15:00", None),
            ("213 ", None),
            ("213", None),
            ("550 no such command", None),
        ] {
            let mut s = told(format!("213 5\r\n{reply}\r\n").as_bytes(), true).await;
            let facts = s.facts().await.unwrap_or_else(|e| panic!("{reply:?}: {e}"));
            assert_eq!((facts.size, facts.modified.as_deref()), (Some(5), date), "{reply:?}");
        }
    }

    #[tokio::test]
    async fn a_malformed_size_reply_is_no_size() {
        for (reply, size) in [
            ("213 1048576", Some(1_048_576)),
            ("213 18446744073709551615", Some(u64::MAX)),
            ("213 18446744073709551616", None),
            ("213 99999999999999999999999999999999999999", None),
            ("213 -5", None),
            ("213 5\u{e9}", None),
            ("213 \u{665}", None),
            ("213 five", None),
            ("500 what?", None),
        ] {
            let mut s = told(format!("{reply}\r\n213 20260924101500\r\n").as_bytes(), true).await;
            let facts = s.facts().await.unwrap_or_else(|e| panic!("{reply:?}: {e}"));
            assert_eq!(facts.size, size, "{reply:?}");
        }
    }

    /// A-08: the two halves of a `PASV` port are bytes. Larger ones went past
    /// the end of a 16-bit port: a panic in a debug build, another port in a
    /// release one.
    #[tokio::test]
    async fn a_malformed_passive_reply_names_no_port_and_never_a_panic() {
        for (replies, port) in [
            ("229 Entering Extended Passive Mode (|||6446|)\r\n", Some(6446)),
            // An EPSV reply that names none: PASV is asked.
            ("229 ok\r\n227 Entering Passive Mode (10,9,8,7,1,2)\r\n", Some(258)),
            ("229 (|||70000|)\r\n227 (10,9,8,7,255,255)\r\n", Some(65535)),
            ("229 (|\u{e9}|\u{20ac}|\u{1f600}|)\r\n227 (10,9,8,7,0,21)\r\n", Some(21)),
            ("502 no\r\n227 (10,9,8,7,256,0)\r\n", None),
            ("502 no\r\n227 (10,9,8,7,999,1)\r\n", None),
            ("502 no\r\n227 (10,9,8,7,65535,65535)\r\n", None),
            ("502 no\r\n227 (10,9,8,7,99999999999999999999,1)\r\n", None),
            ("502 no\r\n227 (10,9,8,7,-1,1)\r\n", None),
            ("502 no\r\n227 (10,9,8,7,1)\r\n", None),
            ("502 no\r\n227 (\u{e9},\u{20ac},\u{1f600},,,)\r\n", None),
            ("502 no\r\n227 )(\r\n", None),
            ("502 no\r\n227\r\n", None),
            ("502 no\r\n500 no\r\n", None),
        ] {
            let mut s = told(replies.as_bytes(), true).await;
            assert_eq!(s.passive().await.ok(), port, "{replies:?}");
        }
    }

    #[tokio::test]
    async fn a_malformed_reply_is_an_error_and_never_a_panic() {
        let cases: &[(&[u8], Option<u16>)] = &[
            (b"220 hello\r\n", Some(220)),
            (b"220\r\n", Some(220)),
            (b"220-a\r\nb\r\n\xe2\x82\xac\xe2\x82\xac\r\n220 c\r\n", Some(220)),
            // Nothing, an empty line, no code, a code cut by a character.
            (b"", None),
            (b"\r\n", None),
            (b"hello\r\n", None),
            (b"\xc3\xa9\r\n", None),
            (b"\xe2\x82\xac\r\n", None),
            (b"22\xc3\xa9 hello\r\n", None),
            (b"220\xc3\xa9 hello\r\n", None),
            (b"99999 hello\r\n", None),
            // Not UTF-8 at all.
            (b"220 \xff\xfe\r\n", None),
            // A reply of several lines that never ends.
            (b"220-a\r\n220-b\r\n", None),
        ];
        for (reply, code) in cases {
            let mut s = told(reply, true).await;
            assert_eq!(s.reply().await.ok().map(|(c, _)| c), *code, "{:?}", String::from_utf8_lossy(reply));
        }
    }

    /// A-08: the limit on a line holds while the line arrives. It was looked
    /// at once the line had ended, so a server that never ends one filled
    /// memory for as long as a reply is waited for. Here it stops short of
    /// the end and says nothing more: refused at the limit, not at the time
    /// limit.
    #[tokio::test]
    async fn a_line_without_an_end_is_refused_at_the_limit() {
        let endless = [&b"220 "[..], &[b'a'; 64 * 1024]].concat();
        let many = b"220-a line\r\n".repeat(8 * 1024);
        for (what, reply) in [("one line", endless), ("many lines", many)] {
            let mut s = told(&reply, false).await;
            let e = s.reply().await.expect_err(what);
            assert!(matches!(&e, Error::Http(why) if why.contains("too long")), "{what}: {e}");
        }
        // The longest line there may be, its end included.
        let longest = [&b"220 "[..], &[b'a'; 8192 - 6], b"\r\n"].concat();
        assert_eq!(told(&longest, false).await.reply().await.unwrap().0, 220);
    }
}
