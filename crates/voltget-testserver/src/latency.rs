// SPDX-License-Identifier: AGPL-3.0-only
//! A real round trip on loopback.
//!
//! The origin's `response_delay` and `connection_setup` charge a round trip as
//! a fixed wait. That is enough for request turnaround, but not for anything
//! that is itself a conversation across the path: TLS handshakes, and HTTP/2
//! flow control, whose `WINDOW_UPDATE` has to travel back before the sender
//! may go on. [`LatencyProxy`] puts the path between client and origin.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpSocket};
use tokio::time::Instant;

/// A TCP relay in front of an origin that adds a round trip.
///
/// * Each direction delays its bytes by half of `rtt`. It is a delay line, not
///   stop-and-wait: bytes keep entering while earlier ones wait, so the path
///   keeps its throughput.
/// * Origin to client, at most `window` bytes are unacknowledged (entered
///   within the last round trip), as a TCP receive window bounds a path's
///   bytes in flight.
/// * A new connection waits one round trip before anything crosses it: TCP's
///   handshake.
/// * The relay connects to the origin from the client's own address, so the
///   origin's per-source behaviour still sees each simulated adapter.
pub struct LatencyProxy {
    addr: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl LatencyProxy {
    pub async fn start(upstream: SocketAddr, rtt: Duration, window: usize) -> std::io::Result<Self> {
        Self::start_by_source(upstream, Vec::new(), rtt, window).await
    }

    /// [`Self::start`], with a round trip of its own for each listed client
    /// address (a slow or distant adapter beside a near one) and `rtt` for
    /// every other.
    pub async fn start_by_source(upstream: SocketAddr, by_source: Vec<(std::net::IpAddr, Duration)>, rtt: Duration, window: usize) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = &mut rx => break,
                    a = listener.accept() => a,
                };
                let Ok((client, peer)) = accepted else { continue };
                let rtt = by_source.iter().find(|(ip, _)| *ip == peer.ip()).map_or(rtt, |(_, r)| *r);
                tokio::spawn(async move {
                    let Ok(sock) = TcpSocket::new_v4() else { return };
                    if sock.bind(SocketAddr::new(peer.ip(), 0)).is_err() {
                        return;
                    }
                    let Ok(origin) = sock.connect(upstream).await else { return };
                    let _ = client.set_nodelay(true);
                    let _ = origin.set_nodelay(true);
                    tokio::time::sleep(rtt).await;
                    let (cr, cw) = client.into_split();
                    let (or, ow) = origin.into_split();
                    tokio::join!(pump(cr, ow, rtt / 2, None), pump(or, cw, rtt / 2, Some((window, rtt))));
                });
            }
        });
        Ok(Self { addr, shutdown: Some(tx) })
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }
}

impl Drop for LatencyProxy {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

/// Copy `from` to `to`, each byte arriving `delay` after it left, with at most
/// `window.0` bytes sent within the last `window.1`.
async fn pump(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, delay: Duration, window: Option<(usize, Duration)>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Bytes)>();
    let writer = tokio::spawn(async move {
        while let Some((at, bytes)) = rx.recv().await {
            tokio::time::sleep_until(at).await;
            if to.write_all(&bytes).await.is_err() {
                return;
            }
        }
        let _ = to.shutdown().await;
    });
    let mut sent: VecDeque<(Instant, usize)> = VecDeque::new();
    let mut in_flight = 0usize;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut room = buf.len();
        if let Some((limit, rtt)) = window {
            loop {
                let now = Instant::now();
                while let Some(&(t, n)) = sent.front() {
                    if now.duration_since(t) < rtt {
                        break;
                    }
                    sent.pop_front();
                    in_flight -= n;
                }
                if in_flight < limit {
                    room = room.min(limit - in_flight);
                    break;
                }
                let oldest = sent.front().expect("bytes in flight").0;
                tokio::time::sleep_until(oldest + rtt).await;
            }
        }
        let n = match from.read(&mut buf[..room]).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let now = Instant::now();
        if window.is_some() {
            sent.push_back((now, n));
            in_flight += n;
        }
        if tx.send((now + delay, Bytes::copy_from_slice(&buf[..n]))).is_err() {
            break;
        }
    }
    drop(tx);
    let _ = writer.await;
}
