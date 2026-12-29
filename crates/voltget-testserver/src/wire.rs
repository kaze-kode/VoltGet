// SPDX-License-Identifier: AGPL-3.0-only
//! A network link that counts what crossed it: the truth a download's own
//! traffic count is compared with (104).
//!
//! [`TestOrigin`](crate::TestOrigin) counts what it handed to its sockets,
//! which is not what reached the client: when a response is cut short, part of
//! it is still at the origin. [`WireLink`] stands between the two and counts,
//! per client address, every byte that arrived at the client's end of the
//! link, whether or not anything there still wanted it. That is what a
//! provider bills, before TCP/IP headers.
//!
//! * The link has a round trip, a bandwidth all connections of one client
//!   address share (a queue: what does not fit waits, as at a busy router) and
//!   a window: at most that much is under way on one connection.
//! * A client that speaks SOCKS5 to it is connected to the same origin, and
//!   its `CONNECT` is answered after the link's round trip, the queue ahead
//!   of it included: so a client can learn how far away the origin is, which
//!   the loopback connection to the link itself does not tell.
//! * When the client closes a connection, what is under way still arrives,
//!   and the origin goes on sending for half a round trip more, until the
//!   close has reached it.

use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use tokio::time::Instant;

/// What a [`WireLink`] is like.
#[derive(Debug, Clone, Copy)]
pub struct WireSpec {
    pub rtt: Duration,
    /// Bytes a second towards one client address; 0: as fast as it goes.
    pub bps: u64,
    /// Most bytes under way to the client on one connection.
    pub window: usize,
    /// How far the router ahead of the link lets its queue grow; what does
    /// not fit waits at the origin, as congestion control makes it.
    pub queue: Duration,
}

#[derive(Default)]
struct Seen {
    crossed: AtomicU64,
    after_close: AtomicU64,
    /// The most a delivery came after its time, in microseconds: the link
    /// itself fell behind (a busy machine), and its queue was longer than
    /// its spec says.
    behind_us: AtomicU64,
    by_client: Mutex<BTreeMap<IpAddr, u64>>,
    /// When the link to each client is free again.
    free_at: Mutex<BTreeMap<IpAddr, Instant>>,
}

impl Seen {
    fn arrived(&self, client: IpAddr, n: u64, closed: bool) {
        self.crossed.fetch_add(n, Ordering::Relaxed);
        *self.by_client.lock().unwrap().entry(client).or_default() += n;
        if closed {
            self.after_close.fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// See the [module](self).
pub struct WireLink {
    addr: SocketAddr,
    seen: Arc<Seen>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for WireLink {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

impl WireLink {
    /// A link in front of `origin`, on a new loopback port.
    pub async fn start(origin: SocketAddr, spec: WireSpec) -> std::io::Result<Self> {
        let sock = TcpSocket::new_v4()?;
        // Accepted connections inherit it: little waits on this side of the
        // client's socket, where it would count as arrived and had not.
        sock.set_send_buffer_size(16 * 1024)?;
        sock.bind("127.0.0.1:0".parse().expect("an address"))?;
        let listener = sock.listen(256)?;
        let addr = listener.local_addr()?;
        let seen: Arc<Seen> = Arc::default();
        let counts = seen.clone();
        let accept = tokio::spawn(async move {
            while let Ok((client, peer)) = listener.accept().await {
                let counts = counts.clone();
                tokio::spawn(async move {
                    // From the client's own address, so the origin still
                    // tells one simulated adapter from another.
                    let Ok(sock) = TcpSocket::new_v4() else { return };
                    if sock.bind(SocketAddr::new(peer.ip(), 0)).is_err() {
                        return;
                    }
                    let Ok(up) = sock.connect(origin).await else { return };
                    let _ = client.set_nodelay(true);
                    let _ = up.set_nodelay(true);
                    // TCP's handshake.
                    let mut client = client;
                    let mut first = [0u8; 1];
                    if client.peek(&mut first).await.is_ok() && first[0] == 5 {
                        if socks(&mut client, spec, &counts, peer.ip()).await.is_none() {
                            return;
                        }
                    } else {
                        tokio::time::sleep(spec.rtt).await;
                    }
                    carry(client, up, peer.ip(), spec, counts).await;
                });
            }
        });
        Ok(Self { addr, seen, accept })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// `url` (one of the origin's) asked for through this link.
    pub fn url(&self, url: &str) -> String {
        let rest = url.split_once("://").expect("an address").1;
        let (scheme, path) = (&url[..url.len() - rest.len()], rest.split_once('/').map_or("", |(_, p)| p));
        let host = rest.split('/').next().unwrap_or_default().rsplit_once(':').map_or("127.0.0.1", |(h, _)| h);
        format!("{scheme}{host}:{}/{path}", self.addr.port())
    }

    /// Bytes that arrived at the clients' end of the link so far.
    pub fn crossed(&self) -> u64 {
        self.seen.crossed.load(Ordering::Relaxed)
    }

    /// Of [`Self::crossed`], those that arrived on a connection its client
    /// had already closed.
    pub fn crossed_after_close(&self) -> u64 {
        self.seen.after_close.load(Ordering::Relaxed)
    }

    /// The most any delivery came after its time.
    pub fn most_behind(&self) -> Duration {
        Duration::from_micros(self.seen.behind_us.load(Ordering::Relaxed))
    }

    /// [`Self::crossed`] towards one client address.
    pub fn crossed_to(&self, client: IpAddr) -> u64 {
        self.seen.by_client.lock().unwrap().get(&client).copied().unwrap_or(0)
    }

    /// Wait until nothing has arrived for `quiet`: everything that was under
    /// way is in.
    pub async fn settled(&self, quiet: Duration) -> u64 {
        loop {
            let before = self.crossed();
            tokio::time::sleep(quiet).await;
            if self.crossed() == before {
                return before;
            }
        }
    }
}

/// SOCKS5, as much of it as a `CONNECT` without sign-in needs.
async fn socks(client: &mut tokio::net::TcpStream, spec: WireSpec, seen: &Seen, who: IpAddr) -> Option<()> {
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await.ok()?;
    client.read_exact(&mut vec![0u8; head[1].into()]).await.ok()?;
    client.write_all(&[5, 0]).await.ok()?;
    let mut ask = [0u8; 4];
    client.read_exact(&mut ask).await.ok()?;
    let len = match ask[3] {
        1 => 4,
        4 => 16,
        _ => client.read_u8().await.ok()?.into(),
    };
    client.read_exact(&mut vec![0u8; len + 2]).await.ok()?;
    let queued = seen.free_at.lock().unwrap().get(&who).map_or(Duration::ZERO, |t| t.saturating_duration_since(Instant::now()));
    tokio::time::sleep(spec.rtt + queued).await;
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()
}

async fn carry(client: tokio::net::TcpStream, origin: tokio::net::TcpStream, who: IpAddr, spec: WireSpec, seen: Arc<Seen>) {
    let half = spec.rtt / 2;
    let (mut from_client, mut to_client) = client.into_split();
    let (mut from_origin, mut to_origin) = origin.into_split();
    // When the client's close was seen at its own end.
    let closed: Arc<Mutex<Option<Instant>>> = Arc::default();
    let woken = Arc::new(tokio::sync::Notify::new());

    let (up_closed, up_woken) = (closed.clone(), woken.clone());
    let up = async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Bytes)>();
        let send = async move {
            while let Some((at, b)) = rx.recv().await {
                tokio::time::sleep_until(at).await;
                if to_origin.write_all(&b).await.is_err() {
                    return None;
                }
            }
            Some(to_origin)
        };
        let read = async move {
            let mut buf = vec![0u8; 16 * 1024];
            while let Ok(n @ 1..) = from_client.read(&mut buf).await {
                let _ = tx.send((Instant::now() + half, Bytes::copy_from_slice(&buf[..n])));
            }
            up_closed.lock().unwrap().get_or_insert_with(Instant::now);
            up_woken.notify_waiters();
        };
        let (kept, ()) = tokio::join!(send, read);
        // The close reaches the origin half a round trip later.
        tokio::time::sleep(half).await;
        drop(kept);
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Bytes)>();
    // Bytes the client's end has taken, and when the origin hears of it.
    let acked: Arc<Mutex<VecDeque<(Instant, usize)>>> = Arc::default();
    let acks = acked.clone();
    let ack_woken = Arc::new(tokio::sync::Notify::new());
    let ack_seen = ack_woken.clone();
    let (down_closed, down_seen) = (closed.clone(), seen.clone());
    let deliver = async move {
        while let Some((at, b)) = rx.recv().await {
            tokio::time::sleep_until(at).await;
            let behind = Instant::now().saturating_duration_since(at).as_micros() as u64;
            down_seen.behind_us.fetch_max(behind, Ordering::Relaxed);
            let gone = down_closed.lock().unwrap().is_some();
            let gone = gone || to_client.write_all(&b).await.is_err();
            if gone {
                down_closed.lock().unwrap().get_or_insert_with(Instant::now);
            }
            down_seen.arrived(who, b.len() as u64, gone);
            acks.lock().unwrap().push_back((Instant::now() + half, b.len()));
            ack_seen.notify_one();
        }
    };
    let fetch = async move {
        let mut under_way = 0usize;
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            // Room in the window, counting what the origin has heard taken.
            loop {
                let next = {
                    let now = Instant::now();
                    let mut q = acked.lock().unwrap();
                    while q.front().is_some_and(|(at, _)| *at <= now) {
                        under_way -= q.pop_front().expect("one").1;
                    }
                    q.front().map(|(at, _)| *at)
                };
                if under_way < spec.window {
                    break;
                }
                match next {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => {
                        let _ = tokio::time::timeout(Duration::from_millis(50), ack_woken.notified()).await;
                    }
                }
            }
            // The origin has heard of the close: it sends no more.
            let heard = |c: &Mutex<Option<Instant>>| c.lock().unwrap().map(|t| t + half);
            if heard(&closed).is_some_and(|t| Instant::now() >= t) {
                return;
            }
            let queued = seen.free_at.lock().unwrap().get(&who).map_or(Duration::ZERO, |t| t.saturating_duration_since(Instant::now()));
            if queued > spec.queue {
                tokio::time::sleep(queued - spec.queue).await;
                continue;
            }
            let room = buf.len().min(spec.window - under_way);
            let read = async {
                loop {
                    let stop = heard(&closed);
                    tokio::select! {
                        r = from_origin.read(&mut buf[..room]) => return r.unwrap_or(0),
                        () = async { match stop { Some(t) => tokio::time::sleep_until(t).await, None => woken.notified().await } } => {
                            if stop.is_some() { return 0; }
                        }
                    }
                }
            };
            let n = read.await;
            if n == 0 {
                return;
            }
            let through = {
                let now = Instant::now();
                let mut free = seen.free_at.lock().unwrap();
                let at = free.entry(who).or_insert(now);
                let cost = if spec.bps == 0 { Duration::ZERO } else { Duration::from_secs_f64(n as f64 / spec.bps as f64) };
                *at = (*at).max(now) + cost;
                *at
            };
            under_way += n;
            if tx.send((through + half, Bytes::copy_from_slice(&buf[..n]))).is_err() {
                return;
            }
        }
    };
    tokio::select! {
        // The origin ended the connection: what is under way still arrives,
        // and then the client sees the end.
        ((), ()) = async { tokio::join!(fetch, deliver) } => {}
        () = async { up.await; std::future::pending::<()>().await } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client that reads everything, and one that leaves early: what
    /// crossed is what the first read, and for the second more than it read
    /// and no more than was sent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn it_counts_what_arrived_whoever_read_it() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let mut ask = [0u8; 4];
                    let _ = s.read_exact(&mut ask).await;
                    let _ = s.write_all(&vec![7u8; 2_000_000]).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        let link = WireLink::start(origin, WireSpec { rtt: Duration::from_millis(60), bps: 4_000_000, window: 256 * 1024, queue: Duration::from_millis(100) }).await.unwrap();

        let mut c = tokio::net::TcpStream::connect(link.addr()).await.unwrap();
        c.write_all(b"send").await.unwrap();
        let mut got = Vec::new();
        c.read_to_end(&mut got).await.unwrap();
        assert_eq!((got.len(), link.crossed(), link.crossed_after_close()), (2_000_000, 2_000_000, 0));

        let mut c = tokio::net::TcpStream::connect(link.addr()).await.unwrap();
        c.write_all(b"send").await.unwrap();
        let mut some = vec![0u8; 500_000];
        c.read_exact(&mut some).await.unwrap();
        drop(c);
        let crossed = link.settled(Duration::from_millis(300)).await - 2_000_000;
        assert!(crossed > 500_000 && crossed < 2_000_000, "{crossed}");
        assert!(link.crossed_after_close() > 0);
        assert_eq!(link.crossed_to("127.0.0.1".parse().unwrap()), crossed + 2_000_000);
    }
}
