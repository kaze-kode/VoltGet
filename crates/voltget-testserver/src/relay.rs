// SPDX-License-Identifier: AGPL-3.0-only
//! A TCP relay that records who connected through it and what it carried
//! back: the evidence for traffic a test does not serve itself (a torrent
//! peer, a tracker). Dropping it cuts every connection, as a link going down
//! would; [`TcpRelay::silence`] holds every byte for a while, as a path that
//! goes quiet and comes back would. [`TcpRelay::start_corrupting_on`] makes a
//! lying peer of an honest one: blocks it carries back are damaged.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// One connection through the relay.
#[derive(Debug, Clone)]
pub struct Relayed {
    pub source: IpAddr,
    pub accepted: Instant,
    /// Bytes carried from the target back to the client.
    pub bytes_back: u64,
    /// When the last of them was.
    pub last_back: Option<Instant>,
}

#[derive(Default)]
struct Flow {
    bytes: AtomicU64,
    last: Mutex<Option<Instant>>,
}

type Conns = Arc<Mutex<Vec<(IpAddr, Instant, Arc<Flow>)>>>;
type Silence = Arc<Mutex<Option<Instant>>>;

pub struct TcpRelay {
    pub addr: SocketAddr,
    corrupted: Arc<AtomicU64>,
    conns: Conns,
    silent_until: Silence,
    tasks: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for TcpRelay {
    fn drop(&mut self) {
        self.accept.abort();
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
    }
}

impl TcpRelay {
    /// Relay connections made to a new loopback port on to `target`.
    pub async fn start(target: SocketAddr) -> std::io::Result<Self> {
        Self::start_on("127.0.0.1:0".parse().expect("an address"), target).await
    }

    /// The same, listening on `bind` (another loopback address stands in for
    /// another host).
    pub async fn start_on(bind: SocketAddr, target: SocketAddr) -> std::io::Result<Self> {
        Self::start_with(bind, target, None).await
    }

    /// A relay on `bind` that damages BitTorrent `piece` blocks it carries
    /// back (their first byte flipped): every one (`first: None`), or only
    /// the first `n` over all its connections, after which it relays
    /// faithfully (a peer that lied once and then behaves). A stream that is
    /// not plain BitTorrent (an encrypted handshake) passes untouched.
    pub async fn start_corrupting_on(bind: SocketAddr, target: SocketAddr, first: Option<u64>) -> std::io::Result<Self> {
        Self::start_with(bind, target, Some(Arc::new(AtomicU64::new(first.unwrap_or(u64::MAX))))).await
    }

    /// Blocks damaged so far (with `start_corrupting_on`).
    pub fn corrupted(&self) -> u64 {
        self.corrupted.load(Ordering::Relaxed)
    }

    async fn start_with(bind: SocketAddr, target: SocketAddr, lies_left: Option<Arc<AtomicU64>>) -> std::io::Result<Self> {
        let listener = TcpListener::bind(bind).await?;
        let addr = listener.local_addr()?;
        let conns: Conns = Arc::default();
        let silent_until: Silence = Arc::default();
        let tasks: Arc<Mutex<Vec<tokio::task::AbortHandle>>> = Arc::default();
        let (seen, spawned, quiet) = (conns.clone(), tasks.clone(), silent_until.clone());
        let corrupted = Arc::new(AtomicU64::new(0));
        let damaged = corrupted.clone();
        let accept = tokio::spawn(async move {
            loop {
                let (client, peer) = match listener.accept().await {
                    Ok(c) => c,
                    // Out of open files for a moment: it goes on listening, as a
                    // server does. Ending here took the peer behind it away for good.
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    }
                };
                let flow = Arc::new(Flow::default());
                let quiet = quiet.clone();
                let lie = lies_left.clone().map(|left| Liar { left, damaged: damaged.clone(), ..Liar::default() });
                seen.lock().unwrap().push((peer.ip(), Instant::now(), flow.clone()));
                let task = tokio::spawn(async move {
                    let Ok(upstream) = TcpStream::connect(target).await else { return };
                    let (cr, cw) = client.into_split();
                    let (ur, uw) = upstream.into_split();
                    tokio::join!(pump(cr, uw, None, quiet.clone(), None), pump(ur, cw, Some(flow), quiet, lie));
                });
                spawned.lock().unwrap().push(task.abort_handle());
            }
        });
        Ok(Self { addr, corrupted, conns, silent_until, tasks, accept })
    }

    /// From now, for `d`: nothing crosses the relay either way and nothing
    /// is closed; connections still open and requests still go in, to be
    /// held. Then everything held carries on.
    pub fn silence(&self, d: Duration) {
        *self.silent_until.lock().unwrap() = Some(Instant::now() + d);
    }

    /// Every connection so far, in the order they came.
    pub fn connections(&self) -> Vec<Relayed> {
        self.conns
            .lock()
            .unwrap()
            .iter()
            .map(|(source, accepted, f)| Relayed {
                source: *source,
                accepted: *accepted,
                bytes_back: f.bytes.load(Ordering::Relaxed),
                last_back: *f.last.lock().unwrap(),
            })
            .collect()
    }
}

/// Damages the payload of `piece` messages in a plain BitTorrent stream: a
/// 68-byte handshake, then length-prefixed messages.
#[derive(Default)]
struct Liar {
    /// Blocks still to damage, shared by every connection of the relay.
    left: Arc<AtomicU64>,
    /// Blocks damaged, shared likewise.
    damaged: Arc<AtomicU64>,
    handshake_left: usize,
    /// Plain BitTorrent, as far as the handshake told (`None`: not known yet).
    plain: Option<bool>,
    /// The current message's header so far, then how much of its body is left.
    header: Vec<u8>,
    body_left: usize,
    /// Position in the body of a `piece` message (`None`: not a piece).
    piece_at: Option<usize>,
}

impl Liar {
    fn mangle(&mut self, data: &mut [u8]) {
        if self.plain.is_none() {
            self.plain = Some(data.first() == Some(&19));
            self.handshake_left = 68;
        }
        if self.plain == Some(false) {
            return;
        }
        let mut i = 0;
        while i < data.len() {
            if self.handshake_left > 0 {
                let take = self.handshake_left.min(data.len() - i);
                self.handshake_left -= take;
                i += take;
                continue;
            }
            if self.body_left == 0 {
                self.header.push(data[i]);
                i += 1;
                if self.header.len() == 4 && self.header == [0, 0, 0, 0] {
                    self.header.clear();
                }
                if self.header.len() == 5 {
                    let len = u32::from_be_bytes([self.header[0], self.header[1], self.header[2], self.header[3]]) as usize;
                    self.body_left = len.saturating_sub(1);
                    self.piece_at = (self.header[4] == 7).then_some(0);
                    self.header.clear();
                }
                continue;
            }
            let take = self.body_left.min(data.len() - i);
            if let Some(at) = self.piece_at {
                // index (4) and begin (4), then the block: its first byte.
                if at <= 8 && at + take > 8 {
                    let lie = self.left.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1)).is_ok();
                    if lie {
                        data[i + (8 - at)] ^= 0xff;
                        self.damaged.fetch_add(1, Ordering::Relaxed);
                    }
                }
                self.piece_at = Some(at + take);
            }
            self.body_left -= take;
            i += take;
        }
    }
}

async fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    flow: Option<Arc<Flow>>,
    quiet: Silence,
    mut lie: Option<Liar>,
) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if let Some(l) = lie.as_mut() {
            l.mangle(&mut buf[..n]);
        }
        let until = *quiet.lock().unwrap();
        if let Some(t) = until.filter(|t| *t > Instant::now()) {
            tokio::time::sleep_until(t.into()).await;
        }
        if to.write_all(&buf[..n]).await.is_err() {
            break;
        }
        if let Some(f) = &flow {
            f.bytes.fetch_add(n as u64, Ordering::Relaxed);
            *f.last.lock().unwrap() = Some(Instant::now());
        }
    }
    let _ = to.shutdown().await;
}
