// SPDX-License-Identifier: AGPL-3.0-only
//! A small FTP server for tests: passive mode, `REST`, `SIZE`, `MDTM`,
//! `FEAT`, a login or anonymous access, and TLS the way FTP does it —
//! explicit (`AUTH TLS`, then `PBSZ`/`PROT P` for the data) or implicit.
//!
//! It serves files from memory, can throttle the data connection, and can cut
//! the first data connection short, so resume and retry are tested against a
//! server that behaves like the real thing rather than a mock of the client.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

/// How the server does TLS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtpTls {
    None,
    /// `AUTH TLS` offered; a client may use it or not.
    Explicit,
    /// TLS from the first byte.
    Implicit,
}

/// Where the server stops answering, its connections left open: a machine
/// that hung, or a firewall that swallows what follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FtpSilence {
    /// Connected, and not a byte sent: no greeting, or, with
    /// [`FtpTls::Implicit`], no handshake.
    Greeting,
    /// `AUTH TLS` is agreed to and its handshake never answered.
    ControlTls,
    /// `RETR` is never answered.
    Retrieve,
    /// `RETR` is agreed to and the data connection's handshake never
    /// answered.
    DataTls,
    /// The file is sent, and never said to be (`226`).
    Completion,
}

/// What the server serves and how it behaves.
#[derive(Clone)]
pub struct FtpBehaviour {
    pub files: BTreeMap<String, Bytes>,
    /// `None`: anonymous logins are accepted.
    pub login: Option<(String, String)>,
    pub tls: FtpTls,
    pub rest: bool,
    /// Pace the data connection at this many bytes a second.
    pub throttle_bps: Option<u64>,
    /// Close the first data connection after this many bytes, without `226`.
    pub drop_first_after: Option<u64>,
    /// `MDTM` reply for every file.
    pub modified: String,
    /// Answer `EPSV`; without it a client must fall back to `PASV`.
    pub epsv: bool,
    /// Take at most this many sessions at once, answering any more `421`
    /// as servers that limit logins per address do.
    pub max_sessions: Option<usize>,
    /// Fall silent there, from the next command or connection on.
    pub silent_at: Option<FtpSilence>,
}

impl FtpBehaviour {
    pub fn serving(path: &str, body: impl Into<Bytes>) -> Self {
        FtpBehaviour {
            files: BTreeMap::from([(path.to_string(), body.into())]),
            login: None,
            tls: FtpTls::None,
            rest: true,
            throttle_bps: None,
            drop_first_after: None,
            modified: "20260924101500".into(),
            epsv: true,
            max_sessions: None,
            silent_at: None,
        }
    }
}

/// What the server saw.
#[derive(Debug, Default)]
pub struct FtpStats {
    /// Every command, with `PASS` arguments replaced.
    pub commands: Mutex<Vec<String>>,
    /// Offsets `REST` asked for.
    pub rest_offsets: Mutex<Vec<u64>>,
    pub data_connections: AtomicU64,
    pub bytes_sent: AtomicU64,
    /// Whether any data connection was protected.
    pub data_tls: AtomicBool,
    /// Whether any password arrived over an unprotected control connection.
    pub password_in_clear: AtomicBool,
    /// Sessions (control connections) open now, the most at once, and how
    /// many were turned away by `max_sessions`.
    pub open_sessions: AtomicU64,
    pub peak_sessions: AtomicU64,
    pub refused_sessions: AtomicU64,
    /// How many connections it fell silent on (`silent_at`).
    pub silences: AtomicU64,
    dropped: AtomicBool,
}

impl FtpStats {
    pub fn saw(&self, prefix: &str) -> bool {
        self.commands.lock().unwrap().iter().any(|c| c.starts_with(prefix))
    }

    /// How many commands began with `prefix`.
    pub fn count(&self, prefix: &str) -> usize {
        self.commands.lock().unwrap().iter().filter(|c| c.starts_with(prefix)).count()
    }
}

pub struct TestFtp {
    pub port: u16,
    /// The address the control and data connections listen on.
    pub ip: std::net::IpAddr,
    pub stats: Arc<FtpStats>,
    behaviour: Arc<Mutex<FtpBehaviour>>,
    cert_der: Vec<u8>,
    _task: tokio::task::JoinHandle<()>,
}

impl TestFtp {
    pub async fn start(behaviour: FtpBehaviour) -> std::io::Result<Self> {
        Self::start_on(std::net::Ipv4Addr::LOCALHOST.into(), behaviour).await
    }

    /// Listen on `ip` (control and data connections), for a client that
    /// cannot reach loopback: the running desktop app binds every socket to
    /// a real adapter.
    pub async fn start_on(ip: std::net::IpAddr, behaviour: FtpBehaviour) -> std::io::Result<Self> {
        let (cert_der, key_der) = crate::localhost_certificate()?;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(cert_der.clone())],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.into()),
            )
            .map_err(|e| std::io::Error::other(format!("test TLS config: {e}")))?;
        let acceptor = TlsAcceptor::from(Arc::new(cfg));
        let listener = TcpListener::bind((ip, 0)).await?;
        let port = listener.local_addr()?.port();
        let stats = Arc::new(FtpStats::default());
        let behaviour = Arc::new(Mutex::new(behaviour));
        let (s, b) = (stats.clone(), behaviour.clone());
        let task = tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let (s, b, a) = (s.clone(), b.clone(), acceptor.clone());
                tokio::spawn(async move {
                    let max = b.lock().unwrap().max_sessions;
                    let open = s.open_sessions.fetch_add(1, Ordering::Relaxed) + 1;
                    if max.is_some_and(|m| open as usize > m) {
                        s.open_sessions.fetch_sub(1, Ordering::Relaxed);
                        s.refused_sessions.fetch_add(1, Ordering::Relaxed);
                        let mut sock = sock;
                        let _ = sock.write_all(b"421 too many connections from your address\r\n").await;
                        return;
                    }
                    s.peak_sessions.fetch_max(open, Ordering::Relaxed);
                    let _ = session(sock, s.clone(), b, a, ip).await;
                    s.open_sessions.fetch_sub(1, Ordering::Relaxed);
                });
            }
        });
        Ok(TestFtp { port, ip, stats, behaviour, cert_der, _task: task })
    }

    /// The certificate a TLS test must trust.
    pub fn cert_der(&self) -> Vec<u8> {
        self.cert_der.clone()
    }

    pub fn set(&self, f: impl FnOnce(&mut FtpBehaviour)) {
        f(&mut self.behaviour.lock().unwrap())
    }

    /// `ftp://`, `ftpes://` or `ftps://` for `path`, on `localhost` (the name
    /// the certificate carries), with an optional login.
    pub fn url(&self, scheme: &str, path: &str, login: Option<(&str, &str)>) -> String {
        let auth = login.map(|(u, p)| format!("{u}:{p}@")).unwrap_or_default();
        format!("{scheme}://{auth}localhost:{}{path}", self.port)
    }
}

/// Stop listening when the test lets go of the server. A dropped JoinHandle
/// only detaches the task: without this every TestFtp kept its listening
/// socket and its file for the rest of the process (the A12 soak showed one
/// handle and the file's size gained per round).
impl Drop for TestFtp {
    fn drop(&mut self) {
        self._task.abort();
    }
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// Say nothing more, and take whatever comes until the client goes.
async fn silence<R: AsyncRead + Unpin>(io: &mut R, stats: &FtpStats) -> std::io::Result<()> {
    stats.silences.fetch_add(1, Ordering::Relaxed);
    tokio::io::copy(io, &mut tokio::io::sink()).await.map(|_| ())
}

async fn session(
    mut sock: TcpStream,
    stats: Arc<FtpStats>,
    behaviour: Arc<Mutex<FtpBehaviour>>,
    tls: TlsAcceptor,
    ip: std::net::IpAddr,
) -> std::io::Result<()> {
    let b0 = behaviour.lock().unwrap().clone();
    if b0.silent_at == Some(FtpSilence::Greeting) {
        return silence(&mut sock, &stats).await;
    }
    let mut secure = false;
    let mut control: BufReader<Box<dyn Io>> = if b0.tls == FtpTls::Implicit {
        secure = true;
        BufReader::new(Box::new(tls.accept(sock).await?))
    } else {
        BufReader::new(Box::new(sock))
    };
    reply(&mut control, "220 voltget test ftp").await?;
    let mut user: Option<String> = None;
    let mut logged_in = false;
    let mut prot_p = false;
    let mut rest: u64 = 0;
    let mut passive: Option<TcpListener> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if control.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let cmd = line.trim_end_matches(['\r', '\n']).to_string();
        let (verb, arg) = cmd.split_once(' ').map(|(v, a)| (v.to_ascii_uppercase(), a.to_string())).unwrap_or((cmd.to_ascii_uppercase(), String::new()));
        stats.commands.lock().unwrap().push(if verb == "PASS" { "PASS <redacted>".into() } else { cmd.clone() });
        let b = behaviour.lock().unwrap().clone();
        match verb.as_str() {
            "AUTH" if b.tls == FtpTls::Explicit && arg.eq_ignore_ascii_case("TLS") && !secure => {
                reply(&mut control, "234 AUTH TLS ok").await?;
                if b.silent_at == Some(FtpSilence::ControlTls) {
                    return silence(&mut control, &stats).await;
                }
                // Upgrade: the plain stream is the one inside the reader.
                let inner = control.into_inner();
                control = BufReader::new(Box::new(tls.accept(inner).await?));
                secure = true;
            }
            "AUTH" => reply(&mut control, "502 no TLS here").await?,
            "PBSZ" => reply(&mut control, "200 PBSZ=0").await?,
            "PROT" => {
                prot_p = arg.eq_ignore_ascii_case("P");
                reply(&mut control, "200 PROT ok").await?
            }
            "USER" => {
                user = Some(arg);
                reply(&mut control, "331 password please").await?
            }
            "PASS" => {
                if !secure {
                    stats.password_in_clear.store(true, Ordering::Relaxed);
                }
                let ok = match &b.login {
                    None => true,
                    Some((u, p)) => user.as_deref() == Some(u.as_str()) && &arg == p,
                };
                logged_in = ok;
                reply(&mut control, if ok { "230 welcome" } else { "530 login incorrect" }).await?
            }
            "FEAT" => {
                let mut f = String::from("211-Features:\r\n SIZE\r\n MDTM\r\n EPSV\r\n PASV\r\n");
                if b.rest {
                    f.push_str(" REST STREAM\r\n");
                }
                if b.tls == FtpTls::Explicit {
                    f.push_str(" AUTH TLS\r\n PBSZ\r\n PROT\r\n");
                }
                f.push_str("211 End");
                reply(&mut control, &f).await?
            }
            "QUIT" => {
                reply(&mut control, "221 bye").await?;
                return Ok(());
            }
            _ if !logged_in => reply(&mut control, "530 log in first").await?,
            "TYPE" => reply(&mut control, "200 binary").await?,
            "SIZE" => match b.files.get(&arg) {
                Some(f) => reply(&mut control, &format!("213 {}", f.len())).await?,
                None => reply(&mut control, "550 no such file").await?,
            },
            "MDTM" => match b.files.get(&arg) {
                Some(_) => reply(&mut control, &format!("213 {}", b.modified)).await?,
                None => reply(&mut control, "550 no such file").await?,
            },
            "EPSV" if !b.epsv => reply(&mut control, "502 no EPSV").await?,
            "EPSV" | "PASV" => {
                let l = TcpListener::bind((ip, 0)).await?;
                let port = l.local_addr()?.port();
                passive = Some(l);
                if verb == "EPSV" {
                    reply(&mut control, &format!("229 Entering Extended Passive Mode (|||{port}|)")).await?
                } else {
                    // A hostile address on purpose: a client must use the
                    // control connection's host, not this one.
                    reply(&mut control, &format!("227 Entering Passive Mode (10,9,8,7,{},{})", port / 256, port % 256)).await?
                }
            }
            "REST" if b.rest => {
                rest = arg.trim().parse().unwrap_or(0);
                stats.rest_offsets.lock().unwrap().push(rest);
                reply(&mut control, &format!("350 restarting at {rest}")).await?
            }
            "REST" => reply(&mut control, "502 REST not implemented").await?,
            "RETR" if b.silent_at == Some(FtpSilence::Retrieve) => return silence(&mut control, &stats).await,
            "RETR" => {
                let Some(body) = b.files.get(&arg).cloned() else {
                    reply(&mut control, "550 no such file").await?;
                    continue;
                };
                let Some(l) = passive.take() else {
                    reply(&mut control, "425 use PASV first").await?;
                    continue;
                };
                reply(&mut control, "150 opening data connection").await?;
                let (mut sock, _) = tokio::time::timeout(Duration::from_secs(10), l.accept()).await??;
                stats.data_connections.fetch_add(1, Ordering::Relaxed);
                if prot_p && b.silent_at == Some(FtpSilence::DataTls) {
                    return silence(&mut sock, &stats).await;
                }
                let mut data: Box<dyn Io> = if prot_p {
                    stats.data_tls.store(true, Ordering::Relaxed);
                    Box::new(tls.accept(sock).await?)
                } else {
                    Box::new(sock)
                };
                let start = (rest as usize).min(body.len());
                rest = 0;
                let slice = body.slice(start..);
                let cut = b.drop_first_after.filter(|_| !stats.dropped.swap(true, Ordering::Relaxed));
                let mut sent = 0u64;
                let mut ok = true;
                for chunk in slice.chunks(16 * 1024) {
                    if let Some(cut) = cut {
                        if sent >= cut {
                            ok = false;
                            break;
                        }
                    }
                    if data.write_all(chunk).await.is_err() {
                        ok = false;
                        break;
                    }
                    sent += chunk.len() as u64;
                    stats.bytes_sent.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    if let Some(bps) = b.throttle_bps {
                        tokio::time::sleep(Duration::from_secs_f64(chunk.len() as f64 / bps as f64)).await;
                    }
                }
                if ok {
                    let _ = data.shutdown().await;
                    drop(data);
                    if b.silent_at == Some(FtpSilence::Completion) {
                        return silence(&mut control, &stats).await;
                    }
                    reply(&mut control, "226 transfer complete").await?
                } else {
                    // Cut short: the connection just goes away, as a real
                    // dropped link does, and the control connection with it.
                    drop(data);
                    return Ok(());
                }
            }
            _ => reply(&mut control, "502 not implemented").await?,
        }
    }
}

async fn reply(control: &mut BufReader<Box<dyn Io>>, text: &str) -> std::io::Result<()> {
    let io = control.get_mut();
    io.write_all(text.as_bytes()).await?;
    io.write_all(b"\r\n").await?;
    io.flush().await
}
