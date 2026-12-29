// SPDX-License-Identifier: AGPL-3.0-only
//! A magnet link's download starts from the peers its metadata search
//! reached (Torrent program S14.5, workstream B).
//!
//! The search runs on a torrent of its own, removed once the metadata is in;
//! the download is added afresh. Before S14.5 the download started with no
//! peers at all: one only the link named (`x.pe`) was never asked again, nor
//! one a tracker had named when that tracker is gone by then, and with
//! Multi-WAN such a link was refused outright once its metadata had come. A
//! seed here never dials the downloader (as nobody can dial a user behind NAT):
//! the download gets going only by dialling a peer itself.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_torrent::create::{CreateOptions, TorrentFormat};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentPhase};
use voltget_torrent::MagnetLink;
use voltget_torrent_lt::{LtAdd, LtConfig, LtSession, Setting};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-magstart-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(len: usize) -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// A one-file torrent (64 KiB pieces) and the folder its file is in.
fn made(dir: &Path, len: usize, private: bool) -> (Bytes, PathBuf, Vec<u8>) {
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let content = body(len);
    std::fs::write(data.join("f.bin"), &content).unwrap();
    let c = voltget_torrent::create::create_blocking(
        &CreateOptions { source: data.join("f.bin"), format: TorrentFormat::V1, piece_size: Some(64 * 1024), private, ..Default::default() },
        &voltget_torrent::create::CreateProgress::default(),
    )
    .unwrap();
    (c.bytes, data, content)
}

/// A seed on 127.0.0.1 that never connects out: it can only be dialled.
async fn seed(torrent: &[u8], data: &Path) -> (LtSession, SocketAddr) {
    let s = LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))],
        outgoing: vec![IpAddr::from(Ipv4Addr::LOCALHOST)],
        multiple_connections_per_ip: true,
        utp: true,
        extra: vec![Setting::Bool("seeding_outgoing_connections", false)],
        ..Default::default()
    })
    .unwrap();
    let id = s.add(LtAdd { torrent: Some(torrent), save_path: Some(data), ..Default::default() }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !s.status(id).is_some_and(|st| st.seeding) {
        assert!(Instant::now() < deadline, "the seed never finished checking");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let port = s.listen_port().unwrap();
    (s, SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

async fn engine(state: &Path, trackers: bool) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: !trackers,
        local_test_swarm: true,
        metadata_timeout: Duration::from_secs(30),
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn until_complete(e: &TorrentEngine, id: TorrentHandleId, within: Duration) {
    let deadline = Instant::now() + within;
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "the download never completed: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// An HTTP tracker on 127.0.0.1 that names `peer` to its first announce only,
/// then refuses every connection: gone by the time the download asks.
async fn tracker_once(peer: SocketAddr) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let SocketAddr::V4(peer) = peer else { panic!("an IPv4 peer") };
    let mut answer = b"d8:intervali1800e5:peers6:".to_vec();
    answer.extend_from_slice(&peer.ip().octets());
    answer.extend_from_slice(&peer.port().to_be_bytes());
    answer.push(b'e');
    let answered = Arc::new(AtomicUsize::new(0));
    let count = answered.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener.accept().await else { return };
            if count.load(Ordering::SeqCst) > 0 {
                // Gone: the connection is dropped unanswered.
                continue;
            }
            let mut request = Vec::new();
            let mut buf = [0u8; 2048];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match conn.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
            let _ = conn.write_all(head.as_bytes()).await;
            let _ = conn.write_all(&answer).await;
            let _ = conn.shutdown().await;
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    (format!("http://127.0.0.1:{port}/announce"), answered, task)
}

fn link(torrent: &[u8], extra: &str) -> MagnetLink {
    let info = voltget_torrent::TorrentInfo::from_bytes(torrent).unwrap();
    MagnetLink::parse(&format!("magnet:?xt=urn:btih:{}{extra}", info.info_hash)).unwrap()
}

/// MS-01: a magnet link whose only peer is the one it names (`x.pe`), no
/// tracker, no DHT: the metadata comes from that peer, and so does the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_link_s_own_peer_brings_the_file_after_the_metadata() {
    let dir = scratch("xpe");
    let (torrent, data, content) = made(&dir.0, 3 * 1024 * 1024 + 11, false);
    let (_seed, at) = seed(&torrent, &data).await;
    let e = engine(&dir.0.join("leech"), false).await;
    let magnet = link(&torrent, &format!("&x.pe={at}"));
    let r = e.resolve(&magnet, || false).await.expect("the named peer gives the metadata");
    let out = dir.0.join("out");
    let id = e.add(AddSpec { torrent_bytes: r.torrent_bytes, output_dir: out.clone(), ..Default::default() }).await.unwrap();
    until_complete(&e, id, Duration::from_secs(30)).await;
    assert!(std::fs::read(out.join("f.bin")).unwrap() == content, "exact");
    e.shutdown().await;
}

/// MS-02: the same with Multi-WAN (two loopback adapters): the link's peer
/// counts as the download's source, so it is not refused for having none,
/// and the file comes over the adapters.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_multi_wan_a_magnet_link_s_own_peer_is_a_source_for_its_download() {
    let dir = scratch("xpe-mw");
    let (torrent, data, content) = made(&dir.0, 2 * 1024 * 1024 + 7, false);
    let (_seed, at) = seed(&torrent, &data).await;
    let e = engine(&dir.0.join("leech"), false).await;
    let adapters = vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3))];
    let magnet = link(&torrent, &format!("&x.pe={at}"));
    let r = e.resolve_with(&magnet, Some(&adapters), || false).await.expect("the named peer gives the metadata");
    let out = dir.0.join("out");
    let id = e
        .add(AddSpec { torrent_bytes: r.torrent_bytes, output_dir: out.clone(), multi_wan: Some(adapters.clone()), ..Default::default() })
        .await
        .expect("the link's peer is a source of its own");
    assert!(e.is_multi_wan(id));
    until_complete(&e, id, Duration::from_secs(30)).await;
    assert!(std::fs::read(out.join("f.bin")).unwrap() == content, "exact");
    let s = e.snapshot(id).unwrap();
    assert!(s.adapters.iter().all(|a| adapters.contains(&a.local)), "only its adapters: {:?}", s.adapters);
    e.shutdown().await;
}

/// MS-03: a peer the search found through a tracker, which is gone by the time
/// the download asks it: the download still dials the peer the search had.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_the_search_reached_through_a_tracker_brings_the_file_when_the_tracker_is_gone() {
    let dir = scratch("tracker");
    let (torrent, data, content) = made(&dir.0, 2 * 1024 * 1024 + 5, false);
    let (_seed, at) = seed(&torrent, &data).await;
    let (url, answered, _t) = tracker_once(at).await;
    let e = engine(&dir.0.join("leech"), true).await;
    let magnet = link(&torrent, &format!("&tr={}", url.replace(':', "%3A").replace('/', "%2F")));
    let r = e.resolve(&magnet, || false).await.expect("the tracker's peer gives the metadata");
    assert_eq!(answered.load(Ordering::SeqCst), 1, "the tracker answered the search");
    let out = dir.0.join("out");
    let id = e
        .add(AddSpec { torrent_bytes: r.torrent_bytes, output_dir: out.clone(), trackers: magnet.trackers.clone(), ..Default::default() })
        .await
        .unwrap();
    until_complete(&e, id, Duration::from_secs(30)).await;
    assert!(std::fs::read(out.join("f.bin")).unwrap() == content, "exact");
    assert_eq!(answered.load(Ordering::SeqCst), 1, "the tracker never answered again: the peer came from the search");
    e.shutdown().await;
}

// MS-04 (private torrents hand nothing on, BEP 27) is a unit test in engine.rs
// (`a_private_torrent_is_handed_no_peer_by_its_search`): a libtorrent seed never serves a private torrent's
// metadata (the search times out), so no swarm here can bring one through a search.
