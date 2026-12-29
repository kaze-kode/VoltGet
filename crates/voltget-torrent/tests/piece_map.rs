// SPDX-License-Identifier: AGPL-3.0-only
//! Availability, health and the piece map (Torrent program S12 rows 3 and 5),
//! read from libtorrent: a peer that has only one file of a torrent makes the
//! other file's pieces unavailable, and the map and the health say so exactly;
//! choosing only the first file turns those into skipped pieces and the torrent
//! finishes; a whole torrent is all verified. Hybrid and v2 torrents (their
//! files start on piece boundaries, so each piece belongs to one file).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_torrent::create::{create_torrent, CreateOptions, CreateProgress, TorrentFormat};
use voltget_torrent::engine::{AddSpec, PieceCell, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentPhase};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("voltget-piecemap-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

async fn engine(state: &Path, peers: Vec<SocketAddr>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: peers,
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn until(e: &TorrentEngine, id: TorrentHandleId, what: &str, want: impl Fn(&TorrentEngine) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !want(e) {
        assert!(Instant::now() < deadline, "never {what}: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

const PIECE: u32 = 32 * 1024;

/// PM-01/02 (and health): one file on the only peer, the other on none.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_no_peer_has_shows_as_unavailable_and_skipping_it_lets_the_torrent_finish() {
    for format in [TorrentFormat::Hybrid, TorrentFormat::V2] {
        let dir = scratch(&format!("{format:?}"));
        let src = dir.0.join("src").join("Pack");
        let (a, b) = (body(1, 10 * PIECE as usize + 100), body(2, 7 * PIECE as usize + 9));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.bin"), &a).unwrap();
        std::fs::write(src.join("b.bin"), &b).unwrap();
        let made = create_torrent(CreateOptions { source: src.clone(), format, piece_size: Some(PIECE), ..Default::default() }, Arc::new(CreateProgress::default()))
            .await
            .unwrap();
        let idx = |name: &str| made.info.files.iter().position(|f| f.path.last().is_some_and(|n| n == name)).unwrap();
        let (ia, ib) = (idx("a.bin"), idx("b.bin"));
        let (pa, pb) = (11u32, 8u32); // a: 10 pieces and a tail; b: 7 and a tail.

        // The only peer has a.bin alone.
        let seed_dir = dir.0.join("seed");
        std::fs::create_dir_all(&seed_dir).unwrap();
        std::fs::write(seed_dir.join("a.bin"), &a).unwrap();
        let seed = engine(&dir.0.join("seed-state"), Vec::new()).await;
        let sid = seed.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: seed_dir, only_files: Some(vec![ia]), ..Default::default() }).await.unwrap();
        until(&seed, sid, "seeding a.bin", |e| e.snapshot(sid).is_some_and(|s| s.phase == TorrentPhase::Complete)).await;
        let port = seed.listen_addr().unwrap().port();

        let leech = engine(&dir.0.join("leech-state"), vec![SocketAddr::from(([127, 0, 0, 1], port))]).await;
        let out = dir.0.join("out");
        let spec = AddSpec { torrent_bytes: made.bytes.clone(), output_dir: out.clone(), ..Default::default() };
        let id = leech.add(spec.clone()).await.unwrap();
        until(&leech, id, "a.bin whole", |e| e.snapshot(id).is_some_and(|s| s.file_progress.get(ia).copied() == Some(a.len() as u64))).await;
        let map = leech.piece_map(id, 1024).await.expect("a map");
        assert_eq!(map.pieces, pa + pb, "{format:?}");
        assert_eq!(map.totals, PieceCell { verified: pa, unavailable: pb, ..Default::default() }, "{format:?}: exactly b.bin's pieces are on no peer");
        assert_eq!(map.cells.len(), (pa + pb) as usize, "one cell a piece when they fit");
        assert!(map.cells[..pa as usize].iter().all(|c| c.verified == 1) && map.cells[pa as usize..].iter().all(|c| c.unavailable == 1), "in order");
        assert_eq!(map.availability_min, Some(0));
        let small = leech.piece_map(id, 4).await.unwrap();
        assert_eq!(small.cells.len(), 4);
        assert_eq!(small.cells.iter().map(|c| c.verified + c.unavailable).sum::<u32>(), pa + pb, "every piece in one cell");
        let h = leech.health(id).await.expect("health");
        assert_eq!((h.missing_pieces, h.unavailable_pieces, h.seeds_connected), (pb, pb, 0), "{format:?}: {h:?}");
        assert_eq!(leech.snapshot(id).unwrap().phase, TorrentPhase::Downloading, "it cannot finish");

        // Only a.bin, chosen: b.bin's pieces are skipped and it finishes.
        leech.add(AddSpec { only_files: Some(vec![ia]), ..spec }).await.unwrap();
        until(&leech, id, "complete", |e| e.snapshot(id).is_some_and(|s| s.phase == TorrentPhase::Complete)).await;
        let map = leech.piece_map(id, 1024).await.unwrap();
        assert_eq!(map.totals, PieceCell { verified: pa, skipped: pb, ..Default::default() }, "{format:?}");
        assert_eq!((map.availability_min, map.availability_mean_x100), (None, None));
        let h = leech.health(id).await.unwrap();
        assert_eq!((h.missing_pieces, h.unavailable_pieces), (0, 0));
        assert_eq!(std::fs::read(out.join("a.bin")).unwrap(), a);
        let _ = ib;
        leech.shutdown().await;
        seed.shutdown().await;
    }
}
