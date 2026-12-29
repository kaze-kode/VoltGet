// SPDX-License-Identifier: AGPL-3.0-only
//! A Windows Media server as far as MMS over HTTP (MMSH) goes: an ASF file
//! served in the `$H` (header), `$D` (data packet) and `$E` (end) chunks a
//! Windows Media Services server sent, so a real MMS client — FFmpeg's —
//! reads it exactly as it would read one.
//!
//! The ASF file is whatever the test gives it (FFmpeg can make one). The
//! server finds the header object, the data object and the packet size in it
//! and frames them; it does not otherwise understand ASF.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The File Properties Object's GUID, as it is laid out on disk.
const FILE_PROPERTIES: [u8; 16] = [0xA1, 0xDC, 0xAB, 0x8C, 0x47, 0xA9, 0xCF, 0x11, 0x8E, 0xE4, 0x00, 0xC0, 0x0C, 0x20, 0x53, 0x65];

#[derive(Debug, Default)]
pub struct MmshStats {
    /// Requests of any kind.
    pub requests: AtomicU64,
    /// Requests that asked to play (`xPlayStrm=1`).
    pub plays: AtomicU64,
}

pub struct TestMmsh {
    pub port: u16,
    pub ip: std::net::IpAddr,
    pub stats: Arc<MmshStats>,
    _task: tokio::task::JoinHandle<()>,
}

struct Framed {
    /// The ASF header object and the first 50 bytes of the data object.
    header: Bytes,
    packets: Vec<Bytes>,
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn frame(asf: &[u8]) -> Option<Framed> {
    let header_len = u64_at(asf, 16)? as usize;
    let fpo = asf.get(..header_len)?.windows(16).position(|w| w == FILE_PROPERTIES)?;
    // GUID, size, file id, file size, creation, packets, play, send,
    // preroll, flags: then the minimum packet size.
    let packet_len = u32_at(asf, fpo + 92)? as usize;
    let data_len = u64_at(asf, header_len + 16)? as usize;
    let header = Bytes::copy_from_slice(asf.get(..header_len + 50)?);
    let body = asf.get(header_len + 50..header_len + data_len)?;
    let packets = body.chunks(packet_len.max(1)).map(Bytes::copy_from_slice).collect();
    Some(Framed { header, packets })
}

fn chunk(kind: u8, seq: u32, payload: &[u8], ext_len: usize) -> Vec<u8> {
    let len = (payload.len() + ext_len) as u16;
    let mut out = vec![b'$', kind];
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    if ext_len == 8 {
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&len.to_le_bytes());
    }
    out.extend_from_slice(payload);
    out
}

impl TestMmsh {
    /// Serve `asf` at every path. `None` when it is not an ASF file.
    pub async fn start(asf: &[u8]) -> std::io::Result<Self> {
        Self::start_on(std::net::Ipv4Addr::LOCALHOST.into(), asf).await
    }

    /// Listen on `ip`, for a client that cannot reach loopback.
    pub async fn start_on(ip: std::net::IpAddr, asf: &[u8]) -> std::io::Result<Self> {
        let framed = Arc::new(frame(asf).ok_or_else(|| std::io::Error::other("not an ASF file this server can frame"))?);
        let listener = TcpListener::bind((ip, 0)).await?;
        let port = listener.local_addr()?.port();
        let stats = Arc::new(MmshStats::default());
        let s = stats.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (framed, stats) = (framed.clone(), s.clone());
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 2048];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") && req.len() < 64 * 1024 {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => req.extend_from_slice(&buf[..n]),
                        }
                    }
                    stats.requests.fetch_add(1, Ordering::Relaxed);
                    let play = String::from_utf8_lossy(&req).contains("xPlayStrm=1");
                    if play {
                        stats.plays.fetch_add(1, Ordering::Relaxed);
                    }
                    let content_type = if play { "application/x-mms-framed" } else { "application/vnd.ms.wms-hdr.asfv1" };
                    let head = format!(
                        "HTTP/1.0 200 OK\r\nContent-Type: {content_type}\r\nServer: Cougar/9.01.01.3814\r\nPragma: no-cache\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
                    );
                    let mut out = head.into_bytes();
                    out.extend(chunk(b'H', 0, &framed.header, 8));
                    if play {
                        for (i, p) in framed.packets.iter().enumerate() {
                            out.extend(chunk(b'D', i as u32 + 1, p, 8));
                        }
                        out.extend(chunk(b'E', framed.packets.len() as u32 + 1, &[], 4));
                    }
                    let _ = sock.write_all(&out).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        Ok(TestMmsh { port, ip, stats, _task: task })
    }

    pub fn url(&self, scheme: &str, path: &str) -> String {
        format!("{scheme}://{}:{}{path}", self.ip, self.port)
    }
}

/// Stop listening when the test lets go of the server (as TestFtp).
impl Drop for TestMmsh {
    fn drop(&mut self) {
        self._task.abort();
    }
}
