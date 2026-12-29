// SPDX-License-Identifier: AGPL-3.0-only
//! Peer connection encryption (Torrent program S11 row 6): Allow, Prefer,
//! Require, through libtorrent's message stream encryption.
//!
//! The population is mixed on purpose: a libtorrent peer (VoltGet's own
//! engine), which can encrypt, and the test seeder, which cannot (it speaks
//! the plain protocol only). What is asked is checked against what happens on
//! the wire: which peers get connected at all, and whether their connections
//! are encrypted.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_testserver::{TestProxy, TestProxyKind};
use voltget_torrent::engine::{AddSpec, Encryption, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentPhase};
use voltget_torrent::testing::{seed_with, write_v1_with, SeedOptions, Seeder};

const MIB: usize = 1024 * 1024;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-enc-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(53).wrapping_add(seed)).collect()
}

async fn engine(state: &Path, peers: Vec<SocketAddr>, encryption: Encryption, socks5: Option<String>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: peers,
        local_test_swarm: true,
        encryption,
        socks5_proxy: socks5,
        ..Default::default()
    })
    .await
    .unwrap()
}

/// One torrent, its file on disk, and both kinds of seed for it.
struct Swarm {
    torrent: Bytes,
    content: Vec<u8>,
    /// VoltGet's engine (libtorrent): can encrypt. Capped so a download takes a while.
    lt_seed: TorrentEngine,
    lt_addr: SocketAddr,
    /// The test seeder: the plain protocol only.
    plain: Seeder,
}

async fn swarm(dir: &Path, private: bool, lt_encryption: Encryption) -> Swarm {
    let content = body(if private { 2 } else { 1 }, 3 * MIB + 17);
    let root = dir.join("seed");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("e.bin"), &content).unwrap();
    let torrent = write_v1_with("e.bin", &[(vec!["e.bin".to_string()], content.as_slice())], true, &[], private);
    let lt_seed = engine(&dir.join("lt-seed-state"), Vec::new(), lt_encryption, None).await;
    let id = lt_seed
        .add(AddSpec { torrent_bytes: torrent.clone(), output_dir: root.clone(), upload_limit_bps: Some(768 * 1024), ..Default::default() })
        .await
        .unwrap();
    until_phase(&lt_seed, id, TorrentPhase::Complete).await;
    let lt_addr = SocketAddr::from(([127, 0, 0, 1], lt_seed.listen_addr().unwrap().port()));
    let plain = seed_with(torrent.clone(), &root, SeedOptions { port: 0, upload_bps: Some(768 * 1024) }).await.unwrap();
    Swarm { torrent, content, lt_seed, lt_addr, plain }
}

async fn until_phase(engine: &TorrentEngine, id: TorrentHandleId, phase: TorrentPhase) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while engine.snapshot(id).map(|s| s.phase) != Some(phase) {
        assert!(Instant::now() < deadline, "never {phase:?}: {:?}", engine.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// What a leecher's connections looked like while it downloaded.
#[derive(Debug, Default)]
struct Seen {
    plain_peer_connected: bool,
    lt_peer_connected: bool,
    unencrypted: Vec<String>,
    lt_encrypted: bool,
}

async fn download(leecher: &TorrentEngine, s: &Swarm, out: &Path, multi_wan: Option<Vec<std::net::IpAddr>>) -> Seen {
    let id = leecher.add(AddSpec { torrent_bytes: s.torrent.clone(), output_dir: out.to_path_buf(), multi_wan, ..Default::default() }).await.unwrap();
    let mut seen = Seen::default();
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        for p in leecher.peers(id).await {
            let port = p.address.rsplit(':').next().and_then(|x| x.parse::<u16>().ok());
            if port == Some(s.plain.addr.port()) {
                seen.plain_peer_connected = true;
            }
            if port == Some(s.lt_addr.port()) {
                seen.lt_peer_connected = true;
                seen.lt_encrypted |= p.encrypted;
            }
            if !p.encrypted && !seen.unencrypted.contains(&p.address) {
                seen.unencrypted.push(p.address.clone());
            }
        }
        if leecher.snapshot(id).is_some_and(|x| x.phase == TorrentPhase::Complete) {
            break;
        }
        assert!(Instant::now() < deadline, "never complete: {:?} {seen:?}", leecher.snapshot(id));
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let snap = leecher.snapshot(id).unwrap();
    assert!(std::fs::read(out.join("e.bin")).unwrap() == s.content, "exact");
    assert_eq!(snap.network_verified_bytes, s.content.len() as u64, "counted once");
    seen
}

/// EN-01: Require connects only to a peer that encrypts — the plain peer is
/// never connected, every connection is encrypted — and still finishes; the
/// same with a private torrent. The control: under Allow, the plain peer
/// alone brings the whole torrent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn require_connects_only_to_peers_that_encrypt() {
    for private in [false, true] {
        let dir = scratch("require");
        let s = swarm(&dir.0, private, Encryption::Allow).await;
        let leecher = engine(&dir.0.join("leech"), vec![s.plain.addr, s.lt_addr], Encryption::Require, None).await;
        let seen = download(&leecher, &s, &dir.0.join("out"), None).await;
        assert!(!seen.plain_peer_connected, "private={private}: a peer that cannot encrypt was connected under Require: {seen:?}");
        assert!(seen.lt_peer_connected && seen.unencrypted.is_empty(), "private={private}: every connection encrypted: {seen:?}");
        leecher.shutdown().await;

        let control = engine(&dir.0.join("control"), vec![s.plain.addr], Encryption::Allow, None).await;
        let seen = download(&control, &s, &dir.0.join("out-control"), None).await;
        assert!(seen.plain_peer_connected, "private={private}: under Allow the plain peer is reached: {seen:?}");
        control.shutdown().await;
        s.lt_seed.shutdown().await;
    }
}

/// EN-02: Prefer still reaches a peer that cannot encrypt (it alone brings
/// the torrent), and when a peer offers both it chooses the encrypted stream
/// (RC4) — where Allow takes the plain stream behind an encrypted handshake.
/// In stream encryption the side receiving the connection chooses, so it is
/// judged on a VoltGet seed receiving a peer that insists on an encrypted
/// handshake and offers both streams (libtorrent: forced, both, no preference).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prefer_reaches_plain_peers_and_chooses_the_encrypted_stream() {
    use voltget_torrent_lt::{LtAdd, LtConfig, LtSession, Setting};
    let dir = scratch("prefer");
    let s = swarm(&dir.0, false, Encryption::Allow).await;
    let leecher = engine(&dir.0.join("leech"), vec![s.plain.addr], Encryption::Prefer, None).await;
    let seen = download(&leecher, &s, &dir.0.join("out"), None).await;
    assert!(seen.plain_peer_connected, "a plain peer is still reached: {seen:?}");
    leecher.shutdown().await;

    for (policy, stream) in [(Encryption::Prefer, true), (Encryption::Allow, false)] {
        // A VoltGet seed under `policy`, capped so the peer stays a while.
        let seed = engine(&dir.0.join(format!("seed-{policy:?}")), Vec::new(), policy, None).await;
        let sid = seed
            .add(AddSpec { torrent_bytes: s.torrent.clone(), output_dir: dir.0.join("seed"), upload_limit_bps: Some(256 * 1024), ..Default::default() })
            .await
            .unwrap();
        until_phase(&seed, sid, TorrentPhase::Complete).await;
        let at = SocketAddr::from(([127, 0, 0, 1], seed.listen_addr().unwrap().port()));
        let either = LtSession::start(&LtConfig {
            listen: vec![SocketAddr::from(([127, 0, 0, 1], 0))],
            outgoing: vec![std::net::IpAddr::from([127, 0, 0, 1])],
            multiple_connections_per_ip: true,
            extra: vec![Setting::Int("out_enc_policy", 0), Setting::Int("in_enc_policy", 0), Setting::Int("allowed_enc_level", 3), Setting::Bool("prefer_rc4", false)],
            ..Default::default()
        })
        .unwrap();
        let out = dir.0.join(format!("either-{policy:?}"));
        std::fs::create_dir_all(&out).unwrap();
        let lid = either.add(LtAdd { torrent: Some(&s.torrent), save_path: Some(&out), peers: vec![at], ..Default::default() }).unwrap();
        let mut seen: Option<(bool, bool)> = None;
        let deadline = Instant::now() + Duration::from_secs(60);
        while seen.is_none() {
            assert!(Instant::now() < deadline, "{policy:?}: the peer never connected: {:?}", either.status(lid));
            seen = seed.peers(sid).await.into_iter().next().map(|p| (p.encrypted, p.stream_encrypted));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(seen, Some((true, stream)), "{policy:?}: (encrypted, stream encrypted) as the seed chose");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !either.status(lid).is_some_and(|st| st.seeding) {
            assert!(Instant::now() < deadline, "{policy:?}: the peer never finished");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(std::fs::read(out.join("e.bin")).unwrap() == s.content);
        either.close();
        seed.shutdown().await;
    }
    s.lt_seed.shutdown().await;
}

/// EN-03: incoming too: a seed under Require never serves a peer that will
/// not encrypt, and serves one that will, over an encrypted connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn under_require_a_seed_serves_only_peers_that_encrypt() {
    use voltget_torrent_lt::{LtAdd, LtConfig, LtSession, Setting};
    let dir = scratch("incoming");
    let s = swarm(&dir.0, false, Encryption::Require).await;
    // A peer that refuses encryption both ways (libtorrent's pe_disabled = 2).
    let plain = LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from(([127, 0, 0, 1], 0))],
        outgoing: vec![std::net::IpAddr::from([127, 0, 0, 1])],
        multiple_connections_per_ip: true,
        extra: vec![Setting::Int("out_enc_policy", 2), Setting::Int("in_enc_policy", 2)],
        ..Default::default()
    })
    .unwrap();
    let plain_out = dir.0.join("plain-out");
    std::fs::create_dir_all(&plain_out).unwrap();
    let pid = plain.add(LtAdd { torrent: Some(&s.torrent), save_path: Some(&plain_out), peers: vec![s.lt_addr], ..Default::default() }).unwrap();
    // A peer that encrypts: served.
    let leecher = engine(&dir.0.join("leech"), vec![s.lt_addr], Encryption::Allow, None).await;
    let lid = leecher.add(AddSpec { torrent_bytes: s.torrent.clone(), output_dir: dir.0.join("out"), ..Default::default() }).await.unwrap();
    until_phase(&leecher, lid, TorrentPhase::Complete).await;
    assert!(std::fs::read(dir.0.join("out").join("e.bin")).unwrap() == s.content);
    let st = plain.status(pid).unwrap();
    assert_eq!((st.total_wanted_done, st.peers), (0, 0), "a peer refusing encryption was served by a seed under Require: {st:?}");
    plain.close();
    leecher.shutdown().await;
    s.lt_seed.shutdown().await;
}

/// EN-04: through the SOCKS5 proxy, Require still holds: the connection goes
/// through the proxy and is encrypted; the plain peer is never connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_the_proxy_require_still_holds() {
    let dir = scratch("proxy");
    let s = swarm(&dir.0, false, Encryption::Allow).await;
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let leecher = engine(&dir.0.join("leech"), vec![s.plain.addr, s.lt_addr], Encryption::Require, Some(format!("socks5://127.0.0.1:{}", proxy.port()))).await;
    let seen = download(&leecher, &s, &dir.0.join("out"), None).await;
    assert!(!seen.plain_peer_connected && seen.unencrypted.is_empty(), "{seen:?}");
    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(targets.contains(&s.lt_addr.to_string()), "the peer was reached through the proxy: {targets:?}");
    leecher.shutdown().await;
    s.lt_seed.shutdown().await;
}

/// EN-05: a Multi-WAN torrent's session applies the same choice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_multi_wan_session_applies_the_same_choice() {
    let dir = scratch("mw");
    let s = swarm(&dir.0, false, Encryption::Allow).await;
    let leecher = engine(&dir.0.join("leech"), vec![s.plain.addr, s.lt_addr], Encryption::Require, None).await;
    let adapters: Vec<std::net::IpAddr> = vec!["127.0.0.2".parse().unwrap(), "127.0.0.3".parse().unwrap()];
    let seen = download(&leecher, &s, &dir.0.join("out"), Some(adapters)).await;
    assert!(!seen.plain_peer_connected && seen.lt_peer_connected && seen.unencrypted.is_empty(), "{seen:?}");
    leecher.shutdown().await;
    s.lt_seed.shutdown().await;
}
