// SPDX-License-Identifier: AGPL-3.0-only
//! Super seeding (BEP 16 "initial seeding"), Torrent program S11 row 5.
//!
//! What it changes is what the seed says it has: each peer is offered a
//! piece or two at a time (libtorrent keeps two on offer per peer), different
//! ones to each where it can, and more only as those are passed on. So a peer of a super seed never sees
//! a seed, and the first pieces handed out are all different. It is not
//! faster; it must still deliver every byte, within the caps, and leave
//! normal seeding, private torrents and pausing exactly as they were.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentOptions, TorrentPhase};
use voltget_torrent::testing::{make_single_file_torrent, write_v1_with};

const MIB: usize = 1024 * 1024;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-superseed-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed)).collect()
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

/// What libtorrent holds for a torrent, once it says so (its status is read
/// from a cache refreshed four times a second).
async fn until_options(engine: &TorrentEngine, id: TorrentHandleId, want: TorrentOptions) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while engine.options(id) != Some(want) {
        assert!(Instant::now() < deadline, "never applied: {want:?}, holds {:?}", engine.options(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn until_phase(engine: &TorrentEngine, id: TorrentHandleId, phase: TorrentPhase, within: Duration) {
    let deadline = Instant::now() + within;
    while engine.snapshot(id).map(|s| s.phase) != Some(phase) {
        assert!(Instant::now() < deadline, "never {phase:?}: {:?}", engine.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A VoltGet engine seeding `torrent` from `data_dir`, and the address it is reached on.
async fn seeder(dir: &Path, torrent: Bytes, data_dir: &Path, options: TorrentOptions, upload_bps: Option<u64>) -> (TorrentEngine, TorrentHandleId, SocketAddr) {
    let e = engine(&dir.join("seed-state"), Vec::new()).await;
    let id = e
        .add(AddSpec { torrent_bytes: torrent, output_dir: data_dir.to_path_buf(), upload_limit_bps: upload_bps, options, ..Default::default() })
        .await
        .unwrap();
    until_phase(&e, id, TorrentPhase::Complete, Duration::from_secs(30)).await;
    let addr = SocketAddr::from(([127, 0, 0, 1], e.listen_addr().unwrap().port()));
    (e, id, addr)
}

/// How a leecher sees the seed it is connected to: whether it looks like a
/// seed, and the most of the torrent it ever said it had (millionths).
#[derive(Debug, Default)]
struct SeenSeed {
    ever_a_seed: bool,
    most_ppm: u32,
    samples: u32,
}

async fn leech(dir: &Path, tag: &str, torrent: Bytes, seed: SocketAddr, watch_until_ppm: u32) -> (TorrentEngine, TorrentHandleId, SeenSeed, PathBuf) {
    let e = engine(&dir.join(format!("{tag}-state")), vec![seed]).await;
    let out = dir.join(format!("{tag}-out"));
    let id = e.add(AddSpec { torrent_bytes: torrent, output_dir: out.clone(), ..Default::default() }).await.unwrap();
    let mut seen = SeenSeed::default();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = e.snapshot(id).unwrap();
        let mine = (s.downloaded_bytes * 1_000_000).checked_div(s.selected_bytes).unwrap_or(0) as u32;
        if mine >= watch_until_ppm || s.phase == TorrentPhase::Complete {
            break;
        }
        for p in e.peers(id).await {
            if p.address.ends_with(&format!(":{}", seed.port())) {
                seen.ever_a_seed |= p.seed;
                seen.most_ppm = seen.most_ppm.max(p.progress_ppm);
                seen.samples += 1;
            }
        }
        assert!(Instant::now() < deadline, "the leecher made no progress: {s:?}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    (e, id, seen, out)
}

/// SS-01: a super seed never shows itself as a seed and offers little at a
/// time; it still delivers every byte, verified, within its upload cap. The
/// same seed without it shows itself as a seed at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_super_seed_offers_a_piece_at_a_time_and_still_delivers_everything() {
    for on in [true, false] {
        let dir = scratch("one");
        let content = body(1, 2 * MIB + 7);
        let len = content.len() as u64;
        let made = make_single_file_torrent(&dir.0.join("seed"), "f.bin", &content).await.unwrap();
        let cap = 512 * 1024;
        let (seed, sid, addr) = seeder(&dir.0, made.bytes.clone(), &made.data_dir, TorrentOptions { super_seeding: on, ..Default::default() }, Some(cap)).await;
        until_options(&seed, sid, TorrentOptions { super_seeding: on, ..Default::default() }).await;
        let started = Instant::now();
        let (leecher, lid, seen, out) = leech(&dir.0, "leech", made.bytes.clone(), addr, 500_000).await;
        assert!(seen.samples > 0, "the leecher never saw the seed");
        if on {
            assert!(!seen.ever_a_seed, "a super seed showed itself as a seed: {seen:?}");
            // It says it has what it has handed out, and no more: never the
            // whole torrent while the peer is still at half.
            assert!(seen.most_ppm < 900_000, "a super seed offered nearly everything at once: {seen:?}");
        } else {
            assert!(seen.ever_a_seed && seen.most_ppm == 1_000_000, "a normal seed is seen as one: {seen:?}");
        }
        until_phase(&leecher, lid, TorrentPhase::Complete, Duration::from_secs(60)).await;
        let took = started.elapsed();
        assert!(std::fs::read(out.join("f.bin")).unwrap() == content, "on={on}: every byte, exact");
        assert_eq!(leecher.snapshot(lid).unwrap().network_verified_bytes, len);
        let floor = Duration::from_secs_f64(len as f64 / cap as f64 * 0.7);
        assert!(took >= floor, "on={on}: the upload cap was not kept ({took:?} for {len} bytes at {cap} B/s)");
        let deadline = Instant::now() + Duration::from_secs(5);
        while seed.snapshot(sid).unwrap().uploaded_bytes < len {
            assert!(Instant::now() < deadline, "the seed never counted what it gave: {:?}", seed.snapshot(sid));
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        leecher.shutdown().await;
        seed.shutdown().await;
    }
}

/// SS-02: four peers at once: the first pieces each is given are its own —
/// no two peers start with the same piece. A private torrent, so the peers
/// cannot find one another (no peer exchange) and everything each has came
/// from the seed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_super_seed_hands_each_peer_a_different_first_piece() {
    let dir = scratch("four");
    let content = body(2, 2 * MIB + 9);
    let root = dir.0.join("seed");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("g.bin"), &content).unwrap();
    let torrent = write_v1_with("g.bin", &[(vec!["g.bin".to_string()], content.as_slice())], true, &[], true);
    let (seed, _sid, addr) = seeder(&dir.0, torrent.clone(), &root, TorrentOptions { super_seeding: true, ..Default::default() }, Some(128 * 1024)).await;
    let mut leechers = Vec::new();
    for i in 0..4 {
        let e = engine(&dir.0.join(format!("l{i}-state")), vec![addr]).await;
        let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join(format!("l{i}-out")), ..Default::default() }).await.unwrap();
        leechers.push((e, id));
    }
    let mut first: Vec<Option<Vec<usize>>> = vec![None; leechers.len()];
    let deadline = Instant::now() + Duration::from_secs(60);
    while first.iter().any(Option::is_none) {
        assert!(Instant::now() < deadline, "not every peer got a piece: {first:?}");
        for (i, (e, id)) in leechers.iter().enumerate() {
            if first[i].is_none() {
                let have = e.verified_pieces(*id).await;
                let got: Vec<usize> = have.iter().enumerate().filter(|(_, h)| **h).map(|(p, _)| p).collect();
                if !got.is_empty() {
                    // Two on offer per peer, and one more may have followed.
                    assert!(got.len() <= 3, "peer {i} got many pieces at once from a super seed: {got:?}");
                    first[i] = Some(got);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let all: Vec<usize> = first.iter().flatten().flatten().copied().collect();
    let mut distinct = all.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), all.len(), "two peers were handed the same piece first: {first:?}");
    for (e, _) in leechers {
        e.shutdown().await;
    }
    seed.shutdown().await;
}

/// SS-03: super seeding sits beside a private torrent's rules (no DHT, PEX or
/// local discovery), survives a pause, and can be turned off while seeding:
/// the next peer sees an ordinary seed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn super_seeding_keeps_private_rules_survives_a_pause_and_turns_off_live() {
    let dir = scratch("private");
    let content = body(3, MIB + 11);
    let root = dir.0.join("seed");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("p.bin"), &content).unwrap();
    let torrent = write_v1_with("p.bin", &[(vec!["p.bin".to_string()], content.as_slice())], true, &[], true);
    // Capped, so a peer looks at it many times while it downloads.
    let (seed, sid, addr) = seeder(&dir.0, torrent.clone(), &root, TorrentOptions { super_seeding: true, ..Default::default() }, Some(256 * 1024)).await;
    let d = seed.discovery(sid).unwrap();
    assert!(!d.dht && !d.pex && !d.lsd, "a private torrent stays private: {d:?}");
    seed.pause(sid).await.unwrap();
    seed.resume(sid).await.unwrap();
    until_phase(&seed, sid, TorrentPhase::Complete, Duration::from_secs(30)).await;
    until_options(&seed, sid, TorrentOptions { super_seeding: true, ..Default::default() }).await;
    let (l1, _, seen, _) = leech(&dir.0, "after-pause", torrent.clone(), addr, 300_000).await;
    assert!(!seen.ever_a_seed && seen.samples > 0, "still super seeding after a pause: {seen:?}");
    l1.shutdown().await;
    seed.set_options(sid, TorrentOptions { super_seeding: false, ..Default::default() }).unwrap();
    until_options(&seed, sid, TorrentOptions { super_seeding: false, ..Default::default() }).await;
    let (l2, lid, seen, out) = leech(&dir.0, "after-off", torrent, addr, 500_000).await;
    assert!(seen.ever_a_seed, "an ordinary seed again: {seen:?}");
    until_phase(&l2, lid, TorrentPhase::Complete, Duration::from_secs(60)).await;
    assert!(std::fs::read(out.join("p.bin")).unwrap() == content);
    let d = seed.discovery(sid).unwrap();
    assert!(!d.dht && !d.pex && !d.lsd);
    l2.shutdown().await;
    seed.shutdown().await;
}
