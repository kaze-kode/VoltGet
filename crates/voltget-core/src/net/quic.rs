// SPDX-License-Identifier: AGPL-3.0-only
//! HTTP/3 over QUIC: a third transport under the same client.
//!
//! An HTTP/3 connection is one more kind of [`super::client::PooledConn`]:
//! the request goes out and the response comes back through
//! [`super::client::InterfaceClient::send`] like any other, so the range
//! scheduler, the committed-byte ledger, integrity, resume, source identity
//! and the security policy see one model whatever carried the bytes.
//!
//! **Discovery is the origin's own word** (RFC 7838, RFC 9114 §3.1.1): an
//! HTTPS response carrying `Alt-Svc: h3=":port"` says the same origin answers
//! HTTP/3 there. Only an alternative on the *same host* is taken (a different
//! port is allowed), so the certificate is always verified for the origin's
//! own name, with the same trust as TCP. Each `Alt-Svc` the origin sends
//! replaces what it said before; `clear` forgets it; `ma` bounds it (24 h by
//! default). Nothing is persisted.
//!
//! **Fallback is graceful.** A QUIC connection that cannot be made (UDP
//! blocked, nothing listening, a handshake refused) marks HTTP/3 broken for
//! that origin on that adapter, for five minutes, doubling to a day while it
//! keeps failing, and the connection is made over TCP instead, as if HTTP/3
//! had never been offered. A handshake gets [`H3_HEAD_START`]; past it that
//! connection is made over TCP while the handshake carries on as the
//! origin's one probe, adopted by a later connection if it completes. A
//! network that blocks UDP costs one head start, then nothing (RC2; RC1
//! waited [`H3_CONNECT_TIMEOUT`] per address on every new connection).
//!
//! **Addresses are raced** (RFC 8305 style, [`H3_ADDRESS_STAGGER`] apart)
//! and the one that answered is tried first next time: an origin's
//! addresses do not all answer QUIC alike.
//!
//! **Never through a proxy.** A configured proxy carries TCP; QUIC would go
//! around it. With a proxy for the origin, HTTP/3 is not used.
//!
//! **Binding.** Each QUIC connection has its own endpoint, on a UDP socket
//! bound to the adapter's source address with `IP_UNICAST_IF`, as each TCP
//! connection has its own socket ([`super::bind`]); every connection carries
//! the same binding proof. One socket shared by an adapter's connections
//! (RC1) made them one UDP flow: on V2's S5 path no new handshake completed
//! once eight connections were streaming over it.
//!
//! Like HTTP/2 here, each Volt Boost connection is its own QUIC connection
//! (and UDP flow) carrying one response at a time: RFC 9114 §3.3 asks clients not to open
//! more than one connection to a server (RFC 9113 §9.1 asks the same of
//! HTTP/2), and the engine departs from both in the same measured way — each
//! extra connection is earned by measured gain and refused origins are held
//! to their limit.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes};
use hyper::body::{Body, Frame, Incoming, SizeHint};

use crate::interfaces::{InterfaceId, NetInterface};
use crate::{Error, Result};

/// The one QUIC version offered: version 1 (RFC 9000). quinn reports no
/// negotiated version, and a server that cannot speak it fails the handshake
/// (a version negotiation is not followed), so a connection whose handshake
/// completed is QUIC version 1. Said in the connection log (ENG-047).
pub const QUIC_VERSION: u32 = 1;

/// How long a QUIC handshake may take before HTTP/3 is given up for TCP.
pub const H3_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a new connection waits for its QUIC handshake before it is made
/// over TCP instead, the handshake carrying on in the background (RC2). A
/// QUIC handshake takes one round trip where TCP and TLS take two: a path
/// on which QUIC works has answered well within this.
pub const H3_HEAD_START: Duration = Duration::from_millis(300);
/// The longest head start, however slow TCP and TLS were to the origin.
pub const H3_HEAD_START_MAX: Duration = Duration::from_secs(1);
/// Between starting a QUIC handshake to one of an origin's addresses and
/// starting one to the next (RFC 8305 recommends 250 ms for connection
/// attempts).
pub const H3_ADDRESS_STAGGER: Duration = Duration::from_millis(250);
/// The first time HTTP/3 to an origin fails on an adapter, it is not tried
/// again there for this long; doubling while it keeps failing.
const BROKEN_FIRST: Duration = Duration::from_secs(5 * 60);
const BROKEN_MAX: Duration = Duration::from_secs(24 * 60 * 60);
/// `ma` when the origin gives none (RFC 7838 §3.1).
const DEFAULT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Origins remembered at once; the oldest is forgotten first.
const MAX_ORIGINS: usize = 1024;

type OriginKey = (String, u16);

#[derive(Debug, Clone, Copy)]
struct Known {
    port: u16,
    until: Instant,
}

#[derive(Debug, Clone, Copy)]
struct Broken {
    until: Instant,
    backoff: Duration,
}

fn known() -> &'static Mutex<HashMap<OriginKey, Known>> {
    static K: OnceLock<Mutex<HashMap<OriginKey, Known>>> = OnceLock::new();
    K.get_or_init(Default::default)
}

type BrokenMap = HashMap<(InterfaceId, String, u16), Broken>;

fn broken() -> &'static Mutex<BrokenMap> {
    static B: OnceLock<Mutex<BrokenMap>> = OnceLock::new();
    B.get_or_init(Default::default)
}

type GoodMap = HashMap<(InterfaceId, String, u16), SocketAddr>;

/// The address that last answered QUIC for an origin on an adapter.
fn good() -> &'static Mutex<GoodMap> {
    static G: OnceLock<Mutex<GoodMap>> = OnceLock::new();
    G.get_or_init(Default::default)
}

/// `addrs` with the one that last answered QUIC for `host:port` on `iface`
/// first, the rest in the resolver's order.
pub(crate) fn good_first(iface: InterfaceId, host: &str, port: u16, mut addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let known = good().lock().unwrap().get(&(iface, host.to_ascii_lowercase(), port)).copied();
    if let Some(i) = known.and_then(|k| addrs.iter().position(|a| *a == k)) {
        let a = addrs.remove(i);
        addrs.insert(0, a);
    }
    addrs
}

/// `addr` answered QUIC for `host:port` on `iface`.
pub(crate) fn note_good_address(iface: InterfaceId, host: &str, port: u16, addr: SocketAddr) {
    let mut g = good().lock().unwrap();
    if g.len() >= MAX_ORIGINS {
        g.clear();
    }
    g.insert((iface, host.to_ascii_lowercase(), port), addr);
}

/// One alternative from an `Alt-Svc` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Alternative {
    pub protocol: String,
    /// `None`: the origin's own host.
    pub host: Option<String>,
    pub port: u16,
    pub max_age: Duration,
}

/// What one `Alt-Svc` field value says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AltSvc {
    /// Forget every alternative for this origin.
    Clear,
    Alternatives(Vec<Alternative>),
}

/// Parse an `Alt-Svc` field value (RFC 7838 §3). Malformed entries are
/// skipped; a value with nothing usable is an empty list.
pub(crate) fn parse_alt_svc(value: &str) -> AltSvc {
    if value.trim().eq_ignore_ascii_case("clear") {
        return AltSvc::Clear;
    }
    let mut out = Vec::new();
    for entry in split_outside_quotes(value, ',') {
        let mut parts = split_outside_quotes(entry, ';').into_iter();
        let Some(first) = parts.next() else { continue };
        let Some((protocol, authority)) = first.split_once('=') else { continue };
        let protocol = protocol.trim();
        if protocol.is_empty() {
            continue;
        }
        let authority = authority.trim().trim_matches('"');
        let Some((host, port)) = authority.rsplit_once(':') else { continue };
        let Ok(port) = port.parse::<u16>() else { continue };
        if port == 0 {
            continue;
        }
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let mut max_age = DEFAULT_MAX_AGE;
        for p in parts {
            if let Some((k, v)) = p.split_once('=') {
                if k.trim().eq_ignore_ascii_case("ma") {
                    if let Ok(s) = v.trim().trim_matches('"').parse::<u64>() {
                        max_age = Duration::from_secs(s);
                    }
                }
            }
        }
        out.push(Alternative {
            protocol: protocol.to_string(),
            host: (!host.is_empty()).then(|| host.to_ascii_lowercase()),
            port,
            max_age,
        });
    }
    AltSvc::Alternatives(out)
}

fn split_outside_quotes(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut quoted) = (0, false);
    for (i, c) in s.char_indices() {
        match c {
            '"' => quoted = !quoted,
            c if c == sep && !quoted => {
                out.push(s[start..i].trim());
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(s[start..].trim());
    out.retain(|p| !p.is_empty());
    out
}

/// The longest an origin's HTTP/3 offer is believed, whatever its `ma`
/// says. The cache lives in memory only, so a week is never reached in
/// practice; the bound is there so that `Instant + ma` cannot overflow.
const MAX_KEPT: Duration = Duration::from_secs(7 * 24 * 3600);

/// Record what an HTTPS origin said in its `Alt-Svc` fields, if it said
/// anything. Only HTTP/3 on the origin's own host is kept.
pub(crate) fn note_alt_svc<'a>(host: &str, port: u16, values: impl Iterator<Item = &'a str>, now: Instant) {
    let mut said = false;
    let mut h3: Option<Known> = None;
    for v in values {
        said = true;
        match parse_alt_svc(v) {
            AltSvc::Clear => {
                h3 = None;
                break;
            }
            AltSvc::Alternatives(alts) => {
                if h3.is_some() {
                    continue;
                }
                h3 = alts
                    .into_iter()
                    .find(|a| a.protocol == "h3" && a.host.as_deref().is_none_or(|h| h.eq_ignore_ascii_case(host)) && !a.max_age.is_zero())
                    // `ma` is the origin's number: held to a week, so no
                    // value can overflow the clock (O-NET-D2).
                    .map(|a| Known { port: a.port, until: now + a.max_age.min(MAX_KEPT) });
            }
        }
    }
    if !said {
        return;
    }
    let key = (host.to_ascii_lowercase(), port);
    let mut k = known().lock().unwrap();
    match h3 {
        Some(entry) => {
            if k.len() >= MAX_ORIGINS && !k.contains_key(&key) {
                if let Some(oldest) = k.iter().min_by_key(|(_, e)| e.until).map(|(o, _)| o.clone()) {
                    k.remove(&oldest);
                }
            }
            k.insert(key, entry);
        }
        // A new Alt-Svc replaces every alternative the origin gave before.
        None => {
            k.remove(&key);
        }
    }
}

/// The UDP port to reach `host:port` over HTTP/3 from `iface`, when the
/// origin has offered it and it has not failed there lately.
pub(crate) fn h3_port(iface: InterfaceId, host: &str, port: u16, now: Instant) -> Option<u16> {
    let key = (host.to_ascii_lowercase(), port);
    let alt = {
        let mut k = known().lock().unwrap();
        match k.get(&key) {
            Some(e) if e.until > now => Some(e.port),
            Some(_) => {
                k.remove(&key);
                None
            }
            None => None,
        }
    }?;
    let b = broken().lock().unwrap();
    match b.get(&(iface, key.0, key.1)) {
        Some(x) if x.until > now => None,
        _ => Some(alt),
    }
}

/// HTTP/3 to `host:port` failed on `iface`: TCP for a while.
pub(crate) fn mark_broken(iface: InterfaceId, host: &str, port: u16, now: Instant) {
    let mut b = broken().lock().unwrap();
    let e = b.entry((iface, host.to_ascii_lowercase(), port)).or_insert(Broken { until: now, backoff: Duration::ZERO });
    e.backoff = if e.backoff.is_zero() { BROKEN_FIRST } else { (e.backoff * 2).min(BROKEN_MAX) };
    e.until = now + e.backoff;
}

/// HTTP/3 to `host:port` worked on `iface`: a later failure starts afresh.
pub(crate) fn mark_working(iface: InterfaceId, host: &str, port: u16) {
    broken().lock().unwrap().remove(&(iface, host.to_ascii_lowercase(), port));
}

/// Forget everything learned (tests).
#[doc(hidden)]
pub fn forget_all() {
    known().lock().unwrap().clear();
    broken().lock().unwrap().clear();
    good().lock().unwrap().clear();
}

/// A UDP socket for `iface`'s QUIC endpoint, bound to its source address for
/// `family_of` and pinned to it with `IP_UNICAST_IF`, as its TCP sockets are.
pub(crate) fn bound_udp_socket(iface: &NetInterface, family_of: &SocketAddr) -> Result<(std::net::UdpSocket, IpAddr, bool)> {
    let source = iface.source_for(&family_of.ip()).ok_or_else(|| {
        Error::NoUsableInterface(format!(
            "adapter {} has no {} source address",
            iface.name,
            if family_of.is_ipv4() { "IPv4" } else { "IPv6" }
        ))
    })?;
    let socket = std::net::UdpSocket::bind(SocketAddr::new(source, 0)).map_err(|e| {
        Error::Io(std::io::Error::new(e.kind(), format!("bind to {source} on adapter {} failed: {e}", iface.name)))
    })?;
    let unicast_if = !family_of.ip().is_loopback() && super::bind::pin_udp_socket(&socket, iface, family_of.is_ipv4());
    if !family_of.ip().is_loopback() {
        super::bind::refuse_unpinned(unicast_if, iface)?;
    }
    size_buffers(&socket);
    Ok((socket, source, unicast_if))
}

/// Socket buffers for a QUIC endpoint. Windows gives a UDP socket a small
/// receive buffer; every QUIC connection of the adapter shares this one
/// socket, and a datagram arriving to a full buffer is lost, which QUIC
/// reads as congestion. Best effort: a refused size leaves the default.
pub fn size_buffers(socket: &std::net::UdpSocket) {
    const BUFFER: usize = 4 * 1024 * 1024;
    if let Ok(state) = quinn::udp::UdpSocketState::new(socket.into()) {
        let _ = state.set_recv_buffer_size(socket.into(), BUFFER);
        let _ = state.set_send_buffer_size(socket.into(), BUFFER);
    }
}

/// The transport settings for VoltGet's QUIC connections: flow-control
/// windows as large as HTTP/2's (16 MiB per stream; quinn's 1.25 MB default
/// holds one stream to 12.5 MB/s at 100 ms, the limit MP2 measured and
/// lifted for HTTP/2).
pub(crate) fn transport_config(window: u32) -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.stream_receive_window(quinn::VarInt::from_u32(window));
    t.receive_window(quinn::VarInt::from_u32(window.saturating_mul(2)));
    t.send_window(u64::from(window));
    t.max_concurrent_bidi_streams(quinn::VarInt::from_u32(16));
    t.max_idle_timeout(Some(quinn::VarInt::from_u32(30_000).into()));
    t.keep_alive_interval(Some(Duration::from_secs(10)));
    t
}

/// The QUIC client settings from the same rustls trust as TCP, offering
/// `h3` alone.
pub(crate) fn client_config(tls: &rustls::ClientConfig, window: u32) -> Result<quinn::ClientConfig> {
    let mut tls = tls.clone();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| Error::Tls(format!("QUIC needs TLS 1.3: {e}")))?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(Arc::new(transport_config(window)));
    cfg.version(QUIC_VERSION);
    Ok(cfg)
}

pub(crate) type H3Sender = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;
type H3Stream = h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

/// A response body from any of the transports.
///
/// Errors are boxed, so callers see one type: every caller turns a body
/// error into its message, as it did with hyper's alone.
pub enum ResponseBody {
    Hyper(Incoming),
    H3(Box<H3Body>),
}

/// An HTTP/3 response body: the request stream it arrives on. Dropping it
/// before the end asks the origin to stop sending (`STOP_SENDING`).
pub struct H3Body {
    stream: H3Stream,
    /// The connection stays open while its body is read, even if the pool
    /// lets the connection go meanwhile.
    _sender: H3Sender,
    ended: bool,
}

impl H3Body {
    pub(crate) fn new(stream: H3Stream, sender: H3Sender) -> Self {
        Self { stream, _sender: sender, ended: false }
    }
}

pub type BodyError = Box<dyn std::error::Error + Send + Sync>;

impl Body for ResponseBody {
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<std::result::Result<Frame<Bytes>, BodyError>>> {
        match self.get_mut() {
            ResponseBody::Hyper(b) => Pin::new(b).poll_frame(cx).map_err(Into::into),
            ResponseBody::H3(b) => {
                if b.ended {
                    return Poll::Ready(None);
                }
                match b.stream.poll_recv_data(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Ok(Some(mut buf))) => {
                        let data = buf.copy_to_bytes(buf.remaining());
                        Poll::Ready(Some(Ok(Frame::data(data))))
                    }
                    Poll::Ready(Ok(None)) => {
                        b.ended = true;
                        Poll::Ready(None)
                    }
                    Poll::Ready(Err(e)) => {
                        b.ended = true;
                        Poll::Ready(Some(Err(e.into())))
                    }
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            ResponseBody::Hyper(b) => b.is_end_stream(),
            ResponseBody::H3(b) => b.ended,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            ResponseBody::Hyper(b) => b.size_hint(),
            ResponseBody::H3(_) => SizeHint::default(),
        }
    }
}

/// Headers that belong to one HTTP/1 connection and are malformed in an
/// HTTP/3 request (RFC 9114 §4.2); `Host` travels as `:authority`.
pub(crate) fn strip_connection_headers(headers: &mut http::HeaderMap) {
    for name in ["connection", "keep-alive", "proxy-connection", "transfer-encoding", "upgrade", "host"] {
        headers.remove(name);
    }
    if headers.get(http::header::TE).is_some_and(|v| v != "trailers") {
        headers.remove(http::header::TE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alt_svc_max_age_beyond_the_clock_never_panics() {
        let now = Instant::now();
        note_alt_svc("ma-overflow.example", 443, [r#"h3=":443"; ma=18446744073709551615"#].into_iter(), now);
        let k = known().lock().unwrap();
        let e = k.get(&("ma-overflow.example".to_string(), 443)).expect("kept");
        assert!(e.until <= now + MAX_KEPT, "held to the bound");
        assert_eq!(e.port, 443);
    }

    /// No 0-RTT (O3-9): early data is replayable, and nothing here sends it.
    /// The trust QUIC is built from has it off, and building QUIC's settings
    /// leaves it off; the client never asks quinn for a 0-RTT connection.
    #[test]
    fn quic_never_sends_early_data() {
        let tls = crate::net::tls::client_config().unwrap();
        assert!(!tls.enable_early_data, "the shared trust has early data off");
        let mut copy = (*tls).clone();
        copy.alpn_protocols = vec![b"h3".to_vec()];
        assert!(!copy.enable_early_data);
        assert!(client_config(&tls, 1 << 20).is_ok());
        let source = include_str!("client.rs");
        assert!(!source.contains("into_0rtt"), "a 0-RTT connection is never asked for");
    }

    #[test]
    fn alt_svc_values_parse_as_rfc_7838_writes_them() {
        assert_eq!(parse_alt_svc("clear"), AltSvc::Clear);
        let AltSvc::Alternatives(a) = parse_alt_svc(r#"h3=":443"; ma=3600, h3-29=":443", h2="alt.example:8443"; persist=1"#) else {
            panic!()
        };
        assert_eq!(a.len(), 3);
        assert_eq!(a[0], Alternative { protocol: "h3".into(), host: None, port: 443, max_age: Duration::from_secs(3600) });
        assert_eq!(a[2].host.as_deref(), Some("alt.example"));
        assert_eq!(a[2].max_age, DEFAULT_MAX_AGE);
        // Malformed entries are skipped, not fatal.
        let AltSvc::Alternatives(a) = parse_alt_svc(r#"h3=":x", h3, =":1", h3=":0", h3="[::1]:4433""#) else { panic!() };
        assert_eq!(a, vec![Alternative { protocol: "h3".into(), host: Some("::1".into()), port: 4433, max_age: DEFAULT_MAX_AGE }]);
    }

    #[test]
    fn only_h3_on_the_same_host_is_remembered_and_a_new_answer_replaces_the_old() {
        let now = Instant::now();
        let id = InterfaceId::new(70_001);
        let host = "same-host.h3.test";
        note_alt_svc(host, 443, [r#"h3="other.example:443""#].into_iter(), now);
        assert_eq!(h3_port(id, host, 443, now), None, "another host is never taken");
        note_alt_svc(host, 443, [r#"h3-29=":443""#].into_iter(), now);
        assert_eq!(h3_port(id, host, 443, now), None, "drafts are not HTTP/3");
        note_alt_svc(host, 443, [r#"h3=":8443"; ma=60"#].into_iter(), now);
        assert_eq!(h3_port(id, host, 443, now), Some(8443));
        assert_eq!(h3_port(id, host, 443, now + Duration::from_secs(61)), None, "ma bounds it");
        note_alt_svc(host, 443, [r#"h3=":8443""#].into_iter(), now);
        note_alt_svc(host, 443, std::iter::empty(), now);
        assert_eq!(h3_port(id, host, 443, now), Some(8443), "a response saying nothing changes nothing");
        note_alt_svc(host, 443, [r#"h2=":443""#].into_iter(), now);
        assert_eq!(h3_port(id, host, 443, now), None, "a new Alt-Svc replaces the old");
        note_alt_svc(host, 443, [r#"h3=":8443""#].into_iter(), now);
        note_alt_svc(host, 443, ["clear"].into_iter(), now);
        assert_eq!(h3_port(id, host, 443, now), None, "clear forgets");
    }

    #[test]
    fn a_failure_falls_back_to_tcp_on_that_adapter_for_longer_each_time() {
        let now = Instant::now();
        let (a, b) = (InterfaceId::new(70_002), InterfaceId::new(70_003));
        let host = "broken.h3.test";
        note_alt_svc(host, 443, [r#"h3=":443""#].into_iter(), now);
        mark_broken(a, host, 443, now);
        assert_eq!(h3_port(a, host, 443, now), None);
        assert_eq!(h3_port(b, host, 443, now), Some(443), "another network may well pass UDP");
        assert_eq!(h3_port(a, host, 443, now + BROKEN_FIRST + Duration::from_secs(1)), Some(443));
        mark_broken(a, host, 443, now);
        assert_eq!(h3_port(a, host, 443, now + BROKEN_FIRST + Duration::from_secs(1)), None, "doubled");
        mark_working(a, host, 443);
        assert_eq!(h3_port(a, host, 443, now), Some(443));
    }

    #[test]
    fn the_address_that_answered_is_tried_first_next_time() {
        let id = InterfaceId::new(70_004);
        let host = "good-first.h3.test";
        let a: SocketAddr = "192.0.2.1:443".parse().unwrap();
        let b: SocketAddr = "192.0.2.2:443".parse().unwrap();
        let c: SocketAddr = "192.0.2.3:443".parse().unwrap();
        assert_eq!(good_first(id, host, 443, vec![a, b, c]), vec![a, b, c], "nothing known: the resolver's order");
        note_good_address(id, host, 443, c);
        assert_eq!(good_first(id, host, 443, vec![a, b, c]), vec![c, a, b]);
        assert_eq!(good_first(id, host, 443, vec![a, b]), vec![a, b], "an address no longer resolved is not invented");
        assert_eq!(good_first(InterfaceId::new(70_005), host, 443, vec![a, b, c]), vec![a, b, c], "per adapter");
    }

    #[test]
    fn connection_headers_never_reach_an_http3_request() {
        let mut h = http::HeaderMap::new();
        for (k, v) in [("connection", "keep-alive"), ("keep-alive", "5"), ("host", "x"), ("te", "gzip"), ("range", "bytes=0-1")] {
            h.insert(http::HeaderName::from_static(k), http::HeaderValue::from_static(v));
        }
        strip_connection_headers(&mut h);
        assert_eq!(h.len(), 1);
        assert!(h.contains_key("range"));
    }
}
