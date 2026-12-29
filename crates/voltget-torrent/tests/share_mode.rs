// SPDX-License-Identifier: AGPL-3.0-only
//! Share mode, evaluated (Torrent program S11 row 11) — and not offered.
//!
//! libtorrent's share mode (`torrent_flags::share_mode`) downloads pieces only
//! to upload them, aiming at a share ratio (`share_mode_target`, 3): it never
//! sets out to have the torrent. This test records what it does in a small
//! swarm, through libtorrent directly (VoltGet never sets the flag), as the
//! evidence for the decision in docs/TORRENT.md. Measured: beside an
//! ordinary peer that fetched the whole file, the share-mode torrent fetched
//! nothing at all, and libtorrent called it "finished" — its idea of done is
//! not the user's file. Where it does fetch, it keeps only the pieces it can
//! pass on: fragments of files the user did not choose to have. None of which
//! fits a download manager's "fetch this, verified, to here".

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::testing::{free_port, make_single_file_torrent};
use voltget_torrent_lt::{LtAdd, LtConfig, LtSession};

async fn engine(state: std::path::PathBuf, peers: Vec<SocketAddr>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig { state_dir: state, dht: false, local_discovery: false, disable_trackers: true, initial_peers: peers, local_test_swarm: true, ..Default::default() })
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_in_share_mode_never_completes_and_keeps_only_fragments() {
    let dir = std::env::temp_dir().join(format!("voltget-sharemode-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let len = 4 * 1024 * 1024 + 3;
    let content: Vec<u8> = (0..len).map(|i: usize| (i as u8).wrapping_mul(97)).collect();
    let made = make_single_file_torrent(&dir.join("seed"), "s.bin", &content).await.unwrap();
    // A seed, capped so the swarm is slow enough to watch.
    let seed = engine(dir.join("seed-state"), Vec::new()).await;
    let sid = seed.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: made.data_dir.clone(), upload_limit_bps: Some(512 * 1024), ..Default::default() }).await.unwrap();
    while seed.snapshot(sid).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let seed_at = SocketAddr::from(([127, 0, 0, 1], seed.listen_addr().unwrap().port()));
    // The share-mode peer: libtorrent directly, the flag set.
    let share = LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from(([127, 0, 0, 1], free_port()))],
        outgoing: vec!["127.0.0.1".parse().unwrap()],
        multiple_connections_per_ip: true,
        ..Default::default()
    })
    .unwrap();
    let out = dir.join("share-out");
    std::fs::create_dir_all(&out).unwrap();
    let id = share.add(LtAdd { torrent: Some(&made.bytes), save_path: Some(&out), share_mode: true, peers: vec![seed_at], ..Default::default() }).unwrap();
    let share_at = SocketAddr::from(([127, 0, 0, 1], share.listen_port().unwrap()));
    // An ordinary peer that knows both.
    let leech = engine(dir.join("leech-state"), vec![seed_at, share_at]).await;
    let lid = leech.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: dir.join("leech-out"), ..Default::default() }).await.unwrap();
    let started = Instant::now();
    while leech.snapshot(lid).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(started.elapsed() < Duration::from_secs(90), "the ordinary peer never finished");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Let the share-mode peer go on as long again.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let st = share.status(id).unwrap();
    eprintln!(
        "SHARE MODE: flag {}, has {} of {len} bytes, downloaded {} (payload), uploaded {}, finished {}, seeding {}",
        st.flags.share_mode, st.total_done, st.downloaded, st.uploaded, st.finished, st.seeding
    );
    assert!(st.flags.share_mode, "the flag held");
    assert!(!st.seeding && st.total_done < len as u64, "a share-mode torrent does not set out to have the torrent: {st:?}");
    // libtorrent's "finished" says nothing about having the file.
    if st.finished {
        assert!(st.total_done < len as u64);
    }
    share.close();
    leech.shutdown().await;
    seed.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
