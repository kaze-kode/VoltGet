// SPDX-License-Identifier: AGPL-3.0-only
//! Connection limits and upload slots (Torrent program S12 row 1): what is
//! asked is what libtorrent holds (read back from it, not from VoltGet's own
//! record), a torrent's own limit holds against more peers than it allows, a
//! speed-cap change never resets it, and the limit shared by every torrent is
//! split between the sessions so that together they never exceed it.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_testserver::TcpRelay;
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentOptions, TorrentPhase};
use voltget_torrent::testing::make_single_file_torrent;

const MIB: usize = 1024 * 1024;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-limits-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(19).wrapping_add(seed)).collect()
}

fn sa(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

async fn engine(state: &Path, peers: Vec<SocketAddr>, connections: Option<u32>, slots: Option<u32>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: peers,
        local_test_swarm: true,
        connections_limit: connections,
        upload_slots: slots,
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn until_phase(e: &TorrentEngine, id: TorrentHandleId, phase: TorrentPhase) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while e.snapshot(id).map(|s| s.phase) != Some(phase) {
        assert!(Instant::now() < deadline, "never {phase:?}: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A seed on 127.0.0.1 and `hosts` relays in front of it, each "another host".
async fn swarm(dir: &Path, len: usize, hosts: &[&str], upload_bps: u64) -> (Bytes, Vec<u8>, TorrentEngine, Vec<TcpRelay>) {
    let content = body(1, len);
    let made = make_single_file_torrent(&dir.join("seed"), "l.bin", &content).await.unwrap();
    let s = engine(&dir.join("seed-state"), Vec::new(), None, None).await;
    let id = s.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: made.data_dir.clone(), upload_limit_bps: Some(upload_bps), ..Default::default() }).await.unwrap();
    until_phase(&s, id, TorrentPhase::Complete).await;
    let port = s.listen_addr().unwrap().port();
    let mut relays = Vec::new();
    for h in hosts {
        relays.push(TcpRelay::start_on(sa(&format!("{h}:0")), sa(&format!("127.0.0.1:{port}"))).await.unwrap());
    }
    (made.bytes, content, s, relays)
}

/// CL-01: the session's limits are libtorrent's from the start and follow a
/// live change (read back from libtorrent itself).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_shared_limits_are_what_libtorrent_holds_from_the_start_and_live() {
    let dir = scratch("readback");
    let e = engine(&dir.0.join("state"), Vec::new(), Some(37), Some(5)).await;
    assert_eq!(e.session_counts(), vec![(Some(37), Some(5))]);
    e.set_connection_limits(Some(12), Some(2));
    assert_eq!(e.session_counts(), vec![(Some(12), Some(2))]);
    e.set_connection_limits(None, None);
    assert_eq!(e.session_counts(), vec![(Some(200), Some(8))], "back to libtorrent's own");
    e.shutdown().await;
}

/// CL-02: a torrent's own connection limit holds against more hosts than it
/// allows (it never has more than 2 at once) and it still finishes; what it
/// holds is read back from libtorrent. CL-03: a speed-cap change after it
/// never resets the counts (it once did: the cap call sent "no limit" for
/// them).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrents_own_connection_limit_holds_and_a_cap_change_never_resets_it() {
    let dir = scratch("own");
    let (torrent, content, seed, relays) = swarm(&dir.0, 3 * MIB + 3, &["127.0.0.2", "127.0.0.3", "127.0.0.4", "127.0.0.5"], 512 * 1024).await;
    let peers: Vec<SocketAddr> = relays.iter().map(|r| r.addr).collect();
    let e = engine(&dir.0.join("leech"), peers, None, None).await;
    let options = TorrentOptions { max_connections: Some(2), max_uploads: Some(1), ..Default::default() };
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), options, ..Default::default() }).await.unwrap();
    assert_eq!(e.options(id).map(|o| (o.max_connections, o.max_uploads)), Some((Some(2), Some(1))), "what libtorrent holds");
    e.set_limits(id, Some(4 * MIB as u64), None).unwrap();
    assert_eq!(e.options(id).map(|o| (o.max_connections, o.max_uploads)), Some((Some(2), Some(1))), "a cap change keeps the counts");
    let mut most = 0;
    let deadline = Instant::now() + Duration::from_secs(90);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "never complete: {:?}", e.snapshot(id));
        most = most.max(e.peers(id).await.len());
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!((1..=2).contains(&most), "at most 2 connections at once, it had {most}");
    let reached = relays.iter().filter(|r| !r.connections().is_empty()).count();
    assert!(reached >= 1, "the hosts were reachable");
    assert!(std::fs::read(dir.0.join("out").join("l.bin")).unwrap() == content);
    // Lifted live: libtorrent holds no limit of its own for it.
    e.set_options(id, TorrentOptions::default()).unwrap();
    assert_eq!(e.options(id).map(|o| (o.max_connections, o.max_uploads)), Some((None, None)));
    e.shutdown().await;
    seed.shutdown().await;
}

/// CL-04: the shared limit with a Multi-WAN torrent running beside a standard
/// one: split between the two sessions, together never more than asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_shared_limits_are_split_between_the_sessions() {
    let dir = scratch("split");
    let (torrent, _content, seed, relays) = swarm(&dir.0, MIB + 7, &["127.0.0.3"], 128 * 1024).await;
    let content2 = body(2, MIB + 9);
    let made2 = make_single_file_torrent(&dir.0.join("seed2"), "m.bin", &content2).await.unwrap();
    let e = engine(&dir.0.join("leech"), vec![relays[0].addr], Some(40), Some(6)).await;
    let a = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out-a"), ..Default::default() }).await.unwrap();
    let mw: Vec<std::net::IpAddr> = vec!["127.0.0.4".parse().unwrap(), "127.0.0.5".parse().unwrap()];
    let b = e.add(AddSpec { torrent_bytes: made2.bytes.clone(), output_dir: dir.0.join("out-b"), multi_wan: Some(mw), ..Default::default() }).await.unwrap();
    assert!(e.is_multi_wan(b) && !e.is_multi_wan(a));
    let counts = e.session_counts();
    assert_eq!(counts.len(), 2, "both sessions run");
    let (c, u): (i64, i64) = counts.iter().fold((0, 0), |(c, u), (x, y)| (c + x.unwrap(), u + y.unwrap()));
    assert!(c <= 40 && u <= 6, "together never more than asked: {counts:?}");
    assert!(counts.iter().all(|(x, y)| x.unwrap() >= 2 && y.unwrap() >= 1), "neither starved: {counts:?}");
    e.shutdown().await;
    seed.shutdown().await;
}
