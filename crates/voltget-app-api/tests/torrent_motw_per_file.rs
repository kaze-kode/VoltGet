// SPDX-License-Identifier: AGPL-3.0-only
//! SEC-10 (Round 87, gate G14): in a live loopback swarm, a file of a torrent
//! of several gets its Mark-of-the-Web as soon as it is verified whole, while
//! another file of the same torrent can still never finish. The only seed
//! (VoltGet's own engine on 127.0.0.1) holds a copy of `b.bin` whose last
//! piece is damaged, so it never offers that piece: `a.bin` finishes, `b.bin`
//! and the torrent never do. Dummy data only, nothing leaves loopback.

#![cfg(windows)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, TorrentRequest, VoltGetCore};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase as EnginePhase};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-tmotw-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(29).wrapping_add(seed) ^ (i >> 11) as u8).collect()
}

fn zone_of(file: &Path) -> Option<String> {
    let mut s = file.as_os_str().to_owned();
    s.push(":Zone.Identifier");
    std::fs::read_to_string(s).ok()
}

async fn start(dir: &Path, peers: Vec<SocketAddr>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = peers;
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    VoltGetCore::start(cfg).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_file_is_marked_while_another_file_of_the_torrent_is_withheld() {
    let dir = scratch("withheld");
    // 32 KiB pieces: a.bin ends inside a piece shared with b.bin's start (still
    // whole at the seed); the torrent's last piece lies wholly inside b.bin.
    let (a, b) = (body(1, 300_001), body(2, 200_003));
    let files: Vec<(Vec<String>, &[u8])> = vec![(vec!["a.bin".into()], &a), (vec!["b.bin".into()], &b)];
    let torrent = voltget_torrent::testing::write_v1_with("Pack", &files, false, &[], false);
    let last_piece_start = (a.len() + b.len()) / voltget_torrent::testing::TEST_PIECE * voltget_torrent::testing::TEST_PIECE;
    assert!(last_piece_start > a.len(), "the withheld piece must be b.bin's alone");

    // The seed's copy: a.bin intact, b.bin with its last bytes damaged.
    let data = dir.0.join("seed");
    std::fs::create_dir_all(data.join("Pack")).unwrap();
    std::fs::write(data.join("Pack").join("a.bin"), &a).unwrap();
    let mut damaged = b.clone();
    for x in damaged.iter_mut().rev().take(64) {
        *x ^= 0xA5;
    }
    std::fs::write(data.join("Pack").join("b.bin"), &damaged).unwrap();
    let e = TorrentEngine::start(TorrentEngineConfig { state_dir: dir.0.join("seed-state"), dht: false, local_discovery: false, disable_trackers: true, local_test_swarm: true, ..Default::default() })
        .await
        .unwrap();
    let sid = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: data.join("Pack"), ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = e.snapshot(sid).unwrap();
        if s.phase != EnginePhase::Checking && s.file_progress.first() == Some(&(a.len() as u64)) {
            assert_ne!(s.phase, EnginePhase::Complete, "the seed must not hold the whole torrent");
            assert!(s.file_progress[1] < b.len() as u64, "the seed must lack b.bin's last piece: {:?}", s.file_progress);
            break;
        }
        assert!(Instant::now() < deadline, "the seed never finished checking: {:?} {:?}", s.phase, s.file_progress);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let seed_addr = SocketAddr::from(([127, 0, 0, 1], e.listen_addr().unwrap().port()));

    let core = start(&dir.0.join("leech"), vec![seed_addr]).await;
    let info = voltget_torrent::TorrentInfo::from_bytes(&torrent).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(torrent.to_vec()), files: None });
    let id = core.create_download(req).await.unwrap();

    // a.bin whole on disk and marked, while the torrent is still running.
    let deadline = Instant::now() + Duration::from_secs(90);
    let (root, zone) = loop {
        let s = core.get_download(id).await.unwrap().summary;
        let root = PathBuf::from(&s.destination);
        let a_path = root.join("a.bin");
        if std::fs::read(&a_path).is_ok_and(|now| now == a) {
            if let Some(zone) = zone_of(&a_path) {
                break (root, zone);
            }
        }
        assert!(
            Instant::now() < deadline,
            "a.bin never got a Zone.Identifier: state {:?}, phase {:?}, downloaded {}, a.bin {:?} bytes, mark {:?}",
            s.state,
            s.torrent.as_ref().map(|t| t.phase),
            s.downloaded_bytes,
            std::fs::metadata(&a_path).map(|m| m.len()).ok(),
            zone_of(&a_path)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    println!("G14 a.bin:Zone.Identifier = {zone:?}");
    assert!(zone.starts_with("[ZoneTransfer]\r\nZoneId=3\r\n"), "Internet zone: {zone:?}");

    // b.bin stays withheld: give the swarm time, then confirm nothing finished.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let s = core.get_download(id).await.unwrap().summary;
    println!("G14 after 3 s: state {:?}, downloaded {} of {}", s.state, s.downloaded_bytes, a.len() + b.len());
    assert_ne!(s.state, DownloadState::Completed, "the torrent must not complete: b.bin's last piece is withheld");
    assert!(s.downloaded_bytes < (a.len() + b.len()) as u64);
    assert!(std::fs::read(root.join("b.bin")).map_or(true, |now| now != b), "b.bin must be incomplete");
    assert_eq!(zone_of(&root.join("b.bin")), None, "an unfinished file is not marked yet");

    core.shutdown().await.unwrap();
    drop(e);
}
