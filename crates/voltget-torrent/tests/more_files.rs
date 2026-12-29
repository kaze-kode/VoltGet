// SPDX-License-Identifier: AGPL-3.0-only
//! A finished torrent given more of its files (S12 chain-2 finding), at the
//! engine: the moment the choice widens it is no longer complete (complete
//! needs every wanted file's verified bytes, whatever libtorrent's "finished"
//! says while the new priorities are on their way), it reconnects to the seed
//! it knows, downloads the new files, and finishes again byte-exact.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentPhase};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed)).collect()
}

async fn until_phase(e: &TorrentEngine, id: TorrentHandleId, phase: TorrentPhase) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while e.snapshot(id).map(|s| s.phase) != Some(phase) {
        assert!(Instant::now() < deadline, "never {phase:?}: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_torrent_is_not_complete_the_moment_more_of_it_is_wanted() {
    let dir = std::env::temp_dir().join(format!("voltget-more-engine-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = Scratch(dir);
    let (a, b) = (body(1, 150_001), body(2, 220_003));
    let files: Vec<(Vec<String>, &[u8])> = vec![(vec!["a.bin".into()], &a), (vec!["b.bin".into()], &b)];
    let torrent = voltget_torrent::testing::write_v1_with("Two", &files, false, &[], false);
    for (path, content) in &files {
        let p = dir.0.join("seed").join("Two").join(&path[0]);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
    let seed = voltget_torrent::testing::plain_seed(&torrent, &dir.0.join("seed"), None).await.unwrap();
    let e = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        local_test_swarm: true,
        initial_peers: vec![SocketAddr::from(([127, 0, 0, 1], seed.port))],
        ..Default::default()
    })
    .await
    .unwrap();
    let out = dir.0.join("out");
    let id = e.add(AddSpec { torrent_bytes: torrent, output_dir: out.clone(), only_files: Some(vec![0]), ..Default::default() }).await.unwrap();
    until_phase(&e, id, TorrentPhase::Complete).await;
    assert_eq!(std::fs::read(out.join("a.bin")).unwrap(), a);
    // Both files wanted now: not complete from this moment on.
    e.set_file_levels(id, &[4, 4]).await.unwrap();
    let s = e.snapshot(id).unwrap();
    assert_ne!(s.phase, TorrentPhase::Complete, "complete the moment more was wanted: {s:?}");
    until_phase(&e, id, TorrentPhase::Complete).await;
    assert_eq!(std::fs::read(out.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(out.join("b.bin")).unwrap(), b, "the new file whole");
    let s = e.snapshot(id).unwrap();
    assert_eq!(s.downloaded_bytes, (a.len() + b.len()) as u64);
    e.shutdown().await;
    seed.session.close();
}

/// RN-08 at the engine, made deterministic (S12 chain 5 pre-check: 4 of 8 Core
/// runs stalled). A torrent that finished and was left by its only peer, a
/// seed, is given more files: it must reconnect to that seed and finish.
/// libtorrent 2.1.2 kept its count of peers worth dialling from the finished
/// state (seeds left out, so 0) and never recounted it when the torrent became
/// incomplete again: it dialled no one until a peer it had never seen turned
/// up. Fixed in the overlay patch (`torrent::resume_download` recounts).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_torrent_left_by_its_seed_dials_it_again_for_more_files() {
    let dir = std::env::temp_dir().join(format!("voltget-more-redial-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = Scratch(dir);
    let (a, b) = (body(3, 150_001), body(4, 220_003));
    let files: Vec<(Vec<String>, &[u8])> = vec![(vec!["a.bin".into()], &a), (vec!["b.bin".into()], &b)];
    let torrent = voltget_torrent::testing::write_v1_with("Redial", &files, false, &[], false);
    for (path, content) in &files {
        let p = dir.0.join("seed").join("Redial").join(&path[0]);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
    let seed = voltget_torrent::testing::plain_seed(&torrent, &dir.0.join("seed"), None).await.unwrap();
    let e = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        local_test_swarm: true,
        initial_peers: vec![SocketAddr::from(([127, 0, 0, 1], seed.port))],
        ..Default::default()
    })
    .await
    .unwrap();
    let out = dir.0.join("out");
    let id = e.add(AddSpec { torrent_bytes: torrent, output_dir: out.clone(), only_files: Some(vec![0]), ..Default::default() }).await.unwrap();
    until_phase(&e, id, TorrentPhase::Complete).await;
    // Finished: libtorrent leaves the seed (two seeds have nothing to trade),
    // then its once-a-second tick counts who is worth dialling as a finished
    // torrent would (no seed). Both are waited for, so the state is the stall's.
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).map(|s| s.peers_connected) != Some(0) {
        assert!(Instant::now() < deadline, "the seed was never left: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(e.snapshot(id).unwrap().peers_known, 1, "the seed is still known");
    e.set_file_levels(id, &[4, 4]).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "the known seed was never dialled again: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(std::fs::read(out.join("b.bin")).unwrap(), b, "the new file whole");
    assert_eq!(e.snapshot(id).unwrap().downloaded_bytes, (a.len() + b.len()) as u64, "counted once");
    e.shutdown().await;
    seed.session.close();
}
