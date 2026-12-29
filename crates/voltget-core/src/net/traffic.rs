// SPDX-License-Identifier: AGPL-3.0-only
//! What VoltGet takes from the network, counted where it arrives: at the
//! socket (104).
//!
//! A response counts as received by whoever reads its body, and that is not
//! what it costs. Headers and TLS, the body of an error page, the rest of a
//! response given up half way: an adapter (and whoever bills it) counts them
//! all, and the reader sees none. So every connection is counted below TLS,
//! in three parts that stay apart:
//!
//! - `read`: bytes read from the socket. Measured.
//! - `unread`: bytes the system had received for the socket and nobody had
//!   read when it closed, from the system's own count of the connection
//!   (`SIO_TCP_INFO`, `TCP_INFO`). Measured.
//! - `in_air`: bytes the sender had sent, or went on sending until it heard
//!   of the close. No count of them exists on this computer, so they are
//!   estimated ([`in_air`]) and kept apart from what was measured.
//!
//! What this does not see: the TCP/IP and UDP headers themselves (about 3 %
//! of full packets), segments TCP sent twice, and name lookups.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// Bytes taken from the network, measured and estimated kept apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Traffic {
    /// Read from sockets.
    pub read: u64,
    /// Received by the system, never read: what was waiting when a
    /// connection was closed.
    pub unread: u64,
    /// Estimated: on its way when a connection was closed.
    pub in_air: u64,
}

impl Traffic {
    pub fn measured(&self) -> u64 {
        self.read.saturating_add(self.unread)
    }

    pub fn total(&self) -> u64 {
        self.measured().saturating_add(self.in_air)
    }

    fn add(&mut self, o: Traffic) {
        self.read = self.read.saturating_add(o.read);
        self.unread = self.unread.saturating_add(o.unread);
        self.in_air = self.in_air.saturating_add(o.in_air);
    }
}

impl std::iter::Sum for Traffic {
    fn sum<I: Iterator<Item = Traffic>>(iter: I) -> Self {
        iter.fold(Traffic::default(), |mut a, b| {
            a.add(b);
            a
        })
    }
}

/// How many handshakes back a meter looks for the longest round trip.
const ROUND_TRIPS: usize = 8;
/// No round trip counts for more than this.
const MAX_ROUND_TRIP: Duration = Duration::from_secs(2);

/// One client's connections, counted together.
#[derive(Debug, Default)]
pub struct Meter {
    read: AtomicU64,
    unread: AtomicU64,
    in_air: AtomicU64,
    /// The round trips of the latest connections' handshakes. One made while
    /// the link is busy includes the queue ahead of the link, as the bytes a
    /// close leaves in the air do: the longest is the one to go by.
    round_trips: Mutex<VecDeque<Duration>>,
    /// The shortest round trip to each peer: the way there with no queue.
    bases: Mutex<Vec<(Peer, Duration)>>,
}

/// The other end of a connection, and whether it passes bytes on from
/// further away.
type Peer = (IpAddr, bool);

/// A round trip with no queue on the way, and with the one a download makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Trips {
    base: Duration,
    loaded: Duration,
}

/// Peers a meter remembers the shortest round trip to.
const PEERS: usize = 32;

impl Meter {
    pub fn traffic(&self) -> Traffic {
        Traffic { read: self.read.load(Ordering::Relaxed), unread: self.unread.load(Ordering::Relaxed), in_air: self.in_air.load(Ordering::Relaxed) }
    }

    /// Bytes taken over a connection that is not this process's, as whoever
    /// made it says.
    pub fn took(&self, bytes: u64) {
        self.read.fetch_add(bytes, Ordering::Relaxed);
    }

    fn note_round_trip(&self, t: Duration) {
        if t > MAX_ROUND_TRIP {
            return;
        }
        let mut r = self.round_trips.lock().unwrap();
        if r.len() == ROUND_TRIPS {
            r.pop_front();
        }
        r.push_back(t);
    }

    fn note_base(&self, peer: Peer, t: Duration) {
        let mut b = self.bases.lock().unwrap();
        match b.iter_mut().find(|(p, _)| *p == peer) {
            Some((_, base)) => *base = (*base).min(t),
            None => {
                if b.len() == PEERS {
                    b.remove(0);
                }
                b.push((peer, t));
            }
        }
    }

    /// A round trip to `peer`, as it is with a download on the way and
    /// without one.
    ///
    /// That fills the queue ahead of its own link, which a handshake sees
    /// only when one happens to be made meanwhile: measured on a real line
    /// (2026-12-14, four closes against the adapter's own count), what still
    /// arrived after a close was 1.4 to 1.9 times what had come in during
    /// one round trip of a handshake made before. So: the longest seen
    /// lately, and at least twice the shortest.
    fn trips(&self, peer: Peer) -> Trips {
        let longest = self.round_trips.lock().unwrap().iter().copied().max().unwrap_or_default();
        let base = self.bases.lock().unwrap().iter().find(|(p, _)| *p == peer).map_or(longest, |(_, t)| *t);
        Trips { base, loaded: longest.max(2 * base) }
    }
}

/// Everything one download takes from the network, over all its runs, by
/// adapter: each client made for it counts here ([`super::ClientConfigOpts::traffic`]).
/// It outlives the runs, so what arrives while a run's connections close is
/// counted as well.
#[derive(Debug, Default)]
pub struct Book(Mutex<Pages>);

#[derive(Debug, Default)]
struct Pages {
    /// Clients still in use.
    open: Vec<(String, Arc<Meter>)>,
    /// What clients since gone took.
    closed: Vec<(String, Traffic)>,
}

impl Book {
    /// Count `meter`, all of it, under `adapter`. Once, however often asked.
    pub fn open(&self, adapter: &str, meter: &Arc<Meter>) {
        let mut p = self.0.lock().unwrap();
        if p.open.iter().any(|(_, m)| Arc::ptr_eq(m, meter)) {
            return;
        }
        // Meters nobody else holds have counted their last.
        let Pages { open, closed } = &mut *p;
        open.retain(|(name, m)| {
            let live = Arc::strong_count(m) > 1;
            if !live {
                add_to(closed, name, m.traffic());
            }
            live
        });
        open.push((adapter.to_string(), meter.clone()));
    }

    /// What each adapter has carried so far.
    pub fn by_adapter(&self) -> Vec<(String, Traffic)> {
        let p = self.0.lock().unwrap();
        let mut sum = p.closed.clone();
        for (name, m) in &p.open {
            add_to(&mut sum, name, m.traffic());
        }
        sum
    }

    pub fn total(&self) -> Traffic {
        self.by_adapter().into_iter().map(|(_, t)| t).sum()
    }

    /// No connection is left that could still add to it.
    pub fn is_settled(&self) -> bool {
        self.0.lock().unwrap().open.iter().all(|(_, m)| Arc::strong_count(m) == 1)
    }
}

fn add_to(sums: &mut Vec<(String, Traffic)>, name: &str, t: Traffic) {
    match sums.iter_mut().find(|(n, _)| n == name) {
        Some((_, sum)) => sum.add(t),
        None => sums.push((name.to_string(), t)),
    }
}

/// The [`Book`] a client's traffic goes into, if any. Never a difference
/// between two sets of client options: it changes nothing about how a
/// connection is made.
#[derive(Debug, Clone, Default)]
pub struct BookRef(pub Option<Arc<Book>>);

impl PartialEq for BookRef {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// What one connection still expects, set by whoever sends requests on it
/// and read when it closes.
#[derive(Debug, Default)]
pub(crate) struct Due {
    read: AtomicU64,
    /// `None` before the first request: no bound is known.
    expected: Mutex<Option<Expected>>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Expected {
    /// `read` when the latest request was sent.
    asked_at: u64,
    /// Requests whose answer has not begun.
    unanswered: u32,
    /// `read` once every answered response has arrived in full.
    until: u64,
    /// A response did not say how long it is.
    no_length: bool,
}

impl Due {
    /// A request goes out now: what its response brings starts here, however
    /// much of it arrives along with the head. `alone`: the connection
    /// carries one response at a time (HTTP/1.1), and those before are over.
    /// Otherwise (HTTP/2, HTTP/3) it adds to what the others still bring.
    pub(crate) fn asking(&self, alone: bool) {
        let mut e = self.expected.lock().unwrap();
        let had = e.filter(|_| !alone).unwrap_or_default();
        *e = Some(Expected { asked_at: self.read.load(Ordering::Relaxed), unanswered: had.unanswered + 1, ..had });
    }

    /// Its response has a body of `len` bytes.
    pub(crate) fn answered(&self, len: Option<u64>) {
        if let Some(e) = self.expected.lock().unwrap().as_mut() {
            e.unanswered = e.unanswered.saturating_sub(1);
            e.no_length |= len.is_none();
            e.until = e.until.max(e.asked_at).saturating_add(len.unwrap_or(0));
        }
    }

    fn owed(&self, arrived: u64) -> u64 {
        match *self.expected.lock().unwrap() {
            Some(e) if e.unanswered == 0 && !e.no_length => e.until.saturating_sub(arrived),
            _ => u64::MAX,
        }
    }
}

/// When a connection's bytes arrived, lately.
#[derive(Debug, Default)]
struct Arrivals {
    /// The connection's count at an instant, oldest first: what the system
    /// had received for it, read or not, where the system says.
    marks: VecDeque<(Instant, u64)>,
    first: Option<Instant>,
}

impl Arrivals {
    const EVERY: Duration = Duration::from_millis(10);

    /// The connection opens `now`: the system has received nothing for it,
    /// so what comes before the first read is counted as coming then.
    fn opened(&mut self, now: Instant) {
        self.marks.push_back((now, 0));
    }

    /// A mark taken `now` would be kept.
    fn wants(&self, now: Instant) -> bool {
        self.marks.back().is_none_or(|(at, _)| now.duration_since(*at) >= Self::EVERY)
    }

    fn note(&mut self, now: Instant, before: u64) {
        self.first.get_or_insert(now);
        if self.wants(now) {
            self.marks.push_back((now, before));
            while self.marks.len() > 2 && now.duration_since(self.marks[1].0) > 2 * MAX_ROUND_TRIP {
                self.marks.pop_front();
            }
        }
    }

    /// The count as it stood at `at`, with `count` the count `now`: what
    /// came in between the marks on either side of `at` is taken to have
    /// come in evenly. Marks are taken at reads, and reads can be far apart:
    /// a busy machine, or reading stopped, as when a download is removed.
    /// (105; before, the next mark's count was taken, and what came in from
    /// `at` to it counted as before the last round trip.)
    fn count_at(&self, at: Instant, now: Instant, count: u64) -> u64 {
        let ((t1, n1), (t2, n2)) = match self.marks.iter().position(|(t, _)| *t >= at) {
            Some(0) => return self.marks[0].1,
            Some(i) => (self.marks[i - 1], self.marks[i]),
            None => match self.marks.back() {
                Some(&last) => (last, (now, count)),
                None => return count,
            },
        };
        if t2 <= t1 || n2 <= n1 {
            return n2;
        }
        let share = at.duration_since(t1).as_secs_f64() / t2.duration_since(t1).as_secs_f64();
        n1 + ((n2 - n1) as f64 * share) as u64
    }

    /// How long ago the last mark was taken.
    fn quiet(&self, now: Instant) -> Duration {
        self.marks.back().map_or(Duration::ZERO, |(t, _)| now.saturating_duration_since(*t))
    }
}

/// What the system's receive side knows of how much arrives at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Window {
    /// About what arrives in one round trip, the queue ahead of the link
    /// included: the figure the receive window is sized by.
    per_trip: u64,
    /// The most the peer may send before it hears from this end again.
    limit: Option<u64>,
}

/// Bytes still on their way to a connection that closes now, `arrived` bytes
/// after it opened.
///
/// The sender hears of the close half a round trip from now, and what it sent
/// until then takes another half to get here: one round trip's worth, so what
/// came in during the last one ([`Meter::trips`]), held to what
/// the system's receive side says one really brings. On the real line above
/// that came to 9 to 24 % more than what arrived, never less. While the
/// connection is young its sender still doubles its rate each time, and so
/// does this. Never more than the sender still owed or was allowed to send.
fn in_air(seen: &Arrivals, arrived: u64, owed: u64, window: Option<Window>, trips: Trips, now: Instant) -> u64 {
    let round_trip = trips.loaded;
    if round_trip.is_zero() || owed == 0 {
        return 0;
    }
    let within = |d: Duration| arrived.saturating_sub(now.checked_sub(d).map_or(0, |t| seen.count_at(t, now, arrived)));
    let (last, two) = (within(round_trip), within(2 * round_trip));
    let young = seen.first.is_none_or(|f| now.duration_since(f) < 8 * trips.base);
    let next = if young {
        // What the next round trip brings if it grows as the last one did.
        last.saturating_add(last.saturating_sub(two - last))
    } else {
        last.min(window.map_or(u64::MAX, |w| w.per_trip.max(last / 2)))
    };
    let air = next.min(owed).min(window.and_then(|w| w.limit).unwrap_or(u64::MAX));
    tracing::debug!(
        target: "voltget::traffic",
        arrived, last, two, young, air,
        owed = (owed != u64::MAX).then_some(owed),
        round_trip_ms = round_trip.as_millis() as u64,
        quiet_ms = seen.quiet(now).as_millis() as u64,
        per_trip = window.map(|w| w.per_trip),
        "in the air at a close"
    );
    air
}

/// What the system counts of one TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TcpCount {
    received: u64,
    round_trip: Duration,
    window: Window,
}

#[cfg(windows)]
fn tcp_count(s: &TcpStream) -> Option<TcpCount> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{WSAIoctl, SIO_TCP_INFO, TCP_INFO_v0};
    let version: u32 = 0;
    // SAFETY: plain data, all zeroes is a value of it.
    let mut info: TCP_INFO_v0 = unsafe { std::mem::zeroed() };
    let mut got: u32 = 0;
    // SAFETY: the socket is open for as long as `s` is borrowed; both
    // buffers are valid for the sizes given; no overlapped structure, so the
    // call is complete when it returns.
    let r = unsafe {
        WSAIoctl(
            s.as_raw_socket() as _,
            SIO_TCP_INFO,
            (&raw const version).cast(),
            size_of::<u32>() as u32,
            (&raw mut info).cast(),
            size_of::<TCP_INFO_v0>() as u32,
            &raw mut got,
            std::ptr::null_mut(),
            None,
        )
    };
    (r == 0 && got as usize >= size_of::<TCP_INFO_v0>()).then(|| TcpCount {
        received: info.BytesIn,
        round_trip: Duration::from_micros(info.RttUs.into()),
        // Windows keeps the buffer at twice what a round trip brings.
        window: Window { per_trip: u64::from(info.RcvBuf) / 2, limit: Some(info.RcvWnd.into()) },
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn tcp_count(s: &TcpStream) -> Option<TcpCount> {
    use std::os::fd::AsRawFd;
    // The kernel's `struct tcp_info` only ever grows at its end: these
    // places are fixed (`tcpi_rtt`, `tcpi_rcv_rtt`, `tcpi_rcv_space`, and
    // `tcpi_bytes_received` from 4.1 on).
    const RTT: usize = 68;
    const RCV_RTT: usize = 92;
    const RCV_SPACE: usize = 96;
    const RECEIVED: usize = 128;
    let mut raw = [0u8; RECEIVED + 8];
    let mut len = raw.len() as libc::socklen_t;
    // SAFETY: the descriptor is open for as long as `s` is borrowed, and the
    // kernel writes at most `len` bytes.
    let r = unsafe { libc::getsockopt(s.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_INFO, raw.as_mut_ptr().cast(), &raw mut len) };
    let word = |at: usize| u32::from_ne_bytes(raw[at..at + 4].try_into().expect("four bytes"));
    // The kernel never offers the peer more room than the receive buffer
    // has, so the buffer bounds what can be on its way (B-04; Windows reads
    // the window itself). `SO_RCVBUF` reads back the kernel's own, doubled
    // figure: an upper bound, never less than the window.
    let mut buffer: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: as above; the kernel writes one int.
    let b = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, (&raw mut buffer).cast(), &raw mut size) };
    let limit = (b == 0 && buffer > 0).then_some(buffer as u64);
    (r == 0 && len as usize == raw.len()).then(|| TcpCount {
        received: u64::from_ne_bytes(raw[RECEIVED..].try_into().expect("eight bytes")),
        // The receive side's own measure sees the queue a download fills.
        round_trip: Duration::from_micros(word(RTT).max(word(RCV_RTT)).into()),
        window: Window { per_trip: word(RCV_SPACE).into(), limit },
    })
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
fn tcp_count(_: &TcpStream) -> Option<TcpCount> {
    None
}

/// A TCP connection that counts what it takes from the network.
pub struct Socket {
    inner: TcpStream,
    meter: Arc<Meter>,
    due: Arc<Due>,
    arrivals: Arrivals,
    read: u64,
    /// The other end has ended or broken off the connection: nothing more
    /// is on its way.
    ended: bool,
    /// The other end is on this computer, and the system's measures of the
    /// connection say nothing of any network.
    near: bool,
    /// And nothing is behind it: no byte of it is ever in the air.
    local: bool,
    hello: Hello,
    peer: Peer,
    /// The longest round trip this connection itself has timed, until it is
    /// noted as one to its peer.
    trip: Option<Duration>,
}

/// A TLS handshake's first round trip, timed: its first message is answered
/// as soon as it arrives, however busy the server behind it is. The way past
/// anything that answers the TCP handshake in the server's place (a VPN's
/// own network stack), where the system's measure stops.
#[derive(Debug, Clone, Copy)]
enum Hello {
    /// Not TLS, or already timed.
    No,
    Next,
    Sent(Instant),
}

impl Socket {
    /// A connection just made, `took` from its start.
    pub fn new(inner: TcpStream, meter: Arc<Meter>, took: Duration) -> Self {
        let peer = inner.peer_addr().map_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), |a| a.ip().to_canonical());
        let local = peer.is_loopback();
        let mut trip = None;
        if !local {
            // The system's own measure of the handshake is the network's
            // alone; the time the caller saw is the next best.
            let measured = tcp_count(&inner).map(|c| c.round_trip).filter(|t| !t.is_zero());
            let t = measured.unwrap_or(took);
            meter.note_round_trip(t);
            trip = Some(t);
        }
        let mut arrivals = Arrivals::default();
        arrivals.opened(Instant::now());
        Self { inner, meter, due: Arc::default(), arrivals, read: 0, ended: false, near: local, local, hello: Hello::No, peer: (peer, false), trip }
    }

    /// A proxy at the other end passes bytes on from further away: `took`
    /// is how long it needed to reach there.
    pub fn relayed(&mut self, took: Duration) {
        self.local = false;
        self.peer.1 = true;
        self.trip = Some(took);
        self.meter.note_round_trip(took);
    }

    /// A TLS handshake starts now.
    pub(crate) fn hello_next(&mut self) {
        if !self.local {
            self.hello = Hello::Next;
        }
    }

    pub(crate) fn due(&self) -> Arc<Due> {
        self.due.clone()
    }

    /// Close with an RST: what is unsent and unread is thrown away.
    pub(crate) fn reset_on_close(&self) {
        // Zero linger: the close never blocks.
        let _ = self.inner.set_zero_linger();
    }

    pub fn get_ref(&self) -> &TcpStream {
        &self.inner
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let count = tcp_count(&self.inner);
        let arrived = count.map_or(self.read, |c| c.received.max(self.read));
        self.meter.unread.fetch_add(arrived - self.read, Ordering::Relaxed);
        if !self.local && !self.ended {
            let (mut trips, mut window) = (self.meter.trips(self.peer), None);
            if let Some(c) = count.filter(|_| !self.near) {
                trips.loaded = trips.loaded.max(c.round_trip.min(MAX_ROUND_TRIP));
                window = Some(c.window);
            }
            let air = in_air(&self.arrivals, arrived, self.due.owed(arrived), window, trips, Instant::now());
            self.meter.in_air.fetch_add(air, Ordering::Relaxed);
        }
    }
}

impl AsyncRead for Socket {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let (before, room) = (buf.filled().len(), buf.remaining() > 0);
        let polled = Pin::new(&mut this.inner).poll_read(cx, buf);
        let got = buf.filled().len().saturating_sub(before) as u64;
        this.ended |= match &polled {
            Poll::Ready(Ok(())) => got == 0 && room,
            Poll::Ready(Err(_)) => true,
            Poll::Pending => false,
        };
        if got > 0 {
            let now = Instant::now();
            if let Hello::Sent(at) = this.hello {
                this.hello = Hello::No;
                let t = now.duration_since(at);
                this.meter.note_round_trip(t);
                this.trip = this.trip.map(|had| had.max(t));
            }
            if let Some(t) = this.trip.take() {
                this.meter.note_base(this.peer, t);
            }
            // The system's count, not what was read: `arrived` at the close
            // is the system's too, and what it held unread a round trip ago
            // did not come in during that round trip (105).
            let count = if this.local || !this.arrivals.wants(now) {
                this.read
            } else {
                tcp_count(&this.inner).map_or(this.read, |c| c.received.max(this.read))
            };
            this.arrivals.note(now, count);
            this.read += got;
            this.due.read.store(this.read, Ordering::Relaxed);
            this.meter.read.fetch_add(got, Ordering::Relaxed);
        }
        polled
    }
}

impl AsyncWrite for Socket {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if matches!(this.hello, Hello::Next) {
            this.hello = Hello::Sent(Instant::now());
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if matches!(this.hello, Hello::Next) {
            this.hello = Hello::Sent(Instant::now());
        }
        Pin::new(&mut this.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// A QUIC connection's UDP socket, counted as a TCP connection is.
#[derive(Debug)]
pub(crate) struct UdpMeter {
    inner: Arc<dyn quinn::AsyncUdpSocket>,
    meter: Arc<Meter>,
    due: Arc<Due>,
    arrivals: Mutex<Arrivals>,
    local: bool,
    peer: Peer,
}

impl UdpMeter {
    pub(crate) fn new(inner: Arc<dyn quinn::AsyncUdpSocket>, meter: Arc<Meter>, peer: SocketAddr) -> Self {
        let peer = peer.ip().to_canonical();
        Self { inner, meter, due: Arc::default(), arrivals: Mutex::default(), local: peer.is_loopback(), peer: (peer, false) }
    }

    pub(crate) fn due(&self) -> Arc<Due> {
        self.due.clone()
    }

    /// The handshake completed, with this round trip.
    pub(crate) fn connected(&self, round_trip: Duration) {
        if !self.local {
            self.meter.note_round_trip(round_trip);
            self.meter.note_base(self.peer, round_trip);
        }
    }
}

impl Drop for UdpMeter {
    fn drop(&mut self) {
        if !self.local {
            let arrived = self.due.read.load(Ordering::Relaxed);
            let seen = self.arrivals.get_mut().unwrap();
            let air = in_air(seen, arrived, self.due.owed(arrived), None, self.meter.trips(self.peer), Instant::now());
            self.meter.in_air.fetch_add(air, Ordering::Relaxed);
        }
    }
}

impl quinn::AsyncUdpSocket for UdpMeter {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn quinn::UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &quinn::udp::Transmit) -> io::Result<()> {
        self.inner.try_send(transmit)
    }

    fn poll_recv(&self, cx: &mut Context, bufs: &mut [io::IoSliceMut<'_>], meta: &mut [quinn::udp::RecvMeta]) -> Poll<io::Result<usize>> {
        let polled = self.inner.poll_recv(cx, bufs, meta);
        if let Poll::Ready(Ok(n)) = &polled {
            let got: u64 = meta[..*n].iter().map(|m| m.len as u64).sum();
            if got > 0 {
                let before = self.due.read.fetch_add(got, Ordering::Relaxed);
                self.arrivals.lock().unwrap().note(Instant::now(), before);
                self.meter.read.fetch_add(got, Ordering::Relaxed);
            }
        }
        polled
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: u64 = 1024;
    const TRIP: Duration = Duration::from_millis(50);
    const TRIPS: Trips = Trips { base: TRIP, loaded: TRIP };

    /// A connection that received `rate` bytes every 10 ms for `secs`, read
    /// as they came: the system's count at each read, the last one now.
    fn steady(rate: u64, secs: f64) -> (Arrivals, u64, Instant) {
        let start = Instant::now();
        let (mut seen, mut got) = (Arrivals::default(), 0);
        let steps = (secs * 100.0) as u32;
        for i in 1..=steps {
            got += rate;
            seen.note(start + i * Duration::from_millis(10), got);
        }
        (seen, got, start + steps * Duration::from_millis(10))
    }

    #[test]
    fn what_is_in_the_air_is_a_round_trips_worth_within_its_bounds() {
        let (seen, got, now) = steady(64 * KIB, 5.0);
        let air = |owed, window, trip| in_air(&seen, got, owed, window, Trips { base: trip, loaded: trip }, now);
        assert_eq!(air(u64::MAX, None, TRIP), 320 * KIB);
        // Held to what the system says a round trip brings, within reason:
        // the round trip is taken at up to twice a handshake's.
        assert_eq!(air(u64::MAX, Some(Window { per_trip: 200 * KIB, limit: None }), TRIP), 200 * KIB);
        assert_eq!(air(u64::MAX, Some(Window { per_trip: KIB, limit: None }), TRIP), 160 * KIB);
        // A peer that may send nothing sends nothing.
        assert_eq!(air(u64::MAX, Some(Window { per_trip: 400 * KIB, limit: Some(0) }), TRIP), 0);
        // Never more than was still owed: nothing, once a response is in.
        assert_eq!(air(100, None, TRIP), 100);
        assert_eq!(air(0, None, TRIP), 0);
        // No distance, nothing on its way.
        assert_eq!(air(u64::MAX, None, Duration::ZERO), 0);
    }

    #[test]
    fn a_loaded_round_trip_is_the_longest_seen_and_at_least_twice_the_shortest() {
        let ms = Duration::from_millis;
        let (here, there): (Peer, Peer) = (([192, 0, 2, 1].into(), false), ([192, 0, 2, 2].into(), false));
        let m = Meter::default();
        assert_eq!(m.trips(here).loaded, Duration::ZERO);
        m.note_round_trip(ms(50));
        m.note_base(here, ms(50));
        assert_eq!(m.trips(here).loaded, ms(100), "nothing has seen the queue yet");
        m.note_round_trip(ms(180));
        m.note_base(here, ms(180));
        assert_eq!(m.trips(here).loaded, ms(180), "one has");
        m.note_round_trip(Duration::from_secs(60));
        assert_eq!(m.trips(here).loaded, ms(180), "that was no round trip");
        m.note_base(there, ms(200));
        assert_eq!(m.trips(there).loaded, ms(400), "another peer, further away");
        for _ in 0..ROUND_TRIPS {
            m.note_round_trip(ms(60));
        }
        assert_eq!(m.trips(here).loaded, ms(100), "the queue is gone");
    }

    /// Reading stopped, the system went on receiving until the close: a
    /// round trip's worth of that is in the air too.
    #[test]
    fn what_came_in_after_the_last_read_counts_as_arriving_evenly() {
        let (seen, got, now) = steady(64 * KIB, 5.0);
        // 200 ms more at the same rate, nobody reading.
        let later = now + Duration::from_millis(200);
        // Within a byte or two: instants are counted in ticks.
        let air = in_air(&seen, got + 20 * 64 * KIB, u64::MAX, None, TRIPS, later);
        assert!(air.abs_diff(320 * KIB) <= 2, "{air}");
    }

    /// Reads 100 ms apart, as on a busy machine: what came in between them
    /// is spread over the gap, not all put before the last round trip.
    #[test]
    fn what_came_in_between_two_far_apart_reads_is_spread_between_them() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut seen = Arrivals::default();
        seen.opened(start);
        // 64 KiB every 10 ms all along; read at 0 ms and 100 ms only.
        seen.note(start, 0);
        seen.note(start + ms(100), 640 * KIB);
        // Closed at 100 ms: the last 50 ms brought half.
        assert_eq!(in_air(&seen, 640 * KIB, u64::MAX, None, Trips { base: TRIP, loaded: TRIP }, start + ms(100)), 320 * KIB);
    }

    #[test]
    fn a_connection_idle_for_a_while_has_nothing_in_the_air() {
        let (seen, got, now) = steady(64 * KIB, 5.0);
        assert_eq!(in_air(&seen, got, u64::MAX, None, TRIPS, now + 3 * TRIP), 0);
    }

    #[test]
    fn a_young_connection_is_expected_to_go_on_doubling() {
        let start = Instant::now();
        let mut seen = Arrivals::default();
        let ms = |n| start + Duration::from_millis(n);
        // 10, 20, 40 KiB, a round trip apart, closed as the third ends.
        // (Before 105 it closed at 149 ms; the count a round trip back came
        // from the next mark then, and is spread between the two now.)
        seen.note(ms(0), 0);
        seen.note(ms(50), 10 * KIB);
        seen.note(ms(100), 30 * KIB);
        assert_eq!(in_air(&seen, 70 * KIB, u64::MAX, None, TRIPS, ms(150)), 60 * KIB);
    }

    #[test]
    fn a_response_is_due_up_to_its_length_however_much_came_with_its_head() {
        let due = Due::default();
        assert_eq!(due.owed(5), u64::MAX);
        due.read.store(1_000, Ordering::Relaxed);
        due.asking(true);
        assert_eq!(due.owed(1_000), u64::MAX, "nothing says how long the answer is");
        // Head and body came in one read.
        due.read.store(1_900, Ordering::Relaxed);
        due.answered(Some(900));
        assert_eq!(due.owed(1_900), 0);
        assert_eq!(due.owed(1_500), 400);
        due.asking(true);
        due.answered(None);
        assert_eq!(due.owed(1_900), u64::MAX, "no length: no bound");
        due.asking(true);
        due.answered(Some(100));
        assert_eq!(due.owed(1_950), 50, "the one without a length is over");
    }

    /// Several responses at once on one connection (HTTP/2): what is due is
    /// all of them, not the latest alone.
    #[test]
    fn responses_side_by_side_are_all_due() {
        let due = Due::default();
        for _ in 0..4 {
            due.asking(false);
        }
        assert_eq!(due.owed(0), u64::MAX);
        for _ in 0..4 {
            due.answered(Some(1_000));
        }
        assert_eq!(due.owed(0), 4_000);
        due.read.store(3_500, Ordering::Relaxed);
        assert_eq!(due.owed(3_500), 500);
        due.asking(false);
        due.answered(Some(1_000));
        assert_eq!(due.owed(3_500), 1_500);
    }

    #[test]
    fn a_book_counts_each_client_once_and_keeps_what_the_gone_ones_took() {
        let book = Book::default();
        let first = Arc::<Meter>::default();
        book.open("Wi-Fi", &first);
        book.open("Wi-Fi", &first);
        first.read.fetch_add(100, Ordering::Relaxed);
        first.in_air.fetch_add(7, Ordering::Relaxed);
        assert_eq!(book.total(), Traffic { read: 100, unread: 0, in_air: 7 });
        assert!(!book.is_settled());
        drop(first);
        assert!(book.is_settled());
        let next = Arc::<Meter>::default();
        book.open("Wi-Fi", &next);
        let other = Arc::<Meter>::default();
        book.open("Ethernet", &other);
        next.read.fetch_add(10, Ordering::Relaxed);
        other.unread.fetch_add(1, Ordering::Relaxed);
        let by = book.by_adapter();
        assert_eq!(by.len(), 2);
        assert_eq!(book.total(), Traffic { read: 110, unread: 1, in_air: 7 });
        assert_eq!(book.0.lock().unwrap().open.len(), 2, "the gone one is folded away");
    }

    /// What the system received for a connection nobody read from is counted
    /// when it closes, to the byte; and nothing is in the air on one
    /// computer.
    #[tokio::test]
    async fn bytes_nobody_read_are_counted_when_the_connection_closes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mine, theirs) = tokio::join!(TcpStream::connect(l.local_addr().unwrap()), l.accept());
        let (mine, (mut theirs, _)) = (mine.unwrap(), theirs.unwrap());
        let meter = Arc::<Meter>::default();
        let mut s = Socket::new(mine, meter.clone(), Duration::from_millis(1));
        theirs.write_all(&[1u8; 30_000]).await.unwrap();
        let mut some = [0u8; 10_000];
        s.read_exact(&mut some).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(meter.traffic(), Traffic { read: 10_000, unread: 0, in_air: 0 });
        drop(s);
        assert_eq!(meter.traffic(), Traffic { read: 10_000, unread: 20_000, in_air: 0 });
    }

    /// B-04: on Linux and Android what can be in the air at a close is
    /// bounded by the connection's receive buffer, as the system reads it
    /// back; and a young connection's doubling stays under it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn the_receive_buffer_bounds_what_can_be_in_the_air() {
        use std::os::fd::AsRawFd;
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mine, theirs) = tokio::join!(TcpStream::connect(l.local_addr().unwrap()), l.accept());
        let (mine, _theirs) = (mine.unwrap(), theirs.unwrap());
        let set: libc::c_int = 64 * 1024;
        // SAFETY: an open socket, one int in.
        let r = unsafe { libc::setsockopt(mine.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, (&raw const set).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
        assert_eq!(r, 0);
        let (mut got, mut size): (libc::c_int, libc::socklen_t) = (0, size_of::<libc::c_int>() as libc::socklen_t);
        // SAFETY: as above, one int out.
        assert_eq!(unsafe { libc::getsockopt(mine.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, (&raw mut got).cast(), &raw mut size) }, 0);
        let count = tcp_count(&mine).expect("the system's figures for a TCP connection");
        assert_eq!(count.window.limit, Some(got as u64), "the buffer the system reads back");
        assert!(got as u64 >= u64::from(set as u32), "{got}");
        // Young and fast, 8 MB/s: without the bound the estimate is what the
        // last round trip brought, 400 kB, three times the buffer.
        let (seen, arrived, now) = steady(80_000, 0.3);
        let air = in_air(&seen, arrived, u64::MAX, Some(count.window), Trips { base: TRIP, loaded: TRIP }, now);
        assert!(air <= got as u64, "{air} in the air, more than the buffer {got}");
    }

    /// Bytes the system has held unread since long before the close are
    /// counted once, as unread: they did not come in during the last round
    /// trip, so they say nothing of what is still on its way. (Before 105
    /// they were counted in the air as well, twice over while the
    /// connection was young.)
    #[tokio::test]
    async fn bytes_waiting_unread_are_not_also_in_the_air() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mine, theirs) = tokio::join!(TcpStream::connect(l.local_addr().unwrap()), l.accept());
        let (mine, (mut theirs, _)) = (mine.unwrap(), theirs.unwrap());
        let meter = Arc::<Meter>::default();
        let mut s = Socket::new(mine, meter.clone(), Duration::from_millis(1));
        // As through a proxy 200 ms from the server: a round trip of 400 ms.
        s.relayed(Duration::from_millis(200));
        theirs.write_all(&[1u8; 60_000]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut some = [0u8; 10_000];
        s.read_exact(&mut some).await.unwrap();
        // Nothing more arrives for longer than a round trip; then one more
        // read, and the close.
        tokio::time::sleep(Duration::from_millis(600)).await;
        s.read_exact(&mut some).await.unwrap();
        drop(s);
        assert_eq!(meter.traffic(), Traffic { read: 20_000, unread: 40_000, in_air: 0 });
    }

    /// A close of this end's leaves bytes on their way, the other end's
    /// does not: who ends a connection sends no more on it.
    #[tokio::test]
    async fn nothing_is_in_the_air_once_the_other_end_has_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for theirs_first in [false, true] {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (mine, theirs) = tokio::join!(TcpStream::connect(l.local_addr().unwrap()), l.accept());
            let (mine, (mut theirs, _)) = (mine.unwrap(), theirs.unwrap());
            let meter = Arc::<Meter>::default();
            let mut s = Socket::new(mine, meter.clone(), Duration::from_millis(1));
            // As through a proxy 200 ms from the server: bytes are under way.
            s.relayed(Duration::from_millis(200));
            let mut some = vec![0u8; 50_000];
            theirs.write_all(&[1u8; 50_000]).await.unwrap();
            s.read_exact(&mut some).await.unwrap();
            if theirs_first {
                drop(theirs);
                assert_eq!(s.read(&mut some).await.unwrap(), 0);
            }
            drop(s);
            assert_eq!(meter.traffic().in_air > 0, !theirs_first, "{:?}", meter.traffic());
        }
    }
}
