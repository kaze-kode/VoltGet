// SPDX-License-Identifier: AGPL-3.0-only
//! The add race (Torrent program S11): libtorrent may post a torrent's first
//! alerts before add_torrent returns — its check finished at once (no file
//! exists yet), and blocks asked of a web seed. The shim holds its lock across
//! the add, so the pump, which handles alerts only under it, cannot see them
//! before the torrent is registered. Lost, a Multi-WAN torrent's first blocks
//! were never charged to an adapter (quotas and the per-adapter numbers counted
//! too little). A test build holds right after add_torrent for as long as
//! asked: what arrives meanwhile must still be counted and charged. Its own
//! test binary: the hold is asked for process-wide.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_testserver::{Behaviour, TestOrigin};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::testing::make_single_file_torrent;

fn with_web_seeds(torrent: &[u8], urls: &[String]) -> Bytes {
    let mut t = torrent[..torrent.len() - 1].to_vec();
    t.extend_from_slice(b"8:url-listl");
    for u in urls {
        t.extend_from_slice(format!("{}:{u}", u.len()).as_bytes());
    }
    t.extend_from_slice(b"ee");
    Bytes::from(t)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_arrives_while_a_torrent_is_being_added_is_counted_and_charged() {
    let dir = std::env::temp_dir().join(format!("voltget-add-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let content: Vec<u8> = (0..(3 * 1024 * 1024 + 13)).map(|i: usize| (i as u8).wrapping_mul(29).wrapping_add(5)).collect();
    let made = make_single_file_torrent(&dir.join("seed"), "r.bin", &content).await.unwrap();
    // Paced, so the torrent is still fetching once it is registered (its
    // connection open): what came during the hold is charged then.
    let mut paced = Behaviour::serving(content.clone());
    paced.throttle_bps = Some(1024 * 1024);
    let origin = TestOrigin::start(paced).await.unwrap();
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let adapters: Vec<IpAddr> = vec!["127.0.0.2".parse().unwrap(), "127.0.0.3".parse().unwrap()];
    // Every add from here holds 300 ms right after add_torrent: the check of a
    // torrent with no file on disk finishes in that time, and its web seed is
    // already sending.
    std::env::set_var("VOLTGET_TEST_ADD_STALL_MS", "300");
    let spec = AddSpec { torrent_bytes: with_web_seeds(&made.bytes, &[origin.file_url()]), output_dir: dir.join("out"), multi_wan: Some(adapters), ..Default::default() };
    let id = engine.add(spec).await.unwrap();
    std::env::remove_var("VOLTGET_TEST_ADD_STALL_MS");
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "never complete: {:?}", engine.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let s = engine.snapshot(id).unwrap();
    assert!(std::fs::read(dir.join("out").join("r.bin")).unwrap() == content);
    let len = content.len() as u64;
    assert_eq!((s.downloaded_bytes, s.network_verified_bytes), (len, len), "every verified byte counted");
    let charged: u64 = s.adapters.iter().map(|a| a.verified).sum();
    assert_eq!(charged, len, "each byte charged to one adapter once, the first ones included: {:?}", s.adapters);
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
