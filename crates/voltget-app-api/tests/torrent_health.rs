// SPDX-License-Identifier: AGPL-3.0-only
//! Tracker addresses, health and the piece map at the Core (Torrent program
//! S12 rows 3 and 5): a tracker's passkey never leaves the Core (every
//! tracker address is masked, an edit sends a hidden line back and the Core
//! restores it), health and the piece map are read from libtorrent while it
//! runs and say "complete" when it is.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, HealthVerdict, InterfaceSource, TorrentRequest, VoltGetCore};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-thealth-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn config(dir: &Path) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = false;
    cfg.torrent.local_test_swarm = true;
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    cfg
}

/// A tracker on 127.0.0.1 that names `peer` (compact) to every announce, and
/// the first line of every request it was sent.
async fn tracker(peer: SocketAddr) -> (u16, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let SocketAddr::V4(p) = peer else { panic!("IPv4") };
    let mut answer = b"d8:intervali30e5:peers6:".to_vec();
    answer.extend_from_slice(&p.ip().octets());
    answer.extend_from_slice(&p.port().to_be_bytes());
    answer.push(b'e');
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let answer = answer.clone();
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = conn.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]);
                log.lock().unwrap().push(head.lines().next().unwrap_or_default().to_string());
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
                let _ = conn.write_all(head.as_bytes()).await;
                let _ = conn.write_all(&answer).await;
            });
        }
    });
    (port, seen)
}

const KEY: &str = "a1b2c3d4e5f6a7b8c9d0e1f2";

/// HE-01..03.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trackers_passkey_is_shown_hidden_and_health_and_the_map_follow_the_download() {
    let dir = scratch("health");
    let content: Vec<u8> = (0..2_000_003usize).map(|i| (i as u8).wrapping_mul(7)).collect();
    let made = voltget_torrent::testing::make_single_file_torrent(&dir.0.join("seed"), "h.bin", &content).await.unwrap();
    let seed = voltget_torrent::testing::plain_seed(&made.bytes, &made.data_dir, Some(400 * 1024)).await.unwrap();
    let (tport, announces) = tracker(SocketAddr::from(([127, 0, 0, 1], seed.port))).await;
    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let info = voltget_torrent::TorrentInfo::from_bytes(&made.bytes).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: None });
    let id = core.create_download(req).await.unwrap();
    // A passkey in a path segment: libtorrent asks a loopback tracker only when
    // its path starts with /announce and carries no query (SSRF rule).
    core.set_torrent_trackers(id, Some(vec![format!("http://127.0.0.1:{tport}/announce/{KEY}")])).await.unwrap();

    // HE-01: no tracker address leaves the Core with its passkey: not the
    // details, not the live list, not anything serialised from them.
    let deadline = Instant::now() + Duration::from_secs(60);
    let trackers = loop {
        let t = core.torrent_trackers(id).await.unwrap();
        if !t.is_empty() {
            break t;
        }
        assert!(Instant::now() < deadline, "no tracker listed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let shown = format!("http://127.0.0.1:{tport}/announce/\u{2022}\u{2022}\u{2022}");
    assert!(trackers.iter().all(|t| t.secret && t.url == shown), "{:?}", trackers.iter().map(|t| &t.url).collect::<Vec<_>>());
    let details = core.get_download(id).await.unwrap();
    let listed = details.torrent.as_ref().unwrap().trackers.clone();
    assert_eq!(listed, vec![shown.clone()]);
    let wire = format!("{}{}", serde_json::to_string(&trackers).unwrap(), serde_json::to_string(&details).unwrap());
    assert!(!wire.contains(KEY), "a passkey reached a DTO");

    // HE-01b: an edit sends the hidden line back as shown, plus a new one:
    // the Core puts the real address back, and announces with it.
    core.set_torrent_trackers(id, Some(vec![shown.clone(), "udp://other.example:80/announce".into()])).await.unwrap();
    let listed = core.get_download(id).await.unwrap().torrent.unwrap().trackers;
    assert_eq!(listed, vec![shown.clone(), "udp://other.example:80/announce".to_string()]);
    let before = announces.lock().unwrap().iter().filter(|l| l.contains(KEY)).count();
    let deadline = Instant::now() + Duration::from_secs(30);
    while announces.lock().unwrap().iter().filter(|l| l.contains(KEY)).count() == before {
        let _ = core.reannounce_torrent(id).await;
        assert!(Instant::now() < deadline, "never announced with the passkey after the edit: {:?}", announces.lock().unwrap());
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // HE-01c: a hidden line changed (or standing for nothing known) is
    // refused, and nothing changes.
    for bad in [format!("http://127.0.0.1:{tport}/announce2/\u{2022}\u{2022}\u{2022}"), "http://elsewhere.example/announce/\u{2022}\u{2022}\u{2022}".to_string()] {
        assert!(core.set_torrent_trackers(id, Some(vec![bad.clone()])).await.is_err(), "{bad}");
    }
    assert_eq!(core.get_download(id).await.unwrap().torrent.unwrap().trackers, vec![shown.clone(), "udp://other.example:80/announce".to_string()]);

    // HE-02: while it runs: health and the map, from libtorrent.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let (Ok(Some(h)), Ok(Some(m))) = (core.torrent_health(id).await, core.torrent_piece_map(id, 64).await) {
            if h.peers_connected > 0 && m.totals.verified > 0 && h.missing_pieces > 0 {
                assert_eq!(h.verdict, HealthVerdict::Available, "{h:?}");
                assert!(m.cells.len() <= 64 && m.stuck.is_none(), "{m:?}");
                assert_eq!(m.pieces, m.totals.verified + m.totals.downloading + m.totals.missing + m.totals.unavailable + m.totals.skipped);
                break;
            }
        }
        assert!(Instant::now() < deadline, "never seen part-way: {:?}", core.torrent_health(id).await);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // HE-03: complete.
    let deadline = Instant::now() + Duration::from_secs(60);
    while core.get_download(id).await.unwrap().summary.state != DownloadState::Completed {
        assert!(Instant::now() < deadline, "never complete");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    core.shutdown().await.unwrap();
    seed.session.close();
}
