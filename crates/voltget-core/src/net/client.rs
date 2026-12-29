// SPDX-License-Identifier: AGPL-3.0-only
//! Per-interface HTTP client with a private connection pool.
//!
//! # Why the pool is not shared
//!
//! The requirement is that a connection created for Wi-Fi is never reused by an
//! Ethernet worker. Configuring a shared pool to respect that is possible but
//! fragile — the invariant lives in configuration, and a future refactor can
//! silently break it while every test still passes.
//!
//! Instead each [`InterfaceClient`] owns its connections outright. There is no
//! global pool to leak across adapters: a connection is only reachable from the
//! client that created it, and that client is bound to exactly one adapter.
//! Cross-interface reuse is not prevented by a check, it is unrepresentable.
//!
//! # HTTP/2 and multi-link
//!
//! HTTP/2 multiplexes many streams over **one** TCP connection, which means one
//! network path. Streams are therefore useful for concurrency *within* a link
//! and do nothing for aggregation *across* links. Each interface gets its own
//! TCP connection (and so its own H2 session) — the protocol version is an
//! optimisation inside a link, never a substitute for a second link.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response, Uri};
use http_body_util::Full;
use hyper::body::Incoming;
use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use tokio::net::TcpStream;

use crate::net::traffic::{Due, Meter, Socket, UdpMeter};
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;

use crate::interfaces::NetInterface;
use crate::net::bind::{connect_pinned, verify_binding, BindingProof};
use crate::net::eyeballs;
use crate::net::steer;
use crate::net::context::LocalDestinations;
use crate::net::proxy::{check_target, open_tunnel, tunnel_addresses_on, Proxy, RouteRef};
use crate::net::quic::{self, H3Body, H3Sender, ResponseBody};
use crate::net::upload::{ReqBody, UploadBody};
use crate::{Error, Result};

/// HTTP/2 flow control, per stream and per connection: what a TCP receive
/// window holds at its usual autotuned largest on Windows.
///
/// A window caps a connection at one window per round trip. hyper's defaults
/// (2 MiB a stream, 5 MiB a connection) made that 8 MB/s at 250 ms, under
/// what TCP alone reaches: measured on a 100 MB/s line 250 ms away, 32 %
/// fewer bytes in the first 5 s than HTTP/1.1 and 90 % of the file 0.7 s
/// later; with this window, no different from HTTP/1.1 (Advanced A,
/// `docs/PERFORMANCE.md`). A connection carries one transfer at a time, so
/// the connection window is the stream's: a disk that stops reading leaves
/// at most this much buffered, as the socket would for HTTP/1.1.
const H2_WINDOW: u32 = 16 * 1024 * 1024;

/// A request extension: the pooled connection to send it on when that one
/// is ready ([`BindingProof::connection_id`]), else the pool's usual choice.
/// A download's worker names the connection its previous request ran on
/// (78): the straggler rule judges an idle worker by its own last rate
/// ([`crate::scheduler::ledger::SplitTerms::thief_own`]), which is that
/// connection's, and over a host's spread addresses another idle connection
/// may be one at a tenth of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreferConnection(pub u64);

/// Identifies an origin for pooling purposes. The destination policy is part
/// of the key, so a connection opened for a download that may reach local
/// addresses is never reused by one that may not. So is the Windows identity
/// a connection may be authenticated as (`auth`, never a password): a
/// connection authenticated for one identity is never handed to a request
/// for another, nor to one that carries none.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct OriginKey {
    scheme: String,
    host: String,
    port: u16,
    local: LocalDestinations,
    auth: Option<String>,
}

impl OriginKey {
    fn from_uri(uri: &Uri) -> Result<Self> {
        let scheme = uri
            .scheme_str()
            .ok_or_else(|| Error::InvalidUrl(uri.to_string()))?
            .to_ascii_lowercase();
        let port = uri.port_u16().unwrap_or(match scheme.as_str() {
            "https" => 443,
            "http" => 80,
            other => return Err(Error::UnsupportedScheme(other.to_string())),
        });
        let host = uri
            .host()
            .ok_or_else(|| Error::InvalidUrl(uri.to_string()))?
            .to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(Error::UnsupportedScheme(scheme));
        }
        Ok(Self {
            scheme,
            host,
            port,
            local: LocalDestinations::Allow,
            auth: None,
        })
    }

    fn is_tls(&self) -> bool {
        self.scheme == "https"
    }
}

/// Which HTTP version a live connection negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpVersion {
    Http1,
    Http2,
    /// Over QUIC ([`crate::net::quic`]).
    Http3,
}

enum Sender {
    H1(hyper::client::conn::http1::SendRequest<ReqBody>),
    H2(hyper::client::conn::http2::SendRequest<ReqBody>),
    H3 { send: H3Sender, quic: quinn::Connection },
}

/// One live connection, owned by exactly one interface's client.
struct PooledConn {
    /// The task driving the connection. Aborting it closes the socket, even
    /// with a write blocked on a peer that stopped reading; over HTTP/2 it is
    /// hyper's dispatcher, and the socket's own task is the connection's
    /// [`Spawned`] (see [`InterfaceClient::close_connections`]).
    driver: tokio::task::AbortHandle,
    sender: Sender,
    proof: Arc<BindingProof>,
    established: Instant,
    version: HttpVersion,
    /// Response bodies still being read from this connection.
    bodies: Arc<AtomicU64>,
    /// When the last body on it ended ([`mono_nanos`]), or when it was made.
    last_end: Arc<AtomicU64>,
    /// The client's count of bodies in flight, shared.
    streaming: Arc<AtomicU64>,
    /// This connection passed a Windows integrated handshake (for the
    /// identity in its pool key).
    authenticated: bool,
    /// The TLS channel's `tls-server-end-point` data, for binding a Windows
    /// handshake to it (Extended Protection). `None` for plain HTTP.
    channel_binding: Option<Vec<u8>>,
    /// Requests this connection has carried, for diagnostics
    /// ([`BoundResponse::request_on_connection`]).
    served: u64,
    /// A connection to a proxy that takes plain-HTTP requests as they are
    /// (ENG-053): requests keep their absolute form and carry the proxy's
    /// sign-in. `None` for every other connection.
    forward: Option<Arc<Proxy>>,
    /// Bytes read from its transport, below TLS ([`CountedIo`]).
    rx: Arc<AtomicU64>,
    /// `rx` (plus one) when a response on it was last left before its end
    /// ([`BodyInFlight::note_cut`]); zero when none waits to be measured.
    cut_mark: Arc<AtomicU64>,
    /// Where a measured cut is counted: its client's ([`CutMeter`]).
    meter: Option<Arc<CutMeter>>,
    /// What its socket still expects when it closes ([`crate::net::traffic`]).
    due: Arc<Due>,
}

impl Drop for PooledConn {
    fn drop(&mut self) {
        self.settle_cut();
    }
}

/// HTTP/2 responses cut short and measured on one client's connections, and
/// the bytes those connections received past the cuts
/// ([`InterfaceClient::cut_overshoot`]).
#[derive(Debug, Default)]
struct CutMeter {
    cuts: AtomicU64,
    bytes: AtomicU64,
}

impl PooledConn {
    /// quinn's stable id for the QUIC connection, when this is HTTP/3.
    fn quic_id(&self) -> Option<u64> {
        match &self.sender {
            Sender::H3 { quic, .. } => Some(quic.stable_id() as u64),
            _ => None,
        }
    }

    /// Whether a request sent now would go out immediately.
    ///
    /// An HTTP/1 connection whose previous response body is still streaming is
    /// alive but busy: `ready()` on it waits until that body ends. Handing such
    /// a connection to a second worker queued the worker behind someone else's
    /// transfer — for as long as `request_timeout` if that body had stalled.
    fn is_ready(&self) -> bool {
        let idle = self.bodies.load(Ordering::Acquire) == 0;
        match &self.sender {
            Sender::H1(s) => s.is_ready() && idle,
            Sender::H2(s) => s.is_ready() && idle,
            Sender::H3 { quic, .. } => quic.close_reason().is_none() && idle,
        }
    }

    /// Whether a request can be handed to this connection now; for an
    /// upload, checked before its body is, which is never sent twice.
    async fn ready(&mut self) -> bool {
        match &mut self.sender {
            Sender::H1(s) => s.ready().await.is_ok(),
            Sender::H2(s) => s.ready().await.is_ok(),
            Sender::H3 { quic, .. } => quic.close_reason().is_none(),
        }
    }

    fn body_started(&self) -> BodyInFlight {
        self.bodies.fetch_add(1, Ordering::AcqRel);
        self.streaming.fetch_add(1, Ordering::AcqRel);
        // Only HTTP/2 goes on after a cut: an HTTP/1.1 response left before
        // its end closes its connection, and HTTP/3 has no shared transport
        // to read the rest from.
        let cut = (self.version == HttpVersion::Http2).then(|| (self.rx.clone(), self.cut_mark.clone()));
        BodyInFlight { bodies: self.bodies.clone(), last_end: self.last_end.clone(), streaming: self.streaming.clone(), upload: None, cut }
    }

    /// What arrived since a response on this connection was cut (c14). At
    /// the next response's head that is what the cut threw away: on HTTP/2
    /// everything the origin had sent of the cut response came before it on
    /// the one TCP stream (read with the head, it may include the start of
    /// the next body, a read or two). Without one, what had arrived by then.
    fn take_cut_overshoot(&self) -> Option<u64> {
        let mark = self.cut_mark.swap(0, Ordering::AcqRel);
        (mark > 0).then(|| self.rx.load(Ordering::Acquire).saturating_sub(mark - 1))
    }

    /// Count a cut waiting to be measured on this connection: at its next
    /// response's head, or, if it carries none, when it is let go or its
    /// client's meter is read (what arrived by then).
    fn settle_cut(&self) -> Option<u64> {
        let bytes = self.take_cut_overshoot()?;
        if let Some(m) = &self.meter {
            m.cuts.fetch_add(1, Ordering::Relaxed);
            m.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
        Some(bytes)
    }

    /// Idle, with nothing streaming, for longer than `limit`.
    fn idle_for(&self, now: u64, limit: Duration) -> bool {
        self.bodies.load(Ordering::Acquire) == 0
            && now.saturating_sub(self.last_end.load(Ordering::Acquire)) > limit.as_nanos() as u64
    }

    fn is_alive(&self) -> bool {
        match &self.sender {
            Sender::H1(s) => !s.is_closed(),
            Sender::H2(s) => !s.is_closed(),
            Sender::H3 { quic, .. } => quic.close_reason().is_none(),
        }
    }

    fn is_reusable(&self, max_age: Duration) -> bool {
        self.is_alive() && self.established.elapsed() < max_age
    }

    /// Alive, and refused only for its age.
    fn is_aged(&self, max_age: Duration) -> bool {
        self.is_alive() && self.established.elapsed() >= max_age
    }
}

/// Tunables for one interface's client.
#[derive(Debug, Clone, PartialEq)]
pub struct ClientConfigOpts {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    /// Never reuse a connection older than this: a backstop, not a rotation.
    /// A connection that keeps completing responses is proven alive by each
    /// one. A closed one is seen as closed, an idle one is retired after
    /// `idle_timeout`, and a silent one fails its request's timeouts, so age
    /// adds nothing for a working connection. Measured at the earlier 120 s:
    /// a 160 s download retired every one of its connections once (19 per
    /// download), each costing its next request a new handshake and slow
    /// start (+28 ms mean request turnaround), for no gain.
    pub max_connection_age: Duration,
    /// Idle connections kept per origin.
    pub max_idle_per_origin: usize,
    /// A warm connection unused for this long is closed. Long enough that a
    /// level lowered for a moment can rise again on the same connections
    /// (no DNS, TCP or TLS again); short enough that connections the level no
    /// longer needs are not held open on the origin for the rest of a long
    /// download. Most origins close idle keep-alive connections themselves
    /// after 5 to 75 s; a connection they closed is never reused.
    pub idle_timeout: Duration,
    /// Reach origins through this proxy. See [`crate::net::proxy`].
    pub proxy: Option<Arc<Proxy>>,
    /// Decide the proxy host by host instead: every connection, to whatever
    /// host a redirect or a mirror leads, asks it. When set, `proxy` is not
    /// used for connections (it stays what was decided for the first
    /// address, for whatever reads it).
    pub proxy_route: Option<RouteRef>,
    /// Use HTTP/3 where an HTTPS origin offers it (`Alt-Svc`), falling back
    /// to TCP when QUIC cannot be reached; never through a proxy. See
    /// [`crate::net::quic`].
    pub http3: bool,
    /// Where what its connections take from the network is counted besides
    /// [`InterfaceClient::traffic`]: a download's book, over all its runs.
    pub traffic: crate::net::traffic::BookRef,
}

impl Default for ClientConfigOpts {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(15),
            request_timeout: Duration::from_secs(60),
            max_connection_age: Duration::from_secs(30 * 60),
            // As many as Volt Boost may run on one link. The list also holds
            // connections still streaming a body, so a cap of 4 meant that at
            // 16 connections twelve were dropped after one request and every
            // later lease paid a fresh TCP and TLS handshake (measured: 64
            // connections opened for 70 requests at a fixed 16).
            max_idle_per_origin: crate::scheduler::boost::ConnectionLimits::HARD_MAX,
            idle_timeout: Duration::from_secs(15),
            proxy: None,
            proxy_route: None,
            http3: false,
            traffic: crate::net::traffic::BookRef::default(),
        }
    }
}

/// A response plus the evidence of which adapter carried it.
pub struct BoundResponse {
    pub response: Response<ResponseBody>,
    pub proof: Arc<BindingProof>,
    pub version: HttpVersion,
    /// Which request on its connection this was: 1 for a connection's first,
    /// more for one reused. With `proof.connection_id`, the evidence that two
    /// requests shared a transport.
    pub request_on_connection: u64,
    /// The QUIC connection that carried it (quinn's stable id for it), when
    /// it went over HTTP/3 (ENG-047).
    pub quic_id: Option<u64>,
    /// Marks the connection busy until this is dropped. Callers move
    /// `response` out and leave this in place, so it lives exactly as long as
    /// the scope that reads the body.
    pub busy: BodyInFlight,
}

/// A response body still being read from a pooled connection.
///
/// While one exists the connection is not handed to anyone else. HTTP/1 gets
/// that for free — its sender is not ready until the body ends — but an
/// HTTP/2 sender is ready as soon as a stream slot is free, so without this a
/// second Volt Boost slot would ride the first one's session: two "connections"
/// that are really two streams sharing one TCP congestion window. Measured
/// before the fix: 8 concurrent requests over 4 TCP connections.
#[derive(Debug)]
pub struct BodyInFlight {
    bodies: Arc<AtomicU64>,
    last_end: Arc<AtomicU64>,
    streaming: Arc<AtomicU64>,
    /// An upload answered before it had sent its whole body (a refusal):
    /// once the answer has been read, the rest is not sent and the
    /// connection closes.
    upload: Option<UploadStop>,
    /// HTTP/2: the connection's transport count and its cut mark.
    cut: Option<(Arc<AtomicU64>, Arc<AtomicU64>)>,
}

impl BodyInFlight {
    /// The reader leaves this response before its end (a split's seam, a
    /// connection stood down): what its connection receives from here until
    /// its next response's head is measured as the cut's cost
    /// ([`InterfaceClient::cut_overshoot`]). Nothing on HTTP/1.1 or HTTP/3.
    pub fn note_cut(&self) {
        if let Some((rx, mark)) = &self.cut {
            mark.store(rx.load(Ordering::Acquire) + 1, Ordering::Release);
        }
    }
}

impl Drop for BodyInFlight {
    fn drop(&mut self) {
        if let Some(stop) = &self.upload {
            stop.fire();
        }
        self.last_end.store(mono_nanos(), Ordering::Release);
        self.bodies.fetch_sub(1, Ordering::AcqRel);
        self.streaming.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A QUIC handshake to the first of `addrs` that answers, raced Happy
/// Eyeballs style (RFC 8305): the next address is tried
/// [`quic::H3_ADDRESS_STAGGER`] after the last one started, or at once
/// when it failed, and the first to complete wins; the others are dropped.
/// An origin's addresses do not all answer QUIC alike — on V2's S5 path the
/// first one or two resolved for `dl.google.com` never answered over UDP
/// while the third did at once — and RC1 tried them one after another, 3 s
/// each.
///
/// Every attempt has an endpoint (UDP socket) of its own, bound and pinned
/// to the adapter as TCP sockets are, and the connection keeps it: each
/// QUIC connection is then its own UDP flow, with its own receive buffer,
/// as each TCP connection is. On V2's S5 path, with every connection on one
/// socket, no new handshake completed once eight connections were
/// streaming.
async fn quic_handshake(iface: Arc<NetInterface>, config: quinn::ClientConfig, host: String, addrs: Vec<SocketAddr>, traffic: Arc<Meter>) -> Result<QuicHandshake> {
    let mut queue: std::collections::VecDeque<SocketAddr> = addrs.into();
    let mut attempts: tokio::task::JoinSet<Result<QuicHandshake>> = tokio::task::JoinSet::new();
    let mut last_err: Option<Error> = None;
    let mut next_start = tokio::time::Instant::now();
    loop {
        if (attempts.is_empty() || tokio::time::Instant::now() >= next_start) && !queue.is_empty() {
            let dest = queue.pop_front().expect("not empty");
            attempts.spawn(quic_attempt(iface.clone(), config.clone(), host.clone(), dest, traffic.clone()));
            next_start = tokio::time::Instant::now() + quic::H3_ADDRESS_STAGGER;
            continue;
        }
        if attempts.is_empty() {
            return Err(last_err.unwrap_or_else(|| Error::NoUsableInterface(format!("adapter {} cannot reach {host} over QUIC", iface.name))));
        }
        tokio::select! {
            done = attempts.join_next() => match done {
                Some(Ok(Ok(hs))) => return Ok(hs),
                Some(Ok(Err(e))) => {
                    last_err = Some(e);
                    next_start = tokio::time::Instant::now();
                }
                Some(Err(e)) => last_err = Some(Error::Other(format!("QUIC handshake task: {e}"))),
                None => {}
            },
            _ = tokio::time::sleep_until(next_start), if !queue.is_empty() => {}
        }
    }
}

/// One QUIC handshake to `dest`, from a socket of its own.
async fn quic_attempt(iface: Arc<NetInterface>, config: quinn::ClientConfig, host: String, dest: SocketAddr, traffic: Arc<Meter>) -> Result<QuicHandshake> {
    let (socket, source, unicast) = quic::bound_udp_socket(&iface, &dest)?;
    let runtime = Arc::new(quinn::TokioRuntime);
    let socket = Arc::new(UdpMeter::new(quinn::Runtime::wrap_udp_socket(&*runtime, socket)?, traffic, dest));
    let endpoint = quinn::Endpoint::new_with_abstract_socket(quinn::EndpointConfig::default(), None, socket.clone(), runtime)?;
    let local = endpoint.local_addr()?;
    let quic = endpoint
        .connect_with(config, dest, &host)
        .map_err(|e| Error::Http(format!("QUIC: {e}")))?
        .await
        .map_err(|e| Error::Http(format!("QUIC: {e}")))?;
    socket.connected(quic.rtt());
    Ok(QuicHandshake { quic, due: socket.due(), dest, source, unicast, local, took: Duration::ZERO })
}

/// Nanoseconds on a monotonic clock shared by every client, for connection
/// idle times kept in atomics.
fn mono_nanos() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// A TCP connection made by one attempt, before its binding is verified.
struct TcpAttempt {
    connection_id: u64,
    stream: TcpStream,
    requested_source: std::net::IpAddr,
    unicast_applied: bool,
    /// How long it took to connect.
    took: Duration,
}

/// HTTP client pinned to one network adapter.
pub struct InterfaceClient {
    iface: Arc<NetInterface>,
    tls: Arc<ClientConfig>,
    /// The same trust, offering only HTTP/1.1: for connections that may
    /// carry Windows integrated authentication, which Windows does not do
    /// over HTTP/2.
    tls_h1: Arc<ClientConfig>,
    /// Origins known to challenge with `Negotiate` or `NTLM` (keyed without
    /// an identity): a request carrying one then uses the identity's own
    /// connections, and a new one authenticates with its first request
    /// instead of first being refused.
    integrated: std::sync::Mutex<HashMap<OriginKey, crate::net::sspi::Package>>,
    opts: ClientConfigOpts,
    idle: Mutex<HashMap<OriginKey, Vec<PooledConn>>>,
    /// Connections in the pool, streaming or not.
    pooled: AtomicU64,
    /// Response bodies in flight on this client's connections.
    streaming: Arc<AtomicU64>,
    /// Warm connections closed for sitting unused past `idle_timeout`.
    retired_idle: AtomicU64,
    /// Live connections not reused because they reached
    /// `max_connection_age`. Diagnostics.
    retired_aged: AtomicU64,
    conn_counter: Arc<AtomicU64>,
    /// Requests sent, over new and reused connections alike.
    requests: AtomicU64,
    /// TCP connections this client opened.
    opened: AtomicU64,
    /// Connections whose driver task is still running. A connection counts
    /// until its socket is closed, however it ended.
    open: Arc<AtomicU64>,
    /// Binding proofs for every connection this client opened, for diagnostics.
    proofs: Mutex<Vec<Arc<BindingProof>>>,
    /// This adapter's QUIC client settings, made when first needed. Each
    /// QUIC connection has its own endpoint (UDP socket): see
    /// [`quic_handshake`].
    quic: std::sync::Mutex<Option<quinn::ClientConfig>>,
    /// Per origin: how its QUIC handshakes have gone. See [`H3Origin`].
    h3_origins: std::sync::Mutex<HashMap<OriginKey, H3Origin>>,
    /// QUIC connections this client opened (also in `opened`).
    opened_h3: AtomicU64,
    /// HTTP/2 responses cut short and measured ([`Self::cut_overshoot`]).
    cut_meter: Arc<CutMeter>,
    /// Every connection this client opened that may still be running: what
    /// [`Self::close_connections`] aborts.
    drivers: std::sync::Mutex<Vec<Driver>>,
    /// Which of a host's addresses its connections go to (77, [`steer`]).
    steer: steer::Steer,
    /// What its connections took from the network, at the socket (104).
    traffic: Arc<Meter>,
}

/// One connection's driver task, and its QUIC connection for HTTP/3 (whose
/// socket the driver does not own).
struct Driver {
    task: tokio::task::AbortHandle,
    quic: Option<quinn::Connection>,
    /// HTTP/2: the tasks hyper spawned for the connection, the one that owns
    /// the socket among them (77).
    spawned: Option<Spawned>,
    /// Set before the connection is closed for a Pause: its socket's close
    /// is then abortive ([`CountedIo`]).
    kill: Option<Arc<AtomicBool>>,
}

impl Driver {
    fn new(task: &tokio::task::AbortHandle) -> Self {
        Self { task: task.clone(), quic: None, spawned: None, kill: None }
    }

    /// Nothing of the connection is running any more.
    fn is_finished(&self) -> bool {
        self.task.is_finished() && self.spawned.as_ref().is_none_or(Spawned::is_finished)
    }
}

/// hyper's executor for one HTTP/2 connection, keeping a handle on every task
/// it spawns (77).
///
/// hyper 1.x runs an HTTP/2 connection as two tasks: the dispatcher
/// (`http2::Connection`, which [`InterfaceClient::handshake_h2`] spawns as the
/// connection's driver) and the task that owns the socket (its `ConnTask`),
/// which hyper spawns on this executor, with one more for each response
/// waiting for its head. Aborting the dispatcher lets the socket close only
/// once h2 finds no stream and no handle left on it, gracefully; aborting
/// these closes it at once.
#[derive(Clone, Default)]
struct Spawned(Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>>);

impl Spawned {
    fn is_finished(&self) -> bool {
        self.0.lock().unwrap().iter().all(|t| t.is_finished())
    }

    fn abort(&self) {
        for t in self.0.lock().unwrap().drain(..) {
            t.abort();
        }
    }
}

impl<F> hyper::rt::Executor<F> for Spawned
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    fn execute(&self, fut: F) {
        let task = tokio::spawn(fut).abort_handle();
        let mut tasks = self.0.lock().unwrap();
        tasks.retain(|t| !t.is_finished());
        tasks.push(task);
    }
}

/// A QUIC connection whose handshake completed, not yet carrying HTTP/3.
struct QuicHandshake {
    quic: quinn::Connection,
    due: Arc<Due>,
    dest: SocketAddr,
    source: std::net::IpAddr,
    unicast: bool,
    local: SocketAddr,
    /// From the start of the handshake to its end.
    took: Duration,
}

type Handshake = tokio::task::JoinHandle<Result<QuicHandshake>>;

/// How an origin's QUIC handshakes have gone on this adapter (RC2).
#[derive(Default)]
struct H3Origin {
    /// Handshakes carrying on in the background: those whose connections
    /// outlasted their head start (each of those went over TCP), or one
    /// started by a later request while `slow`. The next connection adopts
    /// one once it is made; a failure gives HTTP/3 up for the origin. While
    /// one runs, no other is started.
    probes: Vec<Handshake>,
    /// A handshake outlasted its head start: new connections stop waiting
    /// for QUIC. Requests go on over warm TCP while one handshake at a time
    /// is made in the background and adopted, so the download moves to
    /// HTTP/3 a connection at a time, as fast as handshakes complete.
    /// Cleared once a handshake completes within the head start again.
    slow: bool,
    /// How long the last TCP and TLS setup to the origin took: the measure
    /// a QUIC handshake's head start is taken from.
    tcp_setup: Option<Duration>,
}

/// The most background QUIC handshakes kept for one origin.
const MAX_PARKED_HANDSHAKES: usize = 16;

/// What became of an origin's background QUIC handshake.
enum Probe {
    None,
    Running,
    /// Finished, taken out of its slot: awaiting it returns at once.
    Done(Handshake),
}

impl InterfaceClient {
    pub fn new(
        iface: Arc<NetInterface>,
        tls: Arc<ClientConfig>,
        opts: ClientConfigOpts,
        conn_counter: Arc<AtomicU64>,
    ) -> Self {
        let tls_h1 = {
            let mut c = (*tls).clone();
            c.alpn_protocols = vec![b"http/1.1".to_vec()];
            Arc::new(c)
        };
        let traffic = Arc::<Meter>::default();
        if let Some(book) = &opts.traffic.0 {
            book.open(&iface.name, &traffic);
        }
        Self {
            iface,
            tls,
            tls_h1,
            integrated: std::sync::Mutex::new(HashMap::new()),
            opts,
            idle: Mutex::new(HashMap::new()),
            pooled: AtomicU64::new(0),
            streaming: Arc::new(AtomicU64::new(0)),
            retired_idle: AtomicU64::new(0),
            retired_aged: AtomicU64::new(0),
            conn_counter,
            requests: AtomicU64::new(0),
            opened: AtomicU64::new(0),
            open: Arc::new(AtomicU64::new(0)),
            proofs: Mutex::new(Vec::new()),
            quic: std::sync::Mutex::default(),
            h3_origins: std::sync::Mutex::default(),
            opened_h3: AtomicU64::new(0),
            cut_meter: Arc::default(),
            drivers: std::sync::Mutex::default(),
            steer: steer::Steer::default(),
            traffic,
        }
    }

    /// What this client's connections have taken from the network so far, at
    /// the socket: every byte, read by someone or not (104).
    pub fn traffic(&self) -> crate::net::traffic::Traffic {
        self.traffic.traffic()
    }

    /// Count what this client has taken and takes in `book` too: a client
    /// made before its download, which it now carries.
    pub fn count_in(&self, book: &crate::net::traffic::Book) {
        book.open(&self.iface.name, &self.traffic);
    }

    /// Remember a connection's driver for [`Self::close_connections`],
    /// forgetting those that have ended.
    fn track(&self, driver: Driver) {
        let mut d = self.drivers.lock().unwrap();
        d.retain(|d| !d.is_finished());
        d.push(driver);
    }

    /// Close every connection this client opened, now (c17, a user's
    /// Pause or cancel). Dropping a response only resets its stream: over
    /// HTTP/2 the connection stays open, and what the origin had already
    /// written to it keeps arriving and is read and thrown away until the
    /// session lets its connections go. Aborting the tasks that own the
    /// sockets closes them instead: over HTTP/1.1 the driver, over HTTP/2
    /// the task hyper spawned for the socket ([`Spawned`]; c17 aborted only
    /// the dispatcher, after which the socket closed when h2 found nothing
    /// left on it, 77). The close is abortive (an RST, [`CountedIo`]): the
    /// peer stops at once and discards what it still held, and what was
    /// already on its way is refused instead of read. Only for a run whose
    /// workers have stopped: a response still being read would end in an
    /// error.
    pub fn close_connections(&self) -> usize {
        let drivers = std::mem::take(&mut *self.drivers.lock().unwrap());
        let mut closed = 0;
        for d in drivers {
            if !d.is_finished() {
                closed += 1;
            }
            if let Some(kill) = &d.kill {
                kill.store(true, Ordering::Release);
            }
            d.task.abort();
            if let Some(s) = &d.spawned {
                s.abort();
            }
            if let Some(q) = d.quic {
                q.close(0u32.into(), b"cancelled");
            }
        }
        closed
    }

    pub fn interface(&self) -> &NetInterface {
        &self.iface
    }

    /// Live count of this client's open connections.
    ///
    /// Shared rather than read through the client, so an observer can watch
    /// connections close without keeping the client — and its idle pool —
    /// alive.
    pub fn open_connections(&self) -> Arc<AtomicU64> {
        self.open.clone()
    }

    /// Requests this client has sent. Against the connections it opened
    /// ([`Self::binding_proofs`]), this is connection reuse.
    pub fn requests_sent(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    /// Connections this client has opened (TCP, and QUIC for HTTP/3),
    /// whatever they were for.
    /// Connections open and ready for a request with nothing streaming on
    /// them: capacity kept warm for the level to rise again. Physical
    /// connections, as opposed to the transfers Volt Boost counts.
    pub fn warm_connections(&self) -> u64 {
        self.pooled.load(Ordering::Relaxed).saturating_sub(self.streaming.load(Ordering::Relaxed))
    }

    /// Warm connections closed because nothing needed them for
    /// `idle_timeout`.
    pub fn retired_idle(&self) -> u64 {
        self.retired_idle.load(Ordering::Relaxed)
    }

    /// Live connections not reused because they reached
    /// `max_connection_age`: each one costs the next request a new handshake.
    pub fn retired_aged(&self) -> u64 {
        self.retired_aged.load(Ordering::Relaxed)
    }

    pub fn connections_opened(&self) -> u64 {
        self.opened.load(Ordering::Relaxed)
    }

    /// Address spreading (77, [`steer`]): a validator holds the file's
    /// identity at `uri`, whose probe was answered from `anchor`; the host's
    /// connections may spread over its addresses.
    pub fn spread_from(&self, uri: &Uri, anchor: SocketAddr) {
        if let Ok(key) = OriginKey::from_uri(uri) {
            self.steer.spread_from(&key.host, key.port, anchor);
        }
    }

    /// Address spreading (77, [`steer::Steer::withdrawn`]): a 2xx for `uri`
    /// from `dest` did not carry the file's validator. True: not the
    /// probe's address of a spread host, the part is to be asked for again
    /// (and the host is pinned to the probe's address); false: as before.
    pub fn spread_withdrawn(&self, uri: &Uri, dest: SocketAddr) -> bool {
        OriginKey::from_uri(uri).is_ok_and(|key| self.steer.withdrawn(&key.host, key.port, dest))
    }

    /// Of [`Self::connections_opened`], those over QUIC (HTTP/3).
    pub fn http3_connections_opened(&self) -> u64 {
        self.opened_h3.load(Ordering::Relaxed)
    }

    /// HTTP/2 responses cut short ([`BodyInFlight::note_cut`]) and measured,
    /// and the bytes their connections received after each cut, up to the
    /// next response's head: what the origins had already sent past the
    /// cuts, thrown away (c14). Measured, where `in_flight_estimate` prices a
    /// cut at a link's rate times its latency. A cut whose connection carries
    /// no other request is measured when the connection is let go, or here,
    /// with what had arrived by then.
    /// [`Self::cut_overshoot`] as far as it is settled, without settling
    /// anything (c16): what the download reads while it runs, where a cut on
    /// an idle connection may still be receiving what it threw away.
    pub fn cut_overshoot_settled(&self) -> (u64, u64) {
        (self.cut_meter.cuts.load(Ordering::Relaxed), self.cut_meter.bytes.load(Ordering::Relaxed))
    }

    pub fn cut_overshoot(&self) -> (u64, u64) {
        if let Ok(idle) = self.idle.try_lock() {
            for conn in idle.values().flatten() {
                conn.settle_cut();
            }
        }
        (self.cut_meter.cuts.load(Ordering::Relaxed), self.cut_meter.bytes.load(Ordering::Relaxed))
    }

    /// Every binding proof this client has produced.
    pub async fn binding_proofs(&self) -> Vec<Arc<BindingProof>> {
        self.proofs.lock().await.clone()
    }

    /// Send a request over this adapter.
    ///
    /// The returned [`BoundResponse`] carries the binding proof, so the caller
    /// can attribute bytes to an adapter on evidence rather than assumption.
    ///
    /// A request carrying [`ConnectionAuth`](crate::net::context::ConnectionAuth)
    /// whose origin challenges with `Negotiate` or `NTLM` is answered here,
    /// every leg on the same connection (see [`crate::net::sspi`]); the
    /// response returned is the one to the authenticated request, or the
    /// origin's last refusal.
    pub async fn send(&self, req: Request<Full<Bytes>>) -> Result<BoundResponse> {
        self.send_unless(req, &|| false).await
    }

    /// [`Self::send`], unless `stopped` says so by the time a connection is
    /// ready to carry the request: then [`Error::Cancelled`], and nothing
    /// was sent (77). A new connection takes its TCP, TLS and HTTP/2
    /// handshakes, a few round trips, to open; a Pause in the meantime used
    /// to let it send its request anyway (`h2_fixture` `pause-h2-ramp-0`:
    /// 28-29 requests reached the origin after the cancel, the last 160-166
    /// ms after it).
    pub async fn send_unless(&self, req: Request<Full<Bytes>>, stopped: &(dyn Fn() -> bool + Sync)) -> Result<BoundResponse> {
        let mut key = OriginKey::from_uri(req.uri())?;
        key.local = req.extensions().get::<LocalDestinations>().copied().unwrap_or_default();
        let auth = req.extensions().get::<crate::net::context::ConnectionAuth>().cloned();
        self.requests.fetch_add(1, Ordering::Relaxed);

        // An identity changes nothing until the origin asks for Windows
        // sign-in: the request goes over the ordinary pool, HTTP/2 included.
        // Once it has asked, requests carrying the identity use connections
        // of their own (HTTP/1.1, pooled under the identity).
        let known = auth.as_ref().and_then(|_| self.integrated.lock().unwrap().get(&key).copied());
        let signed = |a: &crate::net::context::ConnectionAuth| OriginKey { auth: Some(a.identity.pool_key()), ..key.clone() };
        let (pool, conn, response) = match (&auth, known) {
            // A connection not yet authenticated authenticates with this very
            // request; an authenticated one sends it plain.
            (Some(a), Some(package)) => {
                let pool = signed(a);
                let conn = match self.take_idle(&pool).await {
                    Some(c) => c,
                    None => self.connect(&pool).await?,
                };
                if stopped() {
                    return Err(Error::Cancelled);
                }
                let (conn, response) = if conn.authenticated {
                    let (conn, response) = self.exchange_on(&pool, conn, req.clone()).await?;
                    self.answer_integrated(&pool, conn, &req, Some(response), a, package).await?
                } else {
                    self.answer_integrated(&pool, conn, &req, None, a, package).await?
                };
                (pool, conn, response)
            }
            _ => {
                let (conn, response) = self.exchange(&key, req.clone(), stopped).await?;
                let offered = match &auth {
                    Some(_) if response.status() == http::StatusCode::UNAUTHORIZED => {
                        crate::net::sspi::offered(www_authenticate(&response)).map(|(p, _)| p)
                    }
                    _ => None,
                };
                match (&auth, offered) {
                    (Some(a), Some(package)) => {
                        let pool = signed(a);
                        self.integrated.lock().unwrap().insert(key.clone(), package);
                        let (conn, response) = if conn.version == HttpVersion::Http1 {
                            // The challenge came on HTTP/1.1: the handshake
                            // continues on that connection, which then
                            // belongs to the identity's pool.
                            self.answer_integrated(&pool, conn, &req, Some(response), a, package).await?
                        } else {
                            // Not over HTTP/2: the ordinary connection goes
                            // back to its pool, and a connection of the
                            // identity's own signs in from its first request.
                            drop(response);
                            self.put_idle(&key, conn).await;
                            let fresh = self.connect(&pool).await?;
                            self.answer_integrated(&pool, fresh, &req, None, a, package).await?
                        };
                        (pool, conn, response)
                    }
                    _ => (key.clone(), conn, response),
                }
            }
        };
        // What an HTTPS origin says about HTTP/3, from a verified TCP
        // connection: used by the next connection made to it.
        if self.opts.http3 && pool.is_tls() && conn.version != HttpVersion::Http3 {
            let values = response.headers().get_all(http::header::ALT_SVC).iter().filter_map(|v| v.to_str().ok());
            quic::note_alt_svc(&pool.host, pool.port, values, Instant::now());
        }
        let mut conn = conn;
        conn.served += 1;
        let request_on_connection = conn.served;
        let proof = conn.proof.clone();
        if pool.auth.is_none() {
            self.steer.answered(&pool.host, pool.port, response.status().as_u16());
        }
        let version = conn.version;
        let quic_id = conn.quic_id();
        if version == HttpVersion::Http3 {
            tracing::debug!(connection_id = proof.connection_id, quic_id, request_on_connection, "HTTP/3 request");
        }
        let busy = conn.body_started();
        self.put_idle(&pool, conn).await;
        Ok(BoundResponse {
            response,
            proof,
            version,
            request_on_connection,
            quic_id,
            busy,
        })
    }

    /// Send on a warm connection if one is ready, else on a fresh one;
    /// neither once `stopped` says so ([`Self::send_unless`]).
    async fn exchange(&self, key: &OriginKey, req: Request<Full<Bytes>>, stopped: &(dyn Fn() -> bool + Sync)) -> Result<(PooledConn, Response<ResponseBody>)> {
        if stopped() {
            return Err(Error::Cancelled);
        }
        // QUIC slow to answer here: the next handshake goes on in the
        // background while this request takes a warm connection.
        if self.wants_h3(key) {
            self.keep_probing_while_slow(key);
        }
        // Try a warm connection first; fall through to a fresh one if the
        // pooled sender turns out to be dead.
        let prefer = req.extensions().get::<PreferConnection>().map(|p| p.0);
        if let Some(mut conn) = self.take_idle_preferring(key, prefer).await {
            match self.dispatch(&mut conn, req.clone()).await {
                Ok(response) => return Ok((conn, response)),
                Err(e) => {
                    tracing::debug!(
                        adapter = %self.iface.name,
                        error = %e,
                        "pooled connection failed; opening a fresh one"
                    );
                }
            }
        }
        let mut conn = self.connect(key).await?;
        // Opened for nothing: dropped unused, and closed with the rest.
        if stopped() {
            return Err(Error::Cancelled);
        }
        let response = self.dispatch(&mut conn, req).await?;
        Ok((conn, response))
    }

    /// Send on `conn`, or on a fresh connection if it turns out to be dead.
    async fn exchange_on(&self, key: &OriginKey, mut conn: PooledConn, req: Request<Full<Bytes>>) -> Result<(PooledConn, Response<ResponseBody>)> {
        match self.dispatch(&mut conn, req.clone()).await {
            Ok(response) => Ok((conn, response)),
            Err(_) => {
                let mut conn = self.connect(key).await?;
                let response = self.dispatch(&mut conn, req).await?;
                Ok((conn, response))
            }
        }
    }

    /// Answer the origin's `Negotiate` or `NTLM` challenge for `req`, every
    /// leg on one connection. `refused` is the response that challenged
    /// (`None` to authenticate straight away, the origin being known to
    /// want it). Returns the connection and the response to the
    /// authenticated request, or the origin's last refusal (a 401 the caller
    /// treats as any refused login).
    async fn answer_integrated(
        &self,
        key: &OriginKey,
        mut conn: PooledConn,
        req: &Request<Full<Bytes>>,
        refused: Option<Response<ResponseBody>>,
        auth: &crate::net::context::ConnectionAuth,
        package: crate::net::sspi::Package,
    ) -> Result<(PooledConn, Response<ResponseBody>)> {
        use crate::net::sspi::{authorization, offered, Handshake, Step};
        const MAX_LEGS: usize = 4;
        if let Some(r) = refused {
            if r.status() != http::StatusCode::UNAUTHORIZED {
                return Ok((conn, r));
            }
            // The challenge's body must be read before the connection can
            // carry the next leg.
            if !drain(r, self.opts.request_timeout).await || !conn.is_reusable(self.opts.max_connection_age) {
                conn = self.connect(key).await?;
            }
        }
        conn.authenticated = false;
        let host = key.host.clone();
        let identity = auth.identity.clone();
        let binding = conn.channel_binding.clone();
        // SSPI may talk to a domain controller (Kerberos): off the reactor.
        let (mut handshake, mut step) = tokio::task::spawn_blocking(move || {
            let mut h = Handshake::new(package, &host, &identity, binding)?;
            let s = h.step(None)?;
            Ok::<_, Error>((h, s))
        })
        .await
        .map_err(|e| Error::Other(format!("Windows sign-in task failed: {e}")))??;
        for _ in 0..MAX_LEGS {
            let token = match step {
                Step::Send(t) => t,
                Step::Done => return Err(Error::Http("Windows sign-in finished without a token to send".into())),
            };
            let mut leg = req.clone();
            let mut value = http::HeaderValue::from_str(&authorization(package, &token)).map_err(|e| Error::Http(e.to_string()))?;
            value.set_sensitive(true);
            leg.headers_mut().insert(http::header::AUTHORIZATION, value);
            let response = self.dispatch(&mut conn, leg).await?;
            let answered = offered(www_authenticate(&response));
            if response.status() != http::StatusCode::UNAUTHORIZED {
                conn.authenticated = true;
                // A last token is the server proving itself (Kerberos mutual
                // authentication); Windows checks it, and a bad one is
                // logged: the response itself came over the same connection.
                let mechanism = match answered {
                    Some((_, Some(t))) => {
                        let checked = tokio::task::spawn_blocking(move || {
                            let verified = handshake.step(Some(&t)).is_ok();
                            (verified, handshake.mechanism())
                        })
                        .await;
                        match checked {
                            Ok((true, m)) => m,
                            Ok((false, m)) => {
                                tracing::warn!(host = %key.host, "the server's final Windows sign-in token did not verify");
                                m
                            }
                            Err(_) => crate::net::sspi::Mechanism::Unknown,
                        }
                    }
                    _ => handshake.mechanism(),
                };
                // What Negotiate became (Kerberos or NTLM inside SPNEGO): the
                // record a real domain's sign-in is checked against.
                tracing::info!(
                    host = %key.host,
                    port = key.port,
                    scheme = package.scheme(),
                    mechanism = mechanism.name(),
                    "Windows sign-in accepted"
                );
                return Ok((conn, response));
            }
            // Refused outright (a plain challenge again): the answer is 401.
            let Some((_, Some(server))) = answered else {
                tracing::info!(
                    host = %key.host,
                    port = key.port,
                    scheme = package.scheme(),
                    mechanism = handshake.mechanism().name(),
                    "Windows sign-in was refused"
                );
                return Ok((conn, response));
            };
            if !drain(response, self.opts.request_timeout).await || !conn.is_reusable(self.opts.max_connection_age) {
                return Err(Error::Http("the server closed the connection in the middle of Windows sign-in".into()));
            }
            let (h, s) = tokio::task::spawn_blocking(move || {
                let s = handshake.step(Some(&server));
                (handshake, s)
            })
            .await
            .map_err(|e| Error::Other(format!("Windows sign-in task failed: {e}")))?;
            handshake = h;
            step = s?;
        }
        Err(Error::Http("Windows sign-in took too many steps".into()))
    }

    async fn dispatch(
        &self,
        conn: &mut PooledConn,
        req: Request<Full<Bytes>>,
    ) -> Result<Response<ResponseBody>> {
        let response = match tokio::time::timeout(self.opts.request_timeout, exchange_once(conn, req.map(ReqBody::Full))).await {
            Ok(r) => r,
            Err(_) => Err(Error::Timeout(self.opts.request_timeout)),
        };
        if response.is_ok() {
            if let Some(bytes) = conn.settle_cut() {
                tracing::debug!(connection_id = conn.proof.connection_id, bytes, "a cut response's connection received this much past the cut");
            }
        }
        response
    }

    /// Send an upload over this adapter: a request whose body
    /// ([`UploadBody`]) is read from a file as the connection takes it.
    ///
    /// Unlike [`Self::send`], the request goes out once. A warm connection is
    /// used only if it is ready before the body is handed over; once it has
    /// been, a failure is the caller's to retry, from the file. Windows
    /// integrated sign-in is refused: its handshake sends the request again.
    ///
    /// `request_timeout` limits how long the body may go without moving, then
    /// how long its answer may take; a large file is not cut off for being
    /// large. The body's cancel flag stops body and request together. An
    /// answer that comes before the whole body (a refusal) stops the rest of
    /// it once the answer has been read, and that connection is not reused.
    pub async fn send_upload(&self, req: Request<UploadBody>) -> Result<BoundResponse> {
        if req.extensions().get::<crate::net::context::ConnectionAuth>().is_some() {
            return Err(Error::Http("Windows sign-in cannot carry an upload: its handshake would send the body again".into()));
        }
        let mut key = OriginKey::from_uri(req.uri())?;
        key.local = req.extensions().get::<LocalDestinations>().copied().unwrap_or_default();
        self.requests.fetch_add(1, Ordering::Relaxed);
        let (len, sent, cancel) = (req.body().len(), req.body().sent(), req.body().cancel_flag());
        let flag = req.body().abort_flag();

        let mut conn = match self.take_idle(&key).await {
            Some(mut c) => match c.ready().await {
                true => c,
                false => self.connect(&key).await?,
            },
            None => self.connect(&key).await?,
        };
        let stop = StopOnDrop(Some(UploadStop { flag, driver: Some(conn.driver.clone()) }));
        let limit = self.opts.request_timeout;
        let response = {
            let work = exchange_once(&mut conn, req.map(ReqBody::Upload));
            tokio::pin!(work);
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            let (mut seen, mut moved) = (0, Instant::now());
            loop {
                tokio::select! {
                    r = &mut work => break r?,
                    _ = tick.tick() => {
                        if cancel.load(Ordering::Acquire) {
                            return Err(Error::Cancelled);
                        }
                        let now = sent.load(Ordering::Relaxed);
                        if now != seen {
                            (seen, moved) = (now, Instant::now());
                        } else if moved.elapsed() > limit {
                            return Err(if now < len { Error::Stalled(limit) } else { Error::Timeout(limit) });
                        }
                    }
                }
            }
        };
        let whole = sent.load(Ordering::Relaxed) >= len;
        conn.served += 1;
        let request_on_connection = conn.served;
        let (proof, version, quic_id) = (conn.proof.clone(), conn.version, conn.quic_id());
        let mut busy = conn.body_started();
        let stop = stop.disarm();
        if whole {
            // Sent whole and answered: an ordinary connection again.
            self.put_idle(&key, conn).await;
        } else {
            busy.upload = stop;
        }
        Ok(BoundResponse { response, proof, version, request_on_connection, quic_id, busy })
    }

    /// HTTP/3 is on, the origin offers it, it has not failed on this
    /// adapter lately, and nothing (a proxy, Windows sign-in) rules it out.
    fn wants_h3(&self, key: &OriginKey) -> bool {
        self.opts.http3
            && key.is_tls()
            && key.auth.is_none()
            && !self.opts.proxy.as_ref().is_some_and(|p| !p.bypasses(&key.host))
            // Not known without asking the route, off the async threads:
            // QUIC never goes through a proxy, so it is not offered at all.
            && self.opts.proxy_route.is_none()
            && quic::h3_port(self.iface.id, &key.host, key.port, Instant::now()).is_some()
    }

    async fn take_idle(&self, key: &OriginKey) -> Option<PooledConn> {
        self.take_idle_preferring(key, None).await
    }

    /// [`Self::take_idle`], `prefer` ([`PreferConnection`]) first where it
    /// is ready.
    async fn take_idle_preferring(&self, key: &OriginKey, prefer: Option<u64>) -> Option<PooledConn> {
        // Where HTTP/3 is wanted, warm TCP connections are passed over (they
        // age out) so the download moves to QUIC as one. Not while QUIC is
        // slow to answer here: then warm TCP connections carry on, rather
        // than every request opening a new one, except when a handshake
        // made in the background is waiting to be adopted.
        let h3_only = self.wants_h3(key) && self.h3_passes_over_tcp(key);
        let mut idle = self.idle.lock().await;
        let taken = (|| {
            let list = idle.get_mut(key)?;
            // Dropping a dead, aged or long-idle connection closes it.
            let now = mono_nanos();
            let before = list.len();
            let aged = list.iter().filter(|c| c.is_aged(self.opts.max_connection_age)).count();
            list.retain(|c| c.is_reusable(self.opts.max_connection_age) && !c.idle_for(now, self.opts.idle_timeout));
            self.retired_aged.fetch_add(aged as u64, Ordering::Relaxed);
            self.retired_idle.fetch_add((before - list.len()).saturating_sub(aged) as u64, Ordering::Relaxed);
            // Address spreading (77, [`steer`]): a host pinned to its probe's
            // address closes its idle connections elsewhere, so the request
            // goes there on a new one.
            let keep = if key.auth.is_none() && !h3_only { self.steer.keep(&key.host, key.port) } else { None };
            if let Some(keep) = &keep {
                list.retain(|c| !c.is_ready() || c.version == HttpVersion::Http3 || keep.contains(&c.proof.dest));
            }
            // Busy connections stay pooled: they become reusable when their
            // body ends. Of the ready ones, the one asked for, else the most
            // recently used: the connections a lowered level no longer needs
            // then sit unused and age out, instead of every one of them
            // staying warm by taking turns.
            let usable = |c: &PooledConn| c.is_ready() && (!h3_only || c.version == HttpVersion::Http3);
            let ready = prefer
                .and_then(|id| list.iter().position(|c| usable(c) && c.proof.connection_id == id))
                .or_else(|| {
                    list.iter()
                        .enumerate()
                        .filter(|(_, c)| usable(c))
                        .max_by_key(|(_, c)| c.last_end.load(Ordering::Acquire))
                        .map(|(i, _)| i)
                });
            // What the pool held and why nothing was taken (W2, PB-8 diagnosis).
            tracing::debug!(adapter = %self.iface.name, host = %key.host, port = key.port, pooled = before, kept = list.len(), ready = ready.is_some(), busy = list.iter().filter(|c| !c.is_ready()).count(), h3_only, "pool checkout");
            let ready = ready?;
            Some(list.swap_remove(ready))
        })();
        self.pooled.store(idle.values().map(|l| l.len() as u64).sum(), Ordering::Relaxed);
        taken
    }

    async fn put_idle(&self, key: &OriginKey, conn: PooledConn) {
        tracing::debug!(adapter = %self.iface.name, host = %key.host, port = key.port, reusable = conn.is_reusable(self.opts.max_connection_age), "pool put");
        if !conn.is_reusable(self.opts.max_connection_age) {
            if conn.is_aged(self.opts.max_connection_age) {
                self.retired_aged.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
        let mut idle = self.idle.lock().await;
        let list = idle.entry(key.clone()).or_default();
        if list.len() < self.opts.max_idle_per_origin {
            list.push(conn);
        }
        self.pooled.store(idle.values().map(|l| l.len() as u64).sum(), Ordering::Relaxed);
    }

    /// A plain TCP stream to `host:port` from this adapter, for a protocol
    /// that is not HTTP (FTP's control and data connections): the same
    /// binding, binding proof and destination policy as an HTTP connection,
    /// and through the configured proxy when there is one — never around it.
    pub async fn connect_raw(&self, host: &str, port: u16, local: LocalDestinations) -> Result<Socket> {
        // Asked about as the same host over http: Windows' resolver answers
        // only http and https.
        if let Some(proxy) = self.proxy_for(false, host, port).await? {
            check_target(host, local)?;
            // A raw stream (FTP's) cannot carry the TLS an HTTPS proxy is
            // reached over; refused rather than sent around the proxy.
            if proxy.kind == crate::net::proxy::ProxyKind::Https {
                return Err(Error::Proxy("an FTP download cannot go through an HTTPS proxy".into()));
            }
            let proxy_addrs = resolve_on(&self.iface, &proxy.host, proxy.port).await?;
            let proxy_ips: Vec<std::net::IpAddr> = proxy_addrs.iter().map(|a| a.ip()).collect();
            // A proxy on this computer is asked for the addresses the policy
            // was judged on, never the name (F23; `net::proxy`).
            let targets = tunnel_hosts(host, tunnel_addresses_on(&proxy, &proxy_ips, host, port, local, Some(&self.iface)).await?);
            let mut last_err = None;
            'proxy: for dest in proxy_addrs {
                if self.iface.source_for(&dest.ip()).is_none() {
                    continue;
                }
                for target in &targets {
                    // A proxy that asked how to be answered and closed the
                    // connection is answered on one fresh connection (SEC-15).
                    let asked_before = crate::net::proxy::has_asked(&proxy);
                    let mut again = !asked_before;
                    let mut reached = false;
                    loop {
                        let attempt = async {
                            let (mut stream, _proof) = self.dial(dest).await?;
                            reached = true;
                            let asked = Instant::now();
                            open_tunnel(&mut stream, &proxy, target, port, self.opts.connect_timeout).await?;
                            stream.relayed(asked.elapsed());
                            Ok::<_, Error>(stream)
                        };
                        match attempt.await {
                            Ok(s) => return Ok(s),
                            Err(e @ (Error::ProxyAuth | Error::BlockedDestination(_))) => return Err(e),
                            Err(_) if again && crate::net::proxy::has_asked(&proxy) => again = false,
                            Err(e) => {
                                last_err = Some(e);
                                break;
                            }
                        }
                    }
                    // This address of the proxy cannot be reached: the next
                    // one, not the next destination through it.
                    if !reached {
                        continue 'proxy;
                    }
                }
            }
            return Err(last_err.unwrap_or_else(|| Error::NoUsableInterface(format!("adapter {} cannot reach the proxy", self.iface.name))));
        }
        let addrs: Vec<SocketAddr> = resolve_on(&self.iface, host, port).await?.into_iter().filter(|a| local.permits(a.ip())).collect();
        if addrs.is_empty() {
            return Err(Error::BlockedDestination(host.to_string()));
        }
        // Raced as an HTTP connection's addresses are (ENG-048).
        let candidates: Vec<SocketAddr> = addrs.into_iter().filter(|a| self.iface.source_for(&a.ip()).is_some()).collect();
        let mut pending = eyeballs::order(self.iface.id, host, port, candidates);
        let mut last_err = None;
        while !pending.is_empty() {
            let won = match self.race_tcp(pending.clone()).await {
                Ok(won) => won,
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            };
            pending.retain(|a| *a != won.addr && !won.failed.contains(a));
            let dest = won.addr;
            match self.bound(won.value, dest).await {
                Ok((stream, _proof)) => {
                    eyeballs::note_connected(self.iface.id, host, port, dest);
                    return Ok(stream);
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| Error::NoUsableInterface(format!("adapter {} cannot reach {host}:{port}", self.iface.name))))
    }

    /// The proxy a connection to `host:port` goes through, or `None` for
    /// direct: the route's answer for this host when there is a route, else
    /// the one proxy unless its bypass list names the host.
    async fn proxy_for(&self, tls: bool, host: &str, port: u16) -> Result<Option<Arc<Proxy>>> {
        let Some(route) = self.opts.proxy_route.clone() else {
            return Ok(self.opts.proxy.clone().filter(|p| !p.bypasses(host)));
        };
        let (scheme, target) = (if tls { "https" } else { "http" }, host.to_string());
        tokio::task::spawn_blocking(move || route.0.route(scheme, &target, port))
            .await
            .map_err(|e| Error::Proxy(e.to_string()))?
            .map_err(Error::Proxy)
    }

    /// The TLS settings for a protocol that is not HTTP: the same trust, and
    /// the same session cache (FTP servers expect the data connection to
    /// resume the control connection's session), without offering HTTP in
    /// ALPN.
    pub fn plain_tls_config(&self) -> Arc<ClientConfig> {
        let mut c = (*self.tls).clone();
        c.alpn_protocols.clear();
        Arc::new(c)
    }

    /// The connect timeout this client uses.
    pub fn connect_timeout(&self) -> std::time::Duration {
        self.opts.connect_timeout
    }

    /// Open a fresh connection pinned to this adapter.
    async fn connect(&self, key: &OriginKey) -> Result<PooledConn> {
        // A host the user listed as bypassed is reached directly; nothing
        // else is ever sent around a configured proxy.
        if let Some(proxy) = self.proxy_for(key.is_tls(), &key.host, key.port).await? {
            // A PAC list is tried in its order when a proxy cannot be reached
            // or cannot open the tunnel (ENG-053); a refused sign-in or a
            // destination this download may not reach ends it.
            let mut hop = proxy;
            loop {
                let err = match self.connect_via_proxy(key, &hop).await {
                    Ok(conn) => return Ok(conn),
                    Err(e @ (Error::ProxyAuth | Error::BlockedDestination(_))) => return Err(e),
                    Err(e) => e,
                };
                match hop.fallback() {
                    Some(crate::net::proxy::Fallback::Proxy(next)) => {
                        tracing::info!(adapter = %self.iface.name, error = %err, "a proxy of the list failed; trying the next one");
                        hop = next.clone();
                    }
                    Some(crate::net::proxy::Fallback::Direct) => {
                        tracing::info!(adapter = %self.iface.name, error = %err, "the proxies of the list failed; going direct, as the list allows");
                        break;
                    }
                    None => return Err(err),
                }
            }
        }
        if self.wants_h3(key) {
            if let Some(port) = quic::h3_port(self.iface.id, &key.host, key.port, Instant::now()) {
                if let Some(conn) = self.connect_h3(key, port).await {
                    return Ok(conn);
                }
            }
        }
        let addrs = resolve_on(&self.iface, &key.host, key.port).await?;
        // Checked after resolution, on the address actually dialled: a name or
        // a redirect cannot smuggle a request to this machine.
        let addrs: Vec<SocketAddr> = addrs.into_iter().filter(|a| key.local.permits(a.ip())).collect();
        if addrs.is_empty() {
            return Err(Error::BlockedDestination(key.host.clone()));
        }

        // Address families this adapter cannot source are skipped; the rest
        // race, staggered (Happy Eyeballs v2, ENG-048). Only TCP races: TLS
        // and the HTTP handshake run on the winner, and should those fail,
        // the addresses not yet tried race again.
        let candidates: Vec<SocketAddr> = addrs.into_iter().filter(|a| self.iface.source_for(&a.ip()).is_some()).collect();
        let mut pending = eyeballs::order(self.iface.id, &key.host, key.port, candidates);
        // Address spreading (77, [`steer`]): the answer's address with the
        // fewest connections is tried first, swapped with the first of its
        // family so the families still alternate; Happy Eyeballs still races
        // the rest.
        let steered = key.auth.is_none();
        let pick = if steered { self.steer.choose(&key.host, key.port, &pending).map(|p| p.first) } else { None };
        if let Some(i) = pick.and_then(|p| pending.iter().position(|a| *a == p)) {
            pending.swap(0, i);
        }
        let mut last_err: Option<Error> = None;
        while !pending.is_empty() {
            let setup = Instant::now();
            let won = match self.race_tcp(pending.clone()).await {
                Ok(won) => won,
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            };
            pending.retain(|a| *a != won.addr && !won.failed.contains(a));
            let dest = won.addr;
            let connected = match self.bound(won.value, dest).await {
                Ok((stream, proof)) => self.finish(key, stream, proof).await,
                Err(e) => Err(e),
            };
            match connected {
                Ok(conn) => {
                    // Happy Eyeballs' memory is the process's, shared with
                    // downloads that are not spread: an address a spread
                    // connection was sent to does not become theirs.
                    if pick.is_none() {
                        eyeballs::note_connected(self.iface.id, &key.host, key.port, dest);
                    }
                    if steered {
                        self.steer.connected(&key.host, key.port, pick, dest);
                    }
                    if key.is_tls() {
                        self.h3_origins.lock().unwrap().entry(key.clone()).or_default().tcp_setup = Some(setup.elapsed());
                    }
                    return Ok(conn);
                }
                Err(e) => {
                    tracing::debug!(
                        adapter = %self.iface.name,
                        %dest,
                        error = %e,
                        "connect attempt failed"
                    );
                    last_err = Some(e);
                }
            }
        }
        if let Some(p) = pick {
            self.steer.missed(&key.host, key.port, p);
        }
        Err(last_err.unwrap_or_else(|| {
            Error::NoUsableInterface(format!(
                "adapter {} cannot reach {}:{}",
                self.iface.name, key.host, key.port
            ))
        }))
    }

    /// Through the proxy: the adapter connects to the proxy, the proxy opens
    /// the tunnel, and the origin's name is resolved by the proxy — except
    /// for a download that may not reach this computer through a proxy on
    /// this computer, which asks it for the addresses checked here
    /// ([`tunnel_addresses_on`], F23). TLS inside the tunnel is always for
    /// the name ([`Self::finish`]: SNI and the certificate check), and the
    /// request's `Host` is the name.
    async fn connect_via_proxy(&self, key: &OriginKey, proxy: &Proxy) -> Result<PooledConn> {
        check_target(&key.host, key.local)?;
        let proxy_addrs = resolve_on(&self.iface, &proxy.host, proxy.port).await?;
        let proxy_ips: Vec<std::net::IpAddr> = proxy_addrs.iter().map(|a| a.ip()).collect();
        // A proxy on this computer would reach this computer's services for a
        // name that resolves here, at its own lookup; see `net::proxy`.
        let checked = tunnel_addresses_on(proxy, &proxy_ips, &key.host, key.port, key.local, Some(&self.iface)).await?;
        let bound = checked.is_some();
        let targets = tunnel_hosts(&key.host, checked);
        let mut last_err: Option<Error> = None;
        'proxy: for dest in proxy_addrs {
            if self.iface.source_for(&dest.ip()).is_none() {
                continue;
            }
            for target in &targets {
                // A proxy that asked how to be answered and closed the
                // connection is answered on one fresh connection (SEC-15).
                let mut again = !crate::net::proxy::has_asked(proxy);
                let mut reached = false;
                let result = loop {
                    let attempt = async {
                        let (mut stream, proof) = self.dial(dest).await?;
                        reached = true;
                        if proxy.kind == crate::net::proxy::ProxyKind::Https {
                            let mut tls = self.proxy_tls(stream, proxy).await?;
                            let asked = Instant::now();
                            open_tunnel(&mut tls, proxy, target, key.port, self.opts.connect_timeout).await?;
                            tls.socket_mut().relayed(asked.elapsed());
                            return self.finish(key, tls, proof).await;
                        }
                        let asked = Instant::now();
                        open_tunnel(&mut stream, proxy, target, key.port, self.opts.connect_timeout).await?;
                        stream.relayed(asked.elapsed());
                        self.finish(key, stream, proof).await
                    };
                    match attempt.await {
                        Err(e) if again && !matches!(e, Error::ProxyAuth | Error::BlockedDestination(_) | Error::ProxyRefused { .. }) && crate::net::proxy::has_asked(proxy) => {
                            again = false;
                        }
                        other => break other,
                    }
                };
                match result {
                    Ok(conn) => return Ok(conn),
                    // The proxy will not tunnel plain HTTP to port 80, and the
                    // user allowed this proxy to take such requests as they are
                    // (ENG-053). Never for HTTPS, and never when the proxy was
                    // to be asked for checked addresses: a request sent as it
                    // is names the host, and the proxy would resolve it itself
                    // (F23).
                    Err(Error::ProxyRefused { status: status @ (403 | 405) })
                        if !bound && !key.is_tls() && key.port == 80 && proxy.plain_http_forward() =>
                    {
                        return self.forward_through(proxy, dest, status).await;
                    }
                    // Wrong credentials or a refusal will not change at another
                    // address of the same proxy.
                    Err(e @ (Error::ProxyAuth | Error::BlockedDestination(_))) => return Err(e),
                    Err(e) => {
                        tracing::debug!(adapter = %self.iface.name, error = %e, "proxy connection attempt failed");
                        last_err = Some(e);
                        // This address of the proxy cannot be reached: its
                        // next address, not the next destination through it.
                        if !reached {
                            continue 'proxy;
                        }
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            Error::NoUsableInterface(format!("adapter {} cannot reach the proxy", self.iface.name))
        }))
    }

    /// A connection to `proxy` for plain-HTTP requests sent to it as they
    /// are, after it refused to tunnel (`status`) and the user allowed this
    /// for it (ENG-053).
    async fn forward_through(&self, proxy: &Proxy, dest: SocketAddr, status: u16) -> Result<PooledConn> {
        static TOLD: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<(String, u16)>>> = std::sync::OnceLock::new();
        if TOLD.get_or_init(Default::default).lock().unwrap().insert((proxy.host.to_ascii_lowercase(), proxy.port)) {
            tracing::warn!(
                adapter = %self.iface.name,
                status,
                "the proxy will not tunnel plain HTTP; as allowed for this proxy, plain-HTTP requests go to it as they are, and it sees their addresses and headers"
            );
        }
        let (stream, proof) = self.dial(dest).await?;
        let due = stream.due();
        let mut conn = if proxy.kind == crate::net::proxy::ProxyKind::Https {
            let tls = self.proxy_tls(stream, proxy).await?;
            self.handshake_h1(hyper_util::rt::TokioIo::new(tls), proof, None).await?
        } else {
            self.handshake_h1(hyper_util::rt::TokioIo::new(stream), proof, None).await?
        };
        conn.due = due;
        conn.forward = Some(Arc::new(proxy.clone()));
        Ok(conn)
    }

    /// TLS to an HTTPS proxy (ENG-053): its certificate checked for its name
    /// as an origin's is (`net::certs`), HTTP/1.1 only, for `CONNECT`.
    async fn proxy_tls(&self, mut stream: Socket, proxy: &Proxy) -> Result<tokio_rustls::client::TlsStream<Socket>> {
        stream.hello_next();
        let name = ServerName::try_from(proxy.host.clone()).map_err(|_| Error::Tls(format!("invalid proxy name {}", proxy.host)))?;
        let tls = TlsConnector::from(self.tls_h1.clone());
        tokio::time::timeout(self.opts.connect_timeout, tls.connect(name, stream))
            .await
            .map_err(|_| Error::Timeout(self.opts.connect_timeout))?
            .map_err(crate::net::certs::handshake_error)
    }

    /// A QUIC connection to `key`'s host at `port` (its `Alt-Svc`), or
    /// `None` for TCP.
    ///
    /// The handshake gets a head start ([`Self::h3_head_start`]): a path
    /// where QUIC works answers well within it. Past it this connection is
    /// made over TCP, the handshake carries on in the background, and the
    /// origin counts as slow ([`H3Origin::slow`]): later connections do not
    /// wait for QUIC either. A handshake made in the background is adopted
    /// by the next connection; a failure gives HTTP/3 up for the origin.
    /// RC1 waited up to 3 s per address on every new connection, and with
    /// eight new connections at once on V2's S5 path that was 3–6 s of
    /// nothing.
    ///
    /// Graceful either way: TCP as if HTTP/3 had never been offered, and
    /// after a failure not HTTP/3 again here for a while.
    async fn connect_h3(&self, key: &OriginKey, port: u16) -> Option<PooledConn> {
        let (probe, slow) = self.take_probe(key);
        match probe {
            Probe::Running => return None,
            Probe::Done(handle) => {
                let adopted = match handle.await.unwrap_or_else(|e| Err(Error::Other(format!("QUIC handshake task: {e}")))) {
                    // Made while this origin's requests went over TCP: this
                    // connection is the first to use it.
                    Ok(hs) if hs.quic.close_reason().is_none() => {
                        let quick = hs.took <= self.h3_head_start(key);
                        match self.finish_h3(key, hs).await {
                            Ok(conn) => {
                                if quick {
                                    self.h3_origin(key, |o| o.slow = false);
                                }
                                Some(conn)
                            }
                            Err(e) => {
                                self.h3_failed(key, &e);
                                None
                            }
                        }
                    }
                    // It worked, and has since been closed (idle): nothing
                    // against HTTP/3; the next connection makes a new one.
                    Ok(_) => None,
                    Err(e) => {
                        self.h3_failed(key, &e);
                        return None;
                    }
                };
                // Still slow: the next one starts now, in the background.
                self.keep_probing_while_slow(key);
                return adopted;
            }
            Probe::None if slow => {
                self.keep_probing_while_slow(key);
                return None;
            }
            Probe::None => {}
        }
        let mut handle = self.start_quic_handshake(key, port);
        match tokio::time::timeout(self.h3_head_start(key), &mut handle).await {
            Ok(joined) => match joined.unwrap_or_else(|e| Err(Error::Other(format!("QUIC handshake task: {e}")))) {
                Ok(hs) => match self.finish_h3(key, hs).await {
                    Ok(conn) => Some(conn),
                    Err(e) => {
                        self.h3_failed(key, &e);
                        None
                    }
                },
                Err(e) => {
                    self.h3_failed(key, &e);
                    None
                }
            },
            Err(_) => {
                // Slow: TCP for this connection, and for the next ones while
                // this handshake carries on in the background (one at a time).
                let mut origins = self.h3_origins.lock().unwrap();
                let o = origins.entry(key.clone()).or_default();
                if !o.slow {
                    tracing::debug!(adapter = %self.iface.name, host = %key.host, "QUIC handshake slower than its head start; connections use TCP while it carries on");
                }
                o.slow = true;
                // Kept, not abandoned: a wave of connections that all
                // outlasted the head start each adopt one later, rather
                // than starting another.
                if o.probes.len() < MAX_PARKED_HANDSHAKES {
                    o.probes.push(handle);
                } else {
                    handle.abort();
                }
                None
            }
        }
    }

    /// How long a new connection waits for its QUIC handshake before going
    /// over TCP: one and a half times what TCP and TLS took to this origin
    /// (two round trips, where a QUIC handshake takes one), within
    /// [`quic::H3_HEAD_START`] and [`quic::H3_HEAD_START_MAX`].
    fn h3_head_start(&self, key: &OriginKey) -> Duration {
        let setup = self.h3_origins.lock().unwrap().get(key).and_then(|o| o.tcp_setup);
        setup.map_or(quic::H3_HEAD_START, |t| t.mul_f64(1.5)).clamp(quic::H3_HEAD_START, quic::H3_HEAD_START_MAX)
    }

    fn h3_origin(&self, key: &OriginKey, f: impl FnOnce(&mut H3Origin)) {
        f(self.h3_origins.lock().unwrap().entry(key.clone()).or_default());
    }

    /// Whether a request should pass warm TCP connections over for HTTP/3:
    /// yes, unless QUIC is slow to answer here — then only when a
    /// handshake made in the background is waiting to be adopted.
    fn h3_passes_over_tcp(&self, key: &OriginKey) -> bool {
        match self.h3_origins.lock().unwrap().get(key) {
            None => true,
            Some(o) => o.probes.iter().any(|h| h.is_finished()) || !o.slow,
        }
    }

    /// While QUIC is slow to answer here, keep one handshake going in the
    /// background (nothing waits for it).
    fn keep_probing_while_slow(&self, key: &OriginKey) {
        let Some(port) = quic::h3_port(self.iface.id, &key.host, key.port, Instant::now()) else { return };
        let mut origins = self.h3_origins.lock().unwrap();
        let Some(o) = origins.get_mut(key) else { return };
        if o.slow && o.probes.is_empty() {
            o.probes.push(self.start_quic_handshake(key, port));
        }
    }

    /// An origin's background handshake, taken out with its outcome once it
    /// has finished, and whether the origin counts as slow.
    fn take_probe(&self, key: &OriginKey) -> (Probe, bool) {
        let mut origins = self.h3_origins.lock().unwrap();
        let Some(o) = origins.get_mut(key) else { return (Probe::None, false) };
        let probe = match o.probes.iter().position(|h| h.is_finished()) {
            Some(i) => Probe::Done(o.probes.swap_remove(i)),
            None if o.probes.is_empty() => Probe::None,
            None => Probe::Running,
        };
        (probe, o.slow)
    }

    /// HTTP/3 to `key` failed on this adapter: TCP, and not HTTP/3 here for
    /// a while.
    fn h3_failed(&self, key: &OriginKey, e: &Error) {
        tracing::info!(adapter = %self.iface.name, host = %key.host, error = %e, "HTTP/3 unavailable; using TCP");
        quic::mark_broken(self.iface.id, &key.host, key.port, Instant::now());
    }

    /// Start a QUIC handshake to `key`'s host at `port`, with the same
    /// destination policy as TCP: its addresses raced ([`quic_handshake`]),
    /// the one that answered last time first, within
    /// [`quic::H3_CONNECT_TIMEOUT`].
    fn start_quic_handshake(&self, key: &OriginKey, port: u16) -> Handshake {
        let config = {
            let mut q = self.quic.lock().unwrap();
            match q.as_ref() {
                Some(c) => Ok(c.clone()),
                None => quic::client_config(&self.tls, H2_WINDOW).inspect(|c| *q = Some(c.clone())),
            }
        };
        let within = quic::H3_CONNECT_TIMEOUT.min(self.opts.connect_timeout);
        let (iface, host, origin_port, local) = (self.iface.clone(), key.host.clone(), key.port, key.local);
        let traffic = self.traffic.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let config = config?;
            let attempt = async {
                let addrs: Vec<SocketAddr> = resolve_on(&iface, &host, port)
                    .await?
                    .into_iter()
                    .filter(|a| local.permits(a.ip()) && iface.source_for(&a.ip()).is_some())
                    .collect();
                if addrs.is_empty() {
                    return Err(Error::NoUsableInterface(format!("adapter {} cannot reach {host} over QUIC", iface.name)));
                }
                let addrs = quic::good_first(iface.id, &host, origin_port, addrs);
                quic_handshake(iface.clone(), config, host.clone(), addrs, traffic).await
            };
            match tokio::time::timeout(within, attempt).await {
                Ok(r) => r.map(|hs| QuicHandshake { took: started.elapsed(), ..hs }),
                Err(_) => Err(Error::Timeout(within)),
            }
        })
    }

    /// HTTP/3 over a QUIC connection whose handshake completed.
    async fn finish_h3(&self, key: &OriginKey, hs: QuicHandshake) -> Result<PooledConn> {
        // What the handshake agreed, from the connection itself (ENG-047):
        // HTTP/3 only on `h3`, whatever the origin advertised.
        let alpn = hs
            .quic
            .handshake_data()
            .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
            .and_then(|d| d.protocol);
        if alpn.as_deref() != Some(b"h3".as_slice()) {
            hs.quic.close(0u32.into(), b"no h3");
            let said = alpn.map(|a| String::from_utf8_lossy(&a).into_owned());
            return Err(Error::Http(format!("the QUIC handshake did not agree on h3 (ALPN {said:?})")));
        }
        let connection_id = self.conn_counter.fetch_add(1, Ordering::Relaxed);
        self.opened.fetch_add(1, Ordering::Relaxed);
        self.opened_h3.fetch_add(1, Ordering::Relaxed);
        let proof = Arc::new(verify_binding(connection_id, &self.iface, hs.source, hs.unicast, hs.local, hs.dest)?);
        self.proofs.lock().await.push(proof.clone());
        tracing::debug!(connection_id, adapter = %self.iface.name, source = %hs.local, dest = %hs.dest, unicast_if = hs.unicast, "QUIC connection bound");
        // The protocol log: one line per QUIC connection, the evidence that
        // HTTP/3 was really used, never the setting (ENG-047).
        tracing::info!(
            connection_id,
            quic_id = hs.quic.stable_id() as u64,
            adapter = %self.iface.name,
            source = %hs.local,
            dest = %hs.dest,
            alpn = "h3",
            quic_version = quic::QUIC_VERSION,
            "HTTP/3 connection established"
        );
        quic::mark_working(self.iface.id, &key.host, key.port);
        quic::note_good_address(self.iface.id, &key.host, key.port, hs.dest);
        let quic = hs.quic;
        let (mut driver, send) = h3::client::new(h3_quinn::Connection::new(quic.clone())).await.map_err(|e| Error::Http(e.to_string()))?;
        let open = OpenConnection::new(self.open.clone());
        let driver = tokio::spawn(async move {
            let _open = open;
            let e = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
            tracing::debug!(connection_id, error = %e, "http/3 connection ended");
        })
        .abort_handle();
        self.track(Driver { quic: Some(quic.clone()), ..Driver::new(&driver) });
        Ok(PooledConn {
            driver,
            sender: Sender::H3 { send, quic },
            proof,
            established: Instant::now(),
            version: HttpVersion::Http3,
            bodies: Arc::default(),
            last_end: Arc::new(AtomicU64::new(mono_nanos())),
            streaming: self.streaming.clone(),
            authenticated: false,
            channel_binding: None,
            served: 0,
            forward: None,
            rx: Arc::default(),
            cut_mark: Arc::default(),
            meter: None,
            due: hs.due,
        })
    }

    /// A TCP connection to `dest` from this adapter, with its binding proof.
    async fn dial(&self, dest: SocketAddr) -> Result<(Socket, Arc<BindingProof>)> {
        let attempt = self.tcp_attempt(dest).await?;
        self.bound(attempt, dest).await
    }

    /// One TCP connection attempt to `dest` from this adapter, counted as
    /// opened when it starts. The future owns what it needs, so attempts can
    /// race ([`eyeballs::race`]); the one that wins is then [`Self::bound`].
    fn tcp_attempt(&self, dest: SocketAddr) -> impl std::future::Future<Output = Result<TcpAttempt>> + Send + 'static {
        let connection_id = self.conn_counter.fetch_add(1, Ordering::Relaxed);
        self.opened.fetch_add(1, Ordering::Relaxed);
        let (iface, timeout) = (self.iface.clone(), self.opts.connect_timeout);
        async move {
            let started = Instant::now();
            let (stream, requested_source, unicast_applied) = connect_pinned(&iface, dest, timeout).await?;
            Ok(TcpAttempt { connection_id, stream, requested_source, unicast_applied, took: started.elapsed() })
        }
    }

    /// Race this adapter's TCP connection attempts over `addrs` (Happy
    /// Eyeballs v2, [`eyeballs`]).
    async fn race_tcp(&self, addrs: Vec<SocketAddr>) -> Result<eyeballs::Won<TcpAttempt>> {
        eyeballs::race(addrs, eyeballs::ATTEMPT_DELAY, |dest| self.tcp_attempt(dest)).await
    }

    /// A connected attempt, its binding verified and recorded.
    async fn bound(&self, attempt: TcpAttempt, dest: SocketAddr) -> Result<(Socket, Arc<BindingProof>)> {
        let TcpAttempt { connection_id, stream, requested_source, unicast_applied, took } = attempt;
        // Verify against the *connected* socket: this is the point at which we
        // learn whether the kernel really honoured the binding.
        let local = stream.local_addr()?;
        let proof = Arc::new(verify_binding(
            connection_id,
            &self.iface,
            requested_source,
            unicast_applied,
            local,
            dest,
        )?);
        self.proofs.lock().await.push(proof.clone());

        tracing::debug!(
            connection_id,
            adapter = %self.iface.name,
            if_index = self.iface.id.if_index,
            source = %local,
            %dest,
            unicast_if = unicast_applied,
            "connection bound"
        );

        stream.set_nodelay(true).ok();
        Ok((Socket::new(stream, self.traffic.clone(), took), proof))
    }

    /// TLS (for HTTPS) and the HTTP handshake over a connected stream.
    async fn finish<S>(&self, key: &OriginKey, mut stream: S, proof: Arc<BindingProof>) -> Result<PooledConn>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + OverSocket + Unpin + Send + 'static,
    {
        if key.is_tls() {
            stream.socket_mut().hello_next();
        }
        let due = stream.socket().due();
        let rx = Arc::new(AtomicU64::new(0));
        let kill = Arc::new(AtomicBool::new(false));
        let io = CountedIo { inner: stream, rx: rx.clone(), kill: kill.clone(), reset: |s| s.socket().reset_on_close() };
        let mut conn = self.finish_counted(key, io, proof, kill).await?;
        conn.rx = rx;
        conn.due = due;
        conn.meter = Some(self.cut_meter.clone());
        Ok(conn)
    }

    async fn finish_counted<S>(&self, key: &OriginKey, stream: S, proof: Arc<BindingProof>, kill: Arc<AtomicBool>) -> Result<PooledConn>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        if key.is_tls() {
            let server_name = ServerName::try_from(key.host.clone())
                .map_err(|_| Error::Tls(format!("invalid server name {}", key.host)))?;
            // A connection that may carry Windows sign-in offers HTTP/1.1 only.
            let tls = if key.auth.is_some() { self.tls_h1.clone() } else { self.tls.clone() };
            let tls_stream = TlsConnector::from(tls)
                .connect(server_name, stream)
                .await
                .map_err(crate::net::certs::handshake_error)?;
            let alpn_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2");
            let binding = tls_stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .map(|c| crate::net::sspi::tls_server_end_point(c.as_ref()));
            let io = hyper_util::rt::TokioIo::new(tls_stream);
            let mut conn = if alpn_h2 {
                self.handshake_h2(io, proof, kill).await?
            } else {
                self.handshake_h1(io, proof, Some(kill)).await?
            };
            conn.channel_binding = binding;
            Ok(conn)
        } else {
            let io = hyper_util::rt::TokioIo::new(stream);
            // Plaintext has no ALPN; h2c requires prior knowledge and is not
            // worth the compatibility risk against arbitrary origins.
            self.handshake_h1(io, proof, Some(kill)).await
        }
    }

    async fn handshake_h1<T>(&self, io: T, proof: Arc<BindingProof>, kill: Option<Arc<AtomicBool>>) -> Result<PooledConn>
    where
        T: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    {
        let (sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| Error::Http(e.to_string()))?;
        let id = proof.connection_id;
        let open = OpenConnection::new(self.open.clone());
        let driver = tokio::spawn(async move {
            let _open = open;
            if let Err(e) = conn.await {
                tracing::debug!(connection_id = id, error = %e, "http/1 connection ended");
            }
        })
        .abort_handle();
        self.track(Driver { kill, ..Driver::new(&driver) });
        Ok(PooledConn {
            driver,
            sender: Sender::H1(sender),
            proof,
            established: Instant::now(),
            version: HttpVersion::Http1,
            bodies: Arc::default(),
            last_end: Arc::new(AtomicU64::new(mono_nanos())),
            streaming: self.streaming.clone(),
            authenticated: false,
            channel_binding: None,
            served: 0,
            forward: None,
            rx: Arc::default(),
            cut_mark: Arc::default(),
            meter: None,
            due: Arc::default(),
        })
    }

    async fn handshake_h2<T>(&self, io: T, proof: Arc<BindingProof>, kill: Arc<AtomicBool>) -> Result<PooledConn>
    where
        T: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    {
        let spawned = Spawned::default();
        let (sender, conn) = hyper::client::conn::http2::Builder::new(spawned.clone())
            .initial_stream_window_size(H2_WINDOW)
            .initial_connection_window_size(H2_WINDOW)
            .handshake(io)
            .await
            .map_err(|e| Error::Http(e.to_string()))?;
        let id = proof.connection_id;
        let open = OpenConnection::new(self.open.clone());
        let driver = tokio::spawn(async move {
            let _open = open;
            if let Err(e) = conn.await {
                tracing::debug!(connection_id = id, error = %e, "http/2 connection ended");
            }
        })
        .abort_handle();
        self.track(Driver { spawned: Some(spawned), kill: Some(kill), ..Driver::new(&driver) });
        Ok(PooledConn {
            driver,
            sender: Sender::H2(sender),
            proof,
            established: Instant::now(),
            version: HttpVersion::Http2,
            bodies: Arc::default(),
            last_end: Arc::new(AtomicU64::new(mono_nanos())),
            streaming: self.streaming.clone(),
            authenticated: false,
            channel_binding: None,
            served: 0,
            forward: None,
            rx: Arc::default(),
            cut_mark: Arc::default(),
            meter: None,
            due: Arc::default(),
        })
    }
}

/// A response's `WWW-Authenticate` values.
fn www_authenticate(r: &Response<ResponseBody>) -> impl Iterator<Item = &str> {
    r.headers().get_all(http::header::WWW_AUTHENTICATE).iter().filter_map(|v| v.to_str().ok())
}

/// Read a challenge's body to its end, so the connection can carry the next
/// request. `false` when it could not be (too long, too slow, broken): the
/// connection is then not reused.
async fn drain(r: Response<ResponseBody>, within: Duration) -> bool {
    use http_body_util::BodyExt as _;
    const MAX: usize = 64 * 1024;
    let mut body = r.into_body();
    let mut read = 0usize;
    let deadline = tokio::time::Instant::now() + within;
    loop {
        match tokio::time::timeout_at(deadline, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Ok(d) = frame.into_data() {
                    read += d.len();
                    if read > MAX {
                        return false;
                    }
                }
            }
            Ok(None) => return true,
            _ => return false,
        }
    }
}

/// Counts one connection as open for as long as it lives.
struct OpenConnection(Arc<AtomicU64>);

impl OpenConnection {
    fn new(counter: Arc<AtomicU64>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self(counter)
    }
}

impl Drop for OpenConnection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A connection's transport, counting the bytes read from it below TLS, as
/// the adapter counts them: what the origin of a cut response still sent
/// is read from here ([`PooledConn::take_cut_overshoot`]).
struct CountedIo<S> {
    inner: S,
    rx: Arc<AtomicU64>,
    /// Set when the connection is closed for a Pause
    /// ([`InterfaceClient::close_connections`]): the socket then closes
    /// with an RST (77). A graceful close leaves the peer sending into a
    /// socket that still acknowledges, for as long as the stack keeps it.
    kill: Arc<AtomicBool>,
    reset: fn(&S),
}

impl<S> Drop for CountedIo<S> {
    fn drop(&mut self) {
        if self.kill.load(Ordering::Acquire) {
            (self.reset)(&self.inner);
        }
    }
}

/// A transport and the socket under it: the one whose close can be made
/// abortive (an RST instead of a FIN, what is unsent and unread thrown away,
/// no `TIME_WAIT`, 77) and which counts what the network brought (104).
trait OverSocket {
    fn socket(&self) -> &Socket;
    fn socket_mut(&mut self) -> &mut Socket;
}

impl OverSocket for Socket {
    fn socket(&self) -> &Socket {
        self
    }

    fn socket_mut(&mut self) -> &mut Socket {
        self
    }
}

/// A tunnel through an HTTPS proxy: the socket to the proxy.
impl OverSocket for tokio_rustls::client::TlsStream<Socket> {
    fn socket(&self) -> &Socket {
        self.get_ref().0
    }

    fn socket_mut(&mut self) -> &mut Socket {
        self.get_mut().0
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for CountedIo<S> {
    fn poll_read(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let polled = std::pin::Pin::new(&mut this.inner).poll_read(cx, buf);
        let read = buf.filled().len().saturating_sub(before);
        if read > 0 {
            this.rx.fetch_add(read as u64, Ordering::Relaxed);
        }
        polled
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for CountedIo<S> {
    fn poll_write(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, bufs: &[std::io::IoSlice<'_>]) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// One request on `conn`, with no time limit of its own: the caller sets it.
async fn exchange_once(conn: &mut PooledConn, req: Request<ReqBody>) -> Result<Response<ResponseBody>> {
    conn.due.asking(matches!(conn.sender, Sender::H1(_)));
    let due = conn.due.clone();
    let response = ask(conn, req).await?;
    let len = response.headers().get(http::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
    due.answered(len);
    Ok(response)
}

async fn ask(conn: &mut PooledConn, req: Request<ReqBody>) -> Result<Response<ResponseBody>> {
    match &mut conn.sender {
        Sender::H1(s) => {
            s.ready().await.map_err(|e| Error::Http(e.to_string()))?;
            // HTTP/1 over a live connection needs origin-form targets; a
            // proxy taking requests as they are needs them absolute.
            let req = match &conn.forward {
                Some(proxy) => to_forward_form(req, proxy)?,
                None => to_origin_form(req)?,
            };
            let r: Response<Incoming> = s.send_request(req).await.map_err(|e| Error::Http(e.to_string()))?;
            Ok(r.map(ResponseBody::Hyper))
        }
        Sender::H2(s) => {
            s.ready().await.map_err(|e| Error::Http(e.to_string()))?;
            let r: Response<Incoming> = s.send_request(req).await.map_err(|e| Error::Http(e.to_string()))?;
            Ok(r.map(ResponseBody::Hyper))
        }
        Sender::H3 { send, .. } => {
            use http_body_util::BodyExt as _;
            let (mut parts, mut body) = req.into_parts();
            quic::strip_connection_headers(&mut parts.headers);
            let mut stream = send.send_request(Request::from_parts(parts, ())).await.map_err(|e| Error::Http(e.to_string()))?;
            // Frame by frame: an upload is never gathered into memory.
            while let Some(frame) = body.frame().await {
                if let Ok(data) = frame?.into_data() {
                    if !data.is_empty() {
                        stream.send_data(data).await.map_err(|e| Error::Http(e.to_string()))?;
                    }
                }
            }
            stream.finish().await.map_err(|e| Error::Http(e.to_string()))?;
            let head = stream.recv_response().await.map_err(|e| Error::Http(e.to_string()))?;
            Ok(head.map(|()| ResponseBody::H3(Box::new(H3Body::new(stream, send.clone())))))
        }
    }
}

/// What ends an upload whose connection is given up: its body's stop flag,
/// and the task driving the connection. A peer that stopped reading leaves
/// that task blocked on a write, where it never looks at the body again;
/// aborting it closes the socket.
#[derive(Debug)]
struct UploadStop {
    flag: Arc<std::sync::atomic::AtomicBool>,
    driver: Option<tokio::task::AbortHandle>,
}

impl UploadStop {
    fn fire(&self) {
        self.flag.store(true, Ordering::Release);
        if let Some(d) = &self.driver {
            d.abort();
        }
    }
}

/// Fires an [`UploadStop`] when dropped, unless disarmed: a request that
/// failed, timed out or was given up sends nothing more and closes.
struct StopOnDrop(Option<UploadStop>);

impl StopOnDrop {
    fn disarm(mut self) -> Option<UploadStop> {
        self.0.take()
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(stop) = &self.0 {
            stop.fire();
        }
    }
}

/// A request as a proxy takes it without a tunnel (ENG-053): the absolute
/// URI kept, `Host` set, and the proxy's sign-in.
fn to_forward_form<B>(req: Request<B>, proxy: &Proxy) -> Result<Request<B>> {
    let (mut parts, body) = req.into_parts();
    if parts.uri.scheme_str() != Some("http") {
        // Never anything but plain HTTP this way.
        return Err(Error::Proxy("only plain-HTTP requests may go to a proxy without a tunnel".into()));
    }
    if !parts.headers.contains_key(http::header::HOST) {
        if let Some(auth) = parts.uri.authority() {
            parts.headers.insert(http::header::HOST, http::HeaderValue::from_str(auth.as_str()).map_err(|e| Error::InvalidUrl(e.to_string()))?);
        }
    }
    if let Some(a) = proxy.forward_authorization(parts.method.as_str(), &parts.uri.to_string()) {
        let mut v = http::HeaderValue::from_str(&a).map_err(|e| Error::Http(e.to_string()))?;
        v.set_sensitive(true);
        parts.headers.insert(http::header::PROXY_AUTHORIZATION, v);
    }
    Ok(Request::from_parts(parts, body))
}

/// Rewrite an absolute-form URI to origin-form for HTTP/1.
fn to_origin_form<B>(req: Request<B>) -> Result<Request<B>> {
    let (mut parts, body) = req.into_parts();
    let uri = parts.uri.clone();
    let path_and_query = uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    parts.uri = path_and_query
        .parse::<Uri>()
        .map_err(|e| Error::InvalidUrl(e.to_string()))?;
    // HTTP/1.1 requires Host; hyper's conn API does not add it for us.
    if !parts.headers.contains_key(http::header::HOST) {
        if let Some(auth) = uri.authority() {
            parts.headers.insert(
                http::header::HOST,
                http::HeaderValue::from_str(auth.as_str())
                    .map_err(|e| Error::InvalidUrl(e.to_string()))?,
            );
        }
    }
    Ok(Request::from_parts(parts, body))
}

/// A DNS outage, for tests: names made to fail to resolve until a moment.
///
/// Exists **only** under the `test-dns-faults` feature, which nothing in the
/// product enables (as `test-trust-roots`). The machine's resolver is never
/// touched: a name listed here fails in this process, as the OS resolver
/// fails while the network's DNS is down, and resolves again afterwards.
#[cfg(feature = "test-dns-faults")]
pub mod test_dns {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    static UNTIL: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

    /// `host` fails to resolve for the next `d`: what this process kept of
    /// it is forgotten too, as an outage that outlasts a TTL would have it.
    pub fn fail_for(host: &str, d: Duration) {
        UNTIL.get_or_init(Default::default).lock().unwrap().insert(host.to_ascii_lowercase(), Instant::now() + d);
        crate::net::dns::forget(host);
    }

    pub(crate) fn failing(host: &str) -> bool {
        UNTIL
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .get(&host.to_ascii_lowercase())
            .is_some_and(|t| Instant::now() < *t)
    }

    type Answer = (Vec<std::net::IpAddr>, Duration);
    static ANSWERS: OnceLock<Mutex<HashMap<String, (Answer, u64)>>> = OnceLock::new();
    static SERVERS: OnceLock<Mutex<HashMap<u32, Vec<std::net::SocketAddr>>>> = OnceLock::new();

    /// The system resolver answers `host` with `addrs`, kept for `ttl`, as
    /// Windows' would (ENG-050): a name with a known TTL, without the
    /// machine's DNS.
    pub fn answer_for(host: &str, addrs: Vec<std::net::IpAddr>, ttl: Duration) {
        ANSWERS.get_or_init(Default::default).lock().unwrap().insert(host.to_ascii_lowercase(), ((addrs, ttl), 0));
    }

    /// How many times the system resolver was asked for `host` (one given
    /// by [`answer_for`]).
    pub fn system_asked(host: &str) -> u64 {
        ANSWERS.get_or_init(Default::default).lock().unwrap().get(&host.to_ascii_lowercase()).map_or(0, |(_, n)| *n)
    }

    pub(crate) fn system_answer(host: &str) -> Option<Answer> {
        let mut a = ANSWERS.get_or_init(Default::default).lock().unwrap();
        let (answer, asked) = a.get_mut(&host.to_ascii_lowercase())?;
        *asked += 1;
        Some(answer.clone())
    }

    /// Adapter `if_index`'s own DNS servers are `servers` (ENG-023). Under
    /// this feature an adapter has none unless a test gives it some.
    pub fn serve_adapter_from(if_index: u32, servers: Vec<std::net::SocketAddr>) {
        SERVERS.get_or_init(Default::default).lock().unwrap().insert(if_index, servers);
    }

    pub(crate) fn servers_for(if_index: u32) -> Vec<std::net::SocketAddr> {
        SERVERS.get_or_init(Default::default).lock().unwrap().get(&if_index).cloned().unwrap_or_default()
    }
}

/// Resolve a host to socket addresses, as the system resolves it
/// ([`super::dns`]: kept for its TTL).
#[cfg(test)]
async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    super::dns::resolve(host, port, None).await
}

/// What a proxy's tunnel request names, one per attempt in order: the
/// checked addresses as literals when there are some ([`open_tunnel`] sends
/// an address as one: SOCKS5 ATYP 1/4, SOCKS4 without the 4a name, `CONNECT`
/// with an IPv6 one in brackets), else `host`, for the proxy to resolve.
fn tunnel_hosts(host: &str, checked: Option<Vec<std::net::IpAddr>>) -> Vec<String> {
    match checked {
        Some(ips) => ips.iter().map(|ip| ip.to_string()).collect(),
        None => vec![host.to_string()],
    }
}

/// Resolve a host for a connection over `iface`: as the system resolves it,
/// and from the adapter's own DNS servers when the system cannot
/// ([`super::dns`], ENG-023).
async fn resolve_on(iface: &NetInterface, host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    super::dns::resolve(host, port, Some(iface)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_key_defaults_ports_by_scheme() {
        let k = OriginKey::from_uri(&"https://example.com/a".parse().unwrap()).unwrap();
        assert_eq!(k.port, 443);
        assert!(k.is_tls());

        let k = OriginKey::from_uri(&"http://example.com/a".parse().unwrap()).unwrap();
        assert_eq!(k.port, 80);
        assert!(!k.is_tls());

        let k = OriginKey::from_uri(&"http://example.com:8080/a".parse().unwrap()).unwrap();
        assert_eq!(k.port, 8080);
    }

    #[test]
    fn origin_key_is_case_insensitive_on_host_and_scheme() {
        let a = OriginKey::from_uri(&"HTTPS://Example.COM/x".parse().unwrap()).unwrap();
        let b = OriginKey::from_uri(&"https://example.com/y".parse().unwrap()).unwrap();
        assert_eq!(a, b, "same origin must share a pool entry");
    }

    #[test]
    fn different_origins_never_share_a_pool_entry() {
        let a = OriginKey::from_uri(&"https://a.example/x".parse().unwrap()).unwrap();
        let b = OriginKey::from_uri(&"https://b.example/x".parse().unwrap()).unwrap();
        let c = OriginKey::from_uri(&"http://a.example/x".parse().unwrap()).unwrap();
        assert_ne!(a, b);
        assert_ne!(a, c, "scheme must be part of the key");
    }

    #[test]
    fn non_http_schemes_are_refused() {
        // The engine speaks HTTP only. Anything else must be rejected here
        // rather than reaching the socket layer.
        for uri in ["ftp://example.com/x", "ws://example.com/x", "gopher://x/y"] {
            let parsed: Uri = uri.parse().expect("test uri must parse");
            assert!(
                matches!(
                    OriginKey::from_uri(&parsed),
                    Err(Error::UnsupportedScheme(_))
                ),
                "{uri} should have been refused"
            );
        }
    }

    #[test]
    fn uri_without_a_scheme_is_refused() {
        let parsed: Uri = "/just/a/path".parse().unwrap();
        assert!(matches!(
            OriginKey::from_uri(&parsed),
            Err(Error::InvalidUrl(_))
        ));
    }

    #[test]
    fn origin_form_rewrite_keeps_path_and_query_and_adds_host() {
        let req = Request::builder()
            .uri("http://example.com:8080/dir/file.bin?a=1&b=2")
            .body(Full::<Bytes>::default())
            .unwrap();
        let out = to_origin_form(req).unwrap();
        assert_eq!(out.uri().to_string(), "/dir/file.bin?a=1&b=2");
        assert_eq!(
            out.headers().get(http::header::HOST).unwrap(),
            "example.com:8080"
        );
    }

    #[test]
    fn origin_form_does_not_override_an_explicit_host() {
        let req = Request::builder()
            .uri("http://example.com/x")
            .header("host", "virtual.example")
            .body(Full::<Bytes>::default())
            .unwrap();
        let out = to_origin_form(req).unwrap();
        assert_eq!(out.headers().get("host").unwrap(), "virtual.example");
    }

    #[tokio::test]
    async fn resolve_reports_dns_failures_as_such() {
        let err = resolve("definitely-not-a-real-host.invalid", 80)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Dns { .. }));
        // DNS failure on one adapter should move work to another, not kill the
        // download.
        assert_eq!(err.retryability(), crate::Retryability::SwitchInterface);
    }

    #[tokio::test]
    async fn resolve_returns_loopback_for_localhost() {
        let addrs = resolve("127.0.0.1", 8080).await.unwrap();
        assert!(addrs.iter().any(|a| a.ip().is_loopback()));
        assert!(addrs.iter().all(|a| a.port() == 8080));
    }
}
