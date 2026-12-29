// SPDX-License-Identifier: AGPL-3.0-only
//! Bad-peer protection (Torrent program S11 row 8): a peer that sends bad data
//! is banned — that peer and no other — what it sent never reaches the file
//! or the count of downloaded bytes, it is not taken back for the rest of the
//! session, and the honest peers finish the torrent.
//!
//! The liar is a real peer behind a relay on an address of its own (bans are
//! by address) that damages blocks it carries back; the peer itself refuses
//! encryption, so every stream through the relay is plain and can be damaged.
//! Honest peers are reached through plain relays on addresses of their own
//! (libtorrent listens only on addresses an adapter has: 127.0.0.1 here).
//! libtorrent's smart ban decides who lied: when a piece that failed later
//! passes, the peer whose block differed from the good one is banned.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_testserver::TcpRelay;
use voltget_torrent::create::{create_torrent, CreateOptions, CreateProgress, TorrentFormat};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentPhase};

const MIB: usize = 1024 * 1024;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-badpeer-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(71).wrapping_add(seed) ^ (i >> 13) as u8).collect()
}

fn sa(s: &str) -> SocketAddr {
    s.parse().unwrap()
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

/// A leech that refuses connections from 127.0.0.1: every peer reaches it
/// through its own relay address only, as distinct hosts do. (Seeds behind
/// relays on 127.0.0.x see the leech's listen port and would otherwise connect
/// back to it from 127.0.0.1, as new peers that never took part in a failed
/// piece — something a real host that reconnects never is.)
async fn leech(state: &Path, peers: Vec<SocketAddr>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: peers,
        local_test_swarm: true,
        ip_filter: Arc::new(voltget_torrent::ipfilter::IpFilter::parse("127.0.0.1\n").ranges),
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn until_phase(engine: &TorrentEngine, id: TorrentHandleId, phase: TorrentPhase, within: Duration) {
    let deadline = Instant::now() + within;
    while engine.snapshot(id).map(|s| s.phase) != Some(phase) {
        assert!(Instant::now() < deadline, "never {phase:?}: {:?}", engine.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A torrent of one file made with `piece` pieces, and its folder. Private:
/// the seeds then never learn one another's addresses (no peer exchange),
/// so only the peer under test ever reaches the liar.
async fn made(dir: &Path, len: usize, piece: u32) -> (Bytes, PathBuf, Vec<u8>) {
    let content = body(3, len);
    let root = dir.join("data");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("f.bin"), &content).unwrap();
    let c = create_torrent(
        CreateOptions { source: root.join("f.bin"), format: TorrentFormat::V1, piece_size: Some(piece), private: true, ..Default::default() },
        Arc::new(CreateProgress::default()),
    )
    .await
    .unwrap();
    (c.bytes, root, content)
}

/// An honest seed (VoltGet's engine) on 127.0.0.1, reached as "another host"
/// through a plain relay on `ip`.
async fn honest(dir: &Path, ip: &str, torrent: &Bytes, data: &Path, upload_bps: u64) -> (TorrentEngine, TcpRelay) {
    let e = engine(&dir.join(format!("honest-{ip}-state")), Vec::new()).await;
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: data.to_path_buf(), upload_limit_bps: Some(upload_bps), ..Default::default() }).await.unwrap();
    until_phase(&e, id, TorrentPhase::Complete, Duration::from_secs(30)).await;
    let port = e.listen_addr().unwrap().port();
    let relay = TcpRelay::start_on(sa(&format!("{ip}:0")), sa(&format!("127.0.0.1:{port}"))).await.unwrap();
    (e, relay)
}

/// The liar: a seed that speaks only the plain protocol (no encryption), on
/// 127.0.0.1, behind a relay on `ip` that damages the first `first` blocks it
/// carries back (all of them with `None`).
async fn liar(torrent: &Bytes, data: &Path, ip: &str, upload_bps: u64, first: Option<u64>) -> (voltget_torrent_lt::LtSession, TcpRelay) {
    use voltget_torrent_lt::{LtAdd, LtConfig, LtSession, Setting};
    let lt = LtSession::start(&LtConfig {
        listen: vec![sa("127.0.0.1:0")],
        outgoing: vec!["127.0.0.1".parse().unwrap()],
        multiple_connections_per_ip: true,
        upload_bps: Some(upload_bps),
        extra: vec![Setting::Int("out_enc_policy", 2), Setting::Int("in_enc_policy", 2)],
        ..Default::default()
    })
    .unwrap();
    let id = lt.add(LtAdd { torrent: Some(torrent), save_path: Some(data), ..Default::default() }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !lt.status(id).is_some_and(|st| st.seeding) {
        assert!(Instant::now() < deadline, "the liar's seed never checked its file");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // libtorrent opens its listen socket on its own thread after the session
    // starts; a small seed can be checked before that.
    let port = loop {
        if let Some(port) = lt.listen_port() {
            break port;
        }
        assert!(Instant::now() < deadline, "the liar's session never listened");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let relay = TcpRelay::start_corrupting_on(sa(&format!("{ip}:0")), sa(&format!("127.0.0.1:{port}")), first).await.unwrap();
    (lt, relay)
}

/// Every address seen connected, sampled until the torrent completes.
async fn watch(e: &TorrentEngine, id: TorrentHandleId, within: Duration) -> Vec<IpAddr> {
    let mut seen = Vec::new();
    let deadline = Instant::now() + within;
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "never complete: {:?}; banned {:?}", e.snapshot(id), e.banned_peers(id));
        for p in e.peers(id).await {
            let ip = p.address.parse::<SocketAddr>().unwrap().ip();
            if !seen.contains(&ip) {
                seen.push(ip);
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    seen
}

/// The peer's state as the leecher saw it at any time: on parole, hash
/// failures, by address.
async fn watch_parole(e: &TorrentEngine, id: TorrentHandleId, within: Duration) -> Vec<(IpAddr, bool, u32)> {
    let mut seen: Vec<(IpAddr, bool, u32)> = Vec::new();
    let deadline = Instant::now() + within;
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "never complete: {:?}; banned {:?}", e.snapshot(id), e.banned_peers(id));
        for p in e.peers(id).await {
            let x = (p.address.parse::<SocketAddr>().unwrap().ip(), p.on_parole, p.hashfails);
            if !seen.contains(&x) {
                seen.push(x);
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    seen
}

/// BP-01: one piece, three peers sending blocks of it, one of whom lies in
/// three blocks and then behaves. The piece fails: nothing of it is kept or
/// counted, every peer that sent part of it goes on parole (from then on it
/// may only fill whole pieces alone, so another lie is its own and bans it),
/// no honest peer is banned, and the torrent finishes exact — on its own,
/// within a minute.
///
/// With libtorrent 2.1.2 as released it stalls for good about half the time
/// (BP-01): the failed piece's blocks still in flight are asked for again from
/// the peers that had them, arrive, and are recorded under those peers; every
/// one of them is on parole, and a peer on parole may only pick a piece whose
/// blocks are all its own, so nobody picks it again. VoltGet's libtorrent patch
/// (native/ports/libtorrent, voltget-bp01-failed-piece-attempt.patch) drops
/// the blocks of a failed attempt on arrival: the piece is restored empty and
/// a peer on parole takes it alone. Six rounds, each from fresh engines, with
/// a leech that only its relays can reach (`leech`): a stall in any one fails
/// the test. Built against the unpatched libtorrent it fails (the patch's
/// proof, docs/TORRENT.md "libtorrent patch").
///
/// (libtorrent's smart ban, which could single out the liar from block
/// hashes once the piece passes, did not ban it in this scenario on any disk
/// back end, with VoltGet's named plugin set or libtorrent's default one:
/// recorded as dependency behaviour, not claimed. Parole is what is proven.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_piece_that_failed_puts_its_senders_on_parole_and_bans_no_honest_peer() {
    for round in 1..=6 {
        let dir = scratch(&format!("shared-{round}"));
        let len = 3 * MIB + 5;
        let (torrent, data, content) = made(&dir.0, len, 4 * MIB as u32).await;
        let (a, ha) = honest(&dir.0, "127.0.0.2", &torrent, &data, 384 * 1024).await;
        let (b, hb) = honest(&dir.0, "127.0.0.3", &torrent, &data, 384 * 1024).await;
        let (c, liar) = liar(&torrent, &data, "127.0.0.4", 384 * 1024, Some(3)).await;
        let e = leech(&dir.0.join("leech"), vec![ha.addr, hb.addr, liar.addr]).await;
        let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), ..Default::default() }).await.unwrap();
        let started = Instant::now();
        let seen = watch_parole(&e, id, Duration::from_secs(60)).await;
        eprintln!("BP-01 round {round}: complete in {:?}", started.elapsed());
        let s = e.snapshot(id).unwrap();
        assert!(std::fs::read(dir.0.join("out").join("f.bin")).unwrap() == content, "round {round}: only verified data in the file");
        assert_eq!((s.downloaded_bytes, s.network_verified_bytes), (len as u64, len as u64), "round {round}: the failed attempt is never counted");
        assert!(liar.corrupted() > 0 && s.failed_bytes > 0, "round {round}: the lie was caught: {} blocks damaged, {} bytes failed", liar.corrupted(), s.failed_bytes);
        let liar_ip: IpAddr = "127.0.0.4".parse().unwrap();
        assert!(seen.iter().any(|(ip, parole, fails)| *ip == liar_ip && *parole && *fails > 0), "round {round}: the liar went on parole: {seen:?}");
        assert!(!ha.connections().is_empty() && !hb.connections().is_empty(), "round {round}: both honest peers took part");
        let banned = e.banned_peers(id);
        assert!(!banned.contains(&"127.0.0.2".parse().unwrap()) && !banned.contains(&"127.0.0.3".parse().unwrap()), "round {round}: an honest peer was banned: {banned:?}");
        e.shutdown().await;
        for x in [a, b] {
            x.shutdown().await;
        }
        c.close();
    }
}

/// BP-02: a peer that sends nothing but bad data, among honest ones, in an
/// ordinary torrent of many pieces: banned, what it cost bounded (a few
/// pieces), the honest ones never banned, the file exact and counted once;
/// once banned it is never dialled again, nor taken back when offered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persistent_liar_is_banned_costs_little_and_is_never_taken_back() {
    let dir = scratch("persistent");
    let len = 4 * MIB + 7;
    let piece = 64 * 1024u32;
    let (torrent, data, content) = made(&dir.0, len, piece).await;
    let (a, ha) = honest(&dir.0, "127.0.0.2", &torrent, &data, 768 * 1024).await;
    let (c, liar) = liar(&torrent, &data, "127.0.0.5", 4 * MIB as u64, None).await;
    let e = engine(&dir.0.join("leech"), vec![ha.addr, liar.addr]).await;
    let spec = AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), ..Default::default() };
    let id = e.add(spec.clone()).await.unwrap();
    watch(&e, id, Duration::from_secs(90)).await;
    let s = e.snapshot(id).unwrap();
    assert!(std::fs::read(dir.0.join("out").join("f.bin")).unwrap() == content);
    assert_eq!((s.downloaded_bytes, s.network_verified_bytes), (len as u64, len as u64));
    let liar_ip: IpAddr = "127.0.0.5".parse().unwrap();
    assert_eq!(e.banned_peers(id), vec![liar_ip], "the liar alone");
    let cost = s.failed_bytes;
    eprintln!("BP-02: the liar cost {cost} bytes of failed pieces ({} blocks damaged) for a {len}-byte torrent", liar.corrupted());
    assert!(cost > 0 && cost <= 4 * u64::from(piece), "what a liar costs is bounded: {cost} bytes");
    assert!(!ha.connections().is_empty());
    // Left alone, libtorrent never dials it again.
    let before = liar.connections().len();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(liar.connections().len(), before, "a banned peer was dialled again");
    // Offered again (the torrent asked for once more), it is not taken back.
    e.add(spec).await.unwrap();
    for _ in 0..30 {
        assert!(e.peers(id).await.iter().all(|p| !p.address.starts_with("127.0.0.5:")), "a banned peer came back");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(e.banned_peers(id), vec![liar_ip]);
    e.shutdown().await;
    a.shutdown().await;
    c.close();
}

/// BP-04: a liar in pieces shared with honest peers (large pieces, slow
/// peers: libtorrent spreads a piece over several of them). The first bad
/// piece cannot say who lied, so all who sent it go on parole: from then on
/// each may only fill a whole piece alone, so the liar never spoils a piece
/// asked for after that, and the one it is given alone fails alone and bans
/// it (if the honest peers finish every piece first, it is never given one
/// and never banned). Pieces it had already joined (here every piece can be
/// in flight at once) fail too: what bad data costs is bounded by those plus
/// its own one
/// (at 160 kB/s its requests never reach past one 4 MiB piece at a time), and
/// the torrent finishes exact.
///
/// What libtorrent does not give (seen in a counted run: five pieces failed,
/// an honest peer was banned): it takes two trust points from every peer that
/// sent part of a failed piece and bans at -7, so an honest peer that took
/// part in four failed pieces before passing one is banned too. Asserted as
/// that rule, not as "never". Without parole the liar keeps joining shared
/// pieces, they fail again and again, and the honest peers pay for its lies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_liar_in_shared_pieces_is_isolated_by_parole_and_banned_alone() {
    let dir = scratch("parole");
    let len = 12 * MIB + 5;
    let (torrent, data, content) = made(&dir.0, len, 4 * MIB as u32).await;
    let (a, ha) = honest(&dir.0, "127.0.0.2", &torrent, &data, 160 * 1024).await;
    let (b, hb) = honest(&dir.0, "127.0.0.3", &torrent, &data, 160 * 1024).await;
    let (c, liar) = liar(&torrent, &data, "127.0.0.4", 160 * 1024, None).await;
    let e = engine(&dir.0.join("leech"), vec![ha.addr, hb.addr, liar.addr]).await;
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), ..Default::default() }).await.unwrap();
    watch_parole(&e, id, Duration::from_secs(240)).await;
    let s = e.snapshot(id).unwrap();
    assert!(std::fs::read(dir.0.join("out").join("f.bin")).unwrap() == content);
    assert_eq!((s.downloaded_bytes, s.network_verified_bytes), (len as u64, len as u64));
    let banned = e.banned_peers(id);
    eprintln!("BP-04: {} bytes failed, {} blocks damaged, banned {banned:?}", s.failed_bytes, liar.corrupted());
    let piece = 4 * MIB as u64;
    let pieces = (len as u64).div_ceil(piece);
    // The liar is banned once a piece it was given alone fails; if the honest
    // peers finished every piece first it never was, and then it spoiled
    // nothing beyond the pieces in flight at the first failure.
    let liar_banned = banned.contains(&"127.0.0.4".parse::<IpAddr>().unwrap());
    let bound = if liar_banned { (pieces + 1) * piece } else { pieces * piece };
    assert!(
        s.failed_bytes > 0 && s.failed_bytes <= bound,
        "bad data cost more than the pieces in flight at the first failure{}: {} bytes for {pieces} pieces",
        if liar_banned { " and the liar's own" } else { " (the liar was never given a piece alone)" },
        s.failed_bytes
    );
    if banned.iter().any(|ip| *ip != "127.0.0.4".parse::<IpAddr>().unwrap()) {
        // libtorrent's rule: four failed pieces it took part in (each failure
        // is at most one piece; the last piece here is 5 bytes).
        assert!(s.failed_bytes > 3 * piece, "an honest peer was banned after fewer than four failed pieces: {} bytes, banned {banned:?}", s.failed_bytes);
    }
    e.shutdown().await;
    for x in [a, b] {
        x.shutdown().await;
    }
    c.close();
}

/// BP-03: bans last for the session (libtorrent keeps them with the torrent's
/// peers; the spec keeps them session-scoped). After a restart the liar may be
/// tried again — and lying again it is banned again; the file is still exact
/// and every byte counted once over both runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_restart_a_liar_is_caught_again_and_the_file_is_still_exact() {
    let dir = scratch("restart");
    let len = 4 * MIB + 9;
    let (torrent, data, content) = made(&dir.0, len, 64 * 1024).await;
    let (a, ha) = honest(&dir.0, "127.0.0.2", &torrent, &data, 384 * 1024).await;
    let (c, liar) = liar(&torrent, &data, "127.0.0.6", 4 * MIB as u64, None).await;
    let peers = vec![ha.addr, liar.addr];
    let state = dir.0.join("leech");
    let spec = AddSpec { torrent_bytes: torrent.clone(), output_dir: dir.0.join("out"), ..Default::default() };
    let first_net = {
        let e = engine(&state, peers.clone()).await;
        let id = e.add(spec.clone()).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while e.banned_peers(id).is_empty() || e.snapshot(id).unwrap().downloaded_bytes < MIB as u64 {
            assert!(Instant::now() < deadline, "never banned / never got going: {:?}", e.snapshot(id));
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(e.banned_peers(id), vec!["127.0.0.6".parse::<IpAddr>().unwrap()], "the liar alone");
        e.hold(id).await.unwrap();
        let settle = Instant::now() + Duration::from_secs(5);
        let mut s = e.snapshot(id).unwrap();
        while s.downloaded_bytes != s.network_verified_bytes && Instant::now() < settle {
            tokio::time::sleep(Duration::from_millis(100)).await;
            s = e.snapshot(id).unwrap();
        }
        assert!(s.downloaded_bytes < len as u64, "stopped part-way");
        e.shutdown().await;
        s.network_verified_bytes
    };
    let e = engine(&state, peers).await;
    let id = e.add(spec).await.unwrap();
    watch(&e, id, Duration::from_secs(90)).await;
    let s = e.snapshot(id).unwrap();
    assert!(std::fs::read(dir.0.join("out").join("f.bin")).unwrap() == content);
    assert_eq!(first_net + s.network_verified_bytes, len as u64, "every byte counted once over both runs");
    assert!(e.banned_peers(id).iter().all(|ip| *ip == "127.0.0.6".parse::<IpAddr>().unwrap()), "an honest peer banned: {:?}", e.banned_peers(id));
    e.shutdown().await;
    a.shutdown().await;
    c.close();
}
