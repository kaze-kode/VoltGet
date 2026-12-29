// SPDX-License-Identifier: AGPL-3.0-only
//! The engine against a real swarm — one this test runs itself.
//!
//! A seeder and VoltGet's engine, both on loopback, with trackers, the DHT
//! and local discovery switched off and the peer given directly. Nothing here
//! touches the Internet, so these tests are as deterministic as a transfer
//! can be: the bytes that come back are compared against the bytes that went
//! in, and a torrent that does not finish fails rather than hangs.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions, create_torrent,
    spawn_utils::BlockingSpawner,
};
use voltget_torrent::engine::{AddSpec, ResolvedTorrent, TorrentEngine, TorrentEngineConfig, TorrentPhase, TorrentSnapshot};
use voltget_torrent::{MagnetLink, TorrentInfo};

/// A directory this test owns; it goes when the test ends, passed or failed.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        for _ in 0..20 {
            let _ = std::fs::remove_dir_all(&self.0);
            std::thread::sleep(Duration::from_millis(25));
            if !self.0.exists() {
                return;
            }
        }
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "voltget-swarm-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

/// Content that is different in every file and every piece, so a wrong byte
/// cannot pass for a right one.
fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

/// Build a torrent over `files` written under a new folder, and return its
/// bytes with the folder they live in.
async fn make_torrent(root: &Path, name: &str, files: &[(&str, Vec<u8>)]) -> (Bytes, PathBuf) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for (path, content) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }
    let t = create_torrent(
        &dir,
        CreateTorrentOptions { piece_length: Some(32 * 1024), ..Default::default() },
        &BlockingSpawner::new(1),
    )
    .await
    .unwrap();
    (t.as_bytes().unwrap(), dir)
}

/// A peer that already has everything, listening on loopback.
async fn seeder(torrent: Bytes, data_dir: &Path) -> (std::sync::Arc<Session>, SocketAddr) {
    seeder_capped(torrent, data_dir, None).await
}

/// [`seeder`], sending at most `upload_bps`, so a transfer takes long enough
/// to watch the order pieces arrive in.
async fn seeder_capped(torrent: Bytes, data_dir: &Path, upload_bps: Option<u32>) -> (std::sync::Arc<Session>, SocketAddr) {
    let session = Session::new_with_opts(
        data_dir.to_path_buf(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            persistence: None,
            listen: Some(ListenerOptions {
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                ..Default::default()
            }),
            ratelimits: librqbit::limits::LimitsConfig {
                upload_bps: upload_bps.and_then(std::num::NonZeroU32::new),
                download_bps: None,
            },
            ..Default::default()
        },
    )
    .await
    .unwrap();
    session
        .add_torrent(
            AddTorrent::TorrentFileBytes(torrent),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: Some(data_dir.to_string_lossy().into_owned()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    // It has to hash what it has before it can serve any of it.
    for _ in 0..300 {
        let done = session.with_torrents(|it| it.into_iter().next().map(|(_, h)| h.stats().finished));
        if done == Some(true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let addr = session.listen_addr().unwrap();
    (session, addr)
}

/// An engine that can only reach the peer it is given.
async fn engine(peer: SocketAddr, state: &Path) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: vec![peer],
        metadata_timeout: Duration::from_secs(30),
        ..Default::default()
    })
    .await
    .unwrap()
}

/// Poll until `want` holds, or fail saying what the engine last reported.
async fn until(
    engine: &TorrentEngine,
    id: usize,
    what: &str,
    want: impl Fn(&TorrentSnapshot) -> bool,
) -> TorrentSnapshot {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut last = None;
    while std::time::Instant::now() < deadline {
        if let Some(s) = engine.snapshot(id) {
            if want(&s) {
                return s;
            }
            last = Some(s);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never {what}; last reading was {last:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_arrives_whole_and_verified_from_a_peer() {
    let dir = scratch("whole");
    let content = body(1, 200_000);
    let (torrent, seed_dir) = make_torrent(&dir.0, "show", &[("a.bin", content.clone()), ("b.bin", body(2, 90_000))]).await;
    let (_seeder, peer) = seeder(torrent.clone(), &seed_dir).await;

    let out = dir.0.join("out");
    let engine = engine(peer, &dir.0.join("state")).await;
    let id = engine
        .add(AddSpec {
            torrent_bytes: torrent,
            output_dir: out.clone(),
            only_files: None,
            paused: false,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: Vec::new(),
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();

    let done = until(&engine, id, "finished", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!(done.downloaded_bytes, done.selected_bytes);
    assert_eq!(std::fs::read(out.join("a.bin")).unwrap(), content, "the bytes are the ones that were seeded");
    assert_eq!(std::fs::read(out.join("b.bin")).unwrap().len(), 90_000);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_chosen_files_are_downloaded() {
    let dir = scratch("select");
    let wanted = body(3, 300_000);
    let (torrent, seed_dir) = make_torrent(
        &dir.0,
        "pack",
        &[("skip-me.bin", body(4, 300_000)), ("wanted.bin", wanted.clone()), ("also-skip.bin", body(5, 300_000))],
    )
    .await;
    let (_seeder, peer) = seeder(torrent.clone(), &seed_dir).await;

    let out = dir.0.join("out");
    let engine = engine(peer, &dir.0.join("state")).await;
    // The engine keeps the torrent's own file order; "wanted.bin" is second.
    let info = TorrentInfo::from_bytes(&torrent).unwrap();
    let wanted_index = info.files.iter().position(|f| f.display_path() == "wanted.bin").unwrap();
    let id = engine
        .add(AddSpec {
            torrent_bytes: torrent,
            output_dir: out.clone(),
            only_files: Some(vec![wanted_index]),
            paused: false,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: Vec::new(),
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();

    let done = until(&engine, id, "finished", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!(std::fs::read(out.join("wanted.bin")).unwrap(), wanted);
    // What was not asked for is not fetched. A piece that straddles two files
    // brings a little of the neighbour with it, which is the format, not a
    // bug: the test allows one piece and no more.
    let piece = info.piece_length;
    for (i, f) in info.files.iter().enumerate() {
        if i == wanted_index {
            continue;
        }
        assert!(
            done.file_progress[i] <= piece,
            "{} was downloaded although it was not selected ({} of {} bytes)",
            f.display_path(),
            done.file_progress[i],
            f.length
        );
    }
    assert!(done.selected_bytes < info.total_bytes, "the total follows the selection");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_link_finds_its_details_in_the_swarm() {
    let dir = scratch("magnet");
    let (torrent, seed_dir) = make_torrent(&dir.0, "meta", &[("one.bin", body(6, 50_000))]).await;
    let (_seeder, peer) = seeder(torrent.clone(), &seed_dir).await;
    let expected = TorrentInfo::from_bytes(&torrent).unwrap();

    let engine = engine(peer, &dir.0.join("state")).await;
    let magnet = MagnetLink::parse(&format!("magnet:?xt=urn:btih:{}", expected.info_hash)).unwrap();
    let ResolvedTorrent { info, torrent_bytes } = engine.resolve(&magnet, || false).await.unwrap();

    assert_eq!(info.info_hash, expected.info_hash);
    assert_eq!(info.name, expected.name);
    assert_eq!(info.files, expected.files);
    assert_eq!(info.total_bytes, expected.total_bytes);
    // And the bytes come back, so the swarm is never asked a second time.
    assert_eq!(TorrentInfo::from_bytes(&torrent_bytes).unwrap(), info);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_pauses_where_it_is_and_carries_on_from_there() {
    let dir = scratch("pause");
    let content = body(7, 400_000);
    let (torrent, seed_dir) = make_torrent(&dir.0, "pausable", &[("big.bin", content.clone())]).await;
    let (_seeder, peer) = seeder(torrent.clone(), &seed_dir).await;

    let out = dir.0.join("out");
    let engine = engine(peer, &dir.0.join("state")).await;
    let id = engine
        .add(AddSpec {
            torrent_bytes: torrent,
            output_dir: out.clone(),
            only_files: None,
            paused: true,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: Vec::new(),
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();

    // Added paused: it is in the engine, and nothing is transferring.
    let paused = until(&engine, id, "paused", |s| s.phase == TorrentPhase::Paused).await;
    assert_eq!(paused.download_bps, 0);

    engine.resume(id).await.unwrap();
    let done = until(&engine, id, "finished", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!(done.downloaded_bytes, done.selected_bytes);
    assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), content);

    // Pausing a finished torrent stops it seeding without losing the files.
    engine.pause(id).await.unwrap();
    until(&engine, id, "paused again", |s| s.phase == TorrentPhase::Paused).await;
    assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), content);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_torrent_keeps_the_files_unless_the_user_asked_otherwise() {
    let dir = scratch("remove");
    let (torrent, seed_dir) = make_torrent(&dir.0, "keepme", &[("file.bin", body(8, 60_000))]).await;
    let (_seeder, peer) = seeder(torrent.clone(), &seed_dir).await;

    let out = dir.0.join("out");
    let engine = engine(peer, &dir.0.join("state")).await;
    let spec = AddSpec {
        torrent_bytes: torrent,
        output_dir: out.clone(),
        only_files: None,
        paused: false,
        download_limit_bps: None,
        upload_limit_bps: None,
        trackers: Vec::new(),
        multi_wan: None,
        uploaded_before: 0,
        replace_trackers: false,
        options: Default::default(),
        renamed: Vec::new(),
        writes: Default::default(),
    };
    let id = engine.add(spec.clone()).await.unwrap();
    until(&engine, id, "finished", |s| s.phase == TorrentPhase::Complete).await;

    engine.remove(id, false).await.unwrap();
    assert!(engine.snapshot(id).is_none(), "the engine has let go of it");
    assert!(out.join("file.bin").is_file(), "removing the job never removes the data");

    // The same torrent can be added again — and finds its data already there.
    let id2 = engine.add(spec).await.unwrap();
    let done = until(&engine, id2, "finished again", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!(done.downloaded_bytes, done.selected_bytes);

    engine.remove(id2, true).await.unwrap();
    assert!(!out.join("file.bin").exists(), "and it goes when the user asks for it to go");
    engine.shutdown().await;
}

/// Fast resume: a torrent held and then VoltGet restarted is added again
/// and is complete at once with no peer to ask — what it verified was kept,
/// and nothing is fetched from the network again. "Forget" drops what was
/// kept: the next add verifies the files from nothing (and still finds them
/// whole, without a peer).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_torrent_comes_back_after_a_restart_with_what_it_verified() {
    let dir = scratch("resume");
    let content = body(7, 300_000);
    let (torrent, seed_dir) = make_torrent(&dir.0, "kept", &[("kept.bin", content.clone())]).await;
    let (seeder, peer) = seeder(torrent.clone(), &seed_dir).await;
    let out = dir.0.join("out");
    let state = dir.0.join("state");
    let spec = || AddSpec {
        torrent_bytes: torrent.clone(),
        output_dir: out.clone(),
        only_files: None,
        paused: false,
        download_limit_bps: None,
        upload_limit_bps: None,
        trackers: Vec::new(),
        multi_wan: None,
        uploaded_before: 0,
        replace_trackers: false,
        options: Default::default(),
        renamed: Vec::new(),
        writes: Default::default(),
    };

    let info_hash = TorrentInfo::from_bytes(&torrent).unwrap().info_hash;
    {
        let engine = engine(peer, &state).await;
        let id = engine.add(spec()).await.unwrap();
        until(&engine, id, "finished", |s| s.phase == TorrentPhase::Complete).await;
        engine.hold(id).await.unwrap();
        until(&engine, id, "held", |s| s.phase == TorrentPhase::Paused).await;
        engine.shutdown().await;
    }
    let resume = state.join("lt").join(format!("{}.resume", info_hash.to_hex()));
    assert!(resume.exists(), "what it verified is kept beside the Core's state");
    // No peer from here on: whatever completes, completes from disk.
    seeder.stop().await;

    let engine = engine(peer, &state).await;
    assert!(engine.held().is_empty(), "the Core decides what is added again, not the engine");
    let id = engine.add(spec()).await.unwrap();
    let s = until(&engine, id, "complete again", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!(s.downloaded_bytes, content.len() as u64);
    assert_eq!(s.network_verified_bytes, 0, "nothing was fetched again");

    // Forgotten: gone from the engine, its resume data too; the files stay.
    engine.forget(info_hash).await.unwrap();
    assert!(engine.held().is_empty());
    assert!(!resume.exists(), "forget drops what was kept");
    assert_eq!(std::fs::read(out.join("kept.bin")).unwrap(), content);
    // Added again: checked from the files, whole, still without a peer.
    let id = engine.add(spec()).await.unwrap();
    let s = until(&engine, id, "checked from nothing", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!((s.downloaded_bytes, s.network_verified_bytes), (content.len() as u64, 0));
    engine.shutdown().await;
}

/// Through a SOCKS5 proxy: the torrent arrives, every peer connection went
/// through the proxy, and nothing listens for incoming peers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_a_socks5_proxy_every_peer_connection_goes_through_it() {
    use voltget_testserver::{TestProxy, TestProxyKind};
    let dir = scratch("proxied");
    let content = body(9, 200_000);
    let (torrent, seed_dir) = make_torrent(&dir.0, "proxied", &[("p.bin", content.clone())]).await;
    let (_seeder, peer) = seeder(torrent.clone(), &seed_dir).await;
    let proxy = TestProxy::start(TestProxyKind::Socks5, Some(("alice", "s3cret"))).await.unwrap();

    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: true,
        local_discovery: true,
        disable_trackers: true,
        initial_peers: vec![peer],
        socks5_proxy: Some(format!("socks5://alice:s3cret@127.0.0.1:{}", proxy.port())),
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(engine.proxied());
    assert!(engine.listen_addr().is_none(), "no incoming peers around the proxy");

    let out = dir.0.join("out");
    let id = engine
        .add(AddSpec {
            torrent_bytes: torrent,
            output_dir: out.clone(),
            only_files: None,
            paused: false,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: vec!["udp://tracker.example:80".into(), "https://tracker.example/announce".into()],
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();
    until(&engine, id, "finished through the proxy", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!(std::fs::read(out.join("p.bin")).unwrap(), content);
    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(targets.iter().any(|t| t.ends_with(&format!(":{}", peer.port()))), "the peer was reached through the proxy: {targets:?}");
    assert_eq!(proxy.stats.auth_failures.load(std::sync::atomic::Ordering::Relaxed), 0);
    engine.shutdown().await;
}

/// A filler file first in the torrent and a film last, from a seeder slow
/// enough to watch: (torrent, filler, film, filler index, film index).
async fn filler_then_film(dir: &Path) -> (Bytes, PathBuf, Vec<u8>, usize, usize) {
    let filler = body(10, 6 * 1024 * 1024 + 12_345);
    let film = body(11, 3 * 1024 * 1024 + 777);
    let (torrent, seed_dir) = make_torrent(dir, "show", &[("a-filler.bin", filler), ("z-film.mkv", film.clone())]).await;
    let info = TorrentInfo::from_bytes(&torrent).unwrap();
    let index = |name: &str| info.files.iter().position(|f| f.display_path() == name).unwrap();
    let (a, z) = (index("a-filler.bin"), index("z-film.mkv"));
    (torrent, seed_dir, film, a, z)
}

/// Copy a file's start through the engine: (bytes copied, the copy, how long it took).
async fn copy(engine: &TorrentEngine, id: usize, file: usize, to: PathBuf) -> (u64, Vec<u8>, Duration) {
    let started = std::time::Instant::now();
    let n = engine.copy_file_start(id, file, &to, 512 * 1024 * 1024).await.unwrap();
    (n, std::fs::read(&to).unwrap(), started.elapsed())
}

/// The start of a file, for a preview: nothing is copied that has not
/// arrived and been verified, and asking for a file's start fetches it
/// before the rest of the torrent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_files_start_comes_first_when_wanted_and_only_verified_bytes_are_copied() {
    const MIB: u64 = 1024 * 1024;
    let dir = scratch("start");
    let (torrent, seed_dir, film, filler_i, film_i) = filler_then_film(&dir.0).await;
    let info = TorrentInfo::from_bytes(&torrent).unwrap();
    let filler_len = info.files[filler_i].length;
    // 2 MiB/s: the filler alone takes about three seconds.
    let (_seeder, peer) = seeder_capped(torrent.clone(), &seed_dir, Some(2 * MIB as u32)).await;
    let spec = |out: PathBuf, paused: bool| AddSpec {
        torrent_bytes: torrent.clone(),
        output_dir: out,
        only_files: None,
        paused,
        download_limit_bps: None,
        upload_limit_bps: None,
        trackers: Vec::new(),
        multi_wan: None,
        uploaded_before: 0,
        replace_trackers: false,
        options: Default::default(),
        renamed: Vec::new(),
        writes: Default::default(),
    };
    let copies = dir.0.join("copies");
    std::fs::create_dir_all(&copies).unwrap();
    let mut next = 0;
    let mut to = || {
        next += 1;
        copies.join(format!("{next}.mkv"))
    };

    // Unasked, libtorrent picks rarest-first (here: in no useful order for a
    // film), so a contiguous start arrives only late; there is no in-order
    // baseline to compare with, as there was under librqbit. What matters
    // is the asked case below.
    // Asked: the film's start comes first.
    let engine = engine(peer, &dir.0.join("state-wanted")).await;
    let id = engine.add(spec(dir.0.join("wanted"), true)).await.unwrap();
    until(&engine, id, "paused", |s| s.phase == TorrentPhase::Paused).await;
    let (n, bytes, took) = copy(&engine, id, film_i, to()).await;
    assert_eq!((n, bytes.len()), (0, 0), "nothing has arrived, so nothing is copied");
    assert!(took < Duration::from_secs(2), "a copy takes what is there and does not wait for the swarm ({took:?})");

    engine.want_file_start(id, film_i, 32 * MIB).await.unwrap();
    engine.resume(id).await.unwrap();
    // The contract a preview needs: an unbroken, verified start of at least
    // 1 MiB, early. Read through the engine, as the preview reads it.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let (n, bytes, filler_done) = loop {
        let s = engine.snapshot(id).unwrap();
        let (n, bytes, _) = copy(&engine, id, film_i, to()).await;
        if n >= MIB {
            break (n, bytes, s.file_progress[filler_i]);
        }
        assert!(std::time::Instant::now() < deadline, "the film's start never arrived unbroken ({n} bytes)");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(filler_done * 2 < filler_len, "asked, the film's start came with the filler {}% done", filler_done * 100 / filler_len);
    assert_eq!(bytes.len() as u64, n);
    assert!(bytes == film[..bytes.len()], "the copy is the film's own start, byte for byte");

    // And the rest still arrives, whole.
    until(&engine, id, "finished", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!(std::fs::read(dir.0.join("wanted").join("z-film.mkv")).unwrap(), film);
    let (n, bytes, _) = copy(&engine, id, film_i, to()).await;
    assert_eq!((n, bytes == film), (film.len() as u64, true), "once complete, the whole file can be copied");
    engine.remove(id, false).await.unwrap();
    engine.shutdown().await;
}

/// A leecher that reaches `peer` and nothing else; done once it has it all.
async fn leech_from(torrent: Bytes, peer: SocketAddr, out: &Path) -> bool {
    let session = Session::new_with_opts(
        out.to_path_buf(),
        SessionOptions { dht: None, disable_trackers: true, disable_local_service_discovery: true, persistence: None, listen: None, ..Default::default() },
    )
    .await
    .unwrap();
    session
        .add_torrent(
            AddTorrent::TorrentFileBytes(torrent),
            Some(AddTorrentOptions { output_folder: Some(out.to_string_lossy().into_owned()), initial_peers: Some(vec![peer]), ..Default::default() }),
        )
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        if session.with_torrents(|it| it.into_iter().next().map(|(_, h)| h.stats().finished)) == Some(true) {
            session.stop().await;
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    session.stop().await;
    false
}

/// Peers reach the engine over IPv6 as well as IPv4: one dual-stack socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peers_connect_in_over_ipv6_and_ipv4_alike() {
    let dir = scratch("ipv6");
    let content = body(12, 400_000);
    let (torrent, seed_dir) = make_torrent(&dir.0, "both", &[("both.bin", content.clone())]).await;
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let port = engine.listen_addr().expect("listening").port();
    // The engine seeds what is already there.
    let id = engine
        .add(AddSpec {
            torrent_bytes: torrent.clone(),
            output_dir: seed_dir,
            only_files: None,
            paused: false,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: Vec::new(),
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();
    until(&engine, id, "checked and complete", |s| s.phase == TorrentPhase::Complete).await;

    let v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port));
    assert!(leech_from(torrent.clone(), v6, &dir.0.join("over-v6")).await, "a peer on ::1 never got the torrent");
    assert_eq!(std::fs::read(dir.0.join("over-v6").join("both.bin")).unwrap(), content);
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    assert!(leech_from(torrent, v4, &dir.0.join("over-v4")).await, "a peer on 127.0.0.1 never got the torrent");
    assert_eq!(std::fs::read(dir.0.join("over-v4").join("both.bin")).unwrap(), content);
    engine.shutdown().await;
}


// ── trackers and a SOCKS5 proxy (O3-11) ───────────────────────────────────
//
// Three stand-in trackers on this computer: a UDP socket, a TCP listener
// named by host (`localhost`) and one named by address (`127.0.0.1`). None
// answers usefully: what is checked is who is contacted, and how.

struct Trackers {
    udp: tokio::net::UdpSocket,
    named: (u16, Arc<std::sync::atomic::AtomicU64>),
    addressed: (u16, Arc<std::sync::atomic::AtomicU64>),
}

async fn tcp_tracker() -> (u16, Arc<std::sync::atomic::AtomicU64>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let count = accepted.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            drop(s);
        }
    });
    (port, accepted)
}

impl Trackers {
    async fn start() -> Self {
        Self { udp: tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap(), named: tcp_tracker().await, addressed: tcp_tracker().await }
    }
    fn udp_url(&self) -> String {
        format!("udp://127.0.0.1:{}/announce", self.udp.local_addr().unwrap().port())
    }
    fn named_url(&self) -> String {
        format!("http://localhost:{}/announce", self.named.0)
    }
    fn addressed_url(&self) -> String {
        format!("http://127.0.0.1:{}/announce", self.addressed.0)
    }
    fn magnet(&self, urls: &[String]) -> MagnetLink {
        let tr: String = urls.iter().map(|u| format!("&tr={}", u.replace(':', "%3A").replace('/', "%2F"))).collect();
        MagnetLink::parse(&format!("magnet:?xt=urn:btih:{}{tr}", "c0ffee".repeat(6) + "c0ff")).unwrap()
    }
    /// Whether a datagram reached the UDP tracker within `wait`.
    async fn udp_heard(&self, wait: Duration) -> bool {
        let mut buf = [0u8; 1500];
        matches!(tokio::time::timeout(wait, self.udp.recv_from(&mut buf)).await, Ok(Ok(_)))
    }
}

fn count(a: &std::sync::atomic::AtomicU64) -> u64 {
    a.load(std::sync::atomic::Ordering::Relaxed)
}

async fn magnet_engine(dir: &Path, socks5: Option<String>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: false,
        metadata_timeout: Duration::from_secs(4),
        socks5_proxy: socks5,
        ..Default::default()
    })
    .await
    .unwrap()
}

/// Without a proxy nothing changes: every tracker of every kind is asked,
/// host names looked up as always.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_proxy_every_tracker_is_asked_as_before() {
    let dir = scratch("trackers-direct");
    let t = Trackers::start().await;
    let engine = magnet_engine(&dir.0, None).await;
    let magnet = t.magnet(&[t.udp_url(), t.named_url(), t.addressed_url()]);
    let (resolved, heard) = tokio::join!(engine.resolve(&magnet, || false), t.udp_heard(Duration::from_secs(5)));
    assert!(resolved.is_err(), "nothing answers this magnet");
    assert!(heard, "the UDP tracker was asked");
    assert!(count(&t.named.1) >= 1, "the tracker named by host was asked");
    assert!(count(&t.addressed.1) >= 1, "the tracker named by address was asked");
    engine.shutdown().await;
}

/// Through SOCKS5: no UDP tracker is contacted, and nothing is looked up on
/// this computer. A tracker named by host is asked through the proxy, by
/// name: its name exists only in the proxy (no resolver here knows it), so
/// reaching it at all proves the name was handed over, not resolved. A
/// tracker named by address is asked through the proxy too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_socks5_no_tracker_is_reached_or_looked_up_outside_the_proxy() {
    use voltget_testserver::{TestProxy, TestProxyKind};
    let dir = scratch("trackers-proxied");
    let t = Trackers::start().await;
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let only_in_proxy = format!("px-{}.invalid", std::process::id());
    proxy.stats.names.lock().unwrap().insert(only_in_proxy.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, t.named.0)));
    let engine = magnet_engine(&dir.0, Some(format!("socks5://127.0.0.1:{}", proxy.port()))).await;
    let named = format!("http://{only_in_proxy}:{}/announce", t.named.0);
    let magnet = t.magnet(&[t.udp_url(), named, t.addressed_url()]);
    let (resolved, heard) = tokio::join!(engine.resolve(&magnet, || false), t.udp_heard(Duration::from_secs(5)));
    assert!(resolved.is_err(), "nothing answers this magnet");
    assert!(!heard, "a datagram reached the UDP tracker around the proxy");
    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(
        targets.iter().any(|x| *x == format!("{only_in_proxy}:{}", t.named.0)),
        "the host-named tracker went to the proxy by name: {targets:?}"
    );
    assert!(!targets.iter().any(|x| *x == format!("127.0.0.1:{}", t.named.0)), "a local lookup turned the name into an address: {targets:?}");
    assert!(count(&t.named.1) >= 1, "the host-named tracker was reached (only the proxy could)");
    assert!(targets.iter().any(|x| x == &format!("127.0.0.1:{}", t.addressed.0)), "the address went through the proxy: {targets:?}");
    assert!(count(&t.addressed.1) >= 1);
    // libtorrent asks its proxy for a UDP relay (refused here); that request
    // goes to the proxy and carries nothing. `privacy.rs` grants the relay and
    // counts what is sent through it: nothing.
    engine.shutdown().await;
}

/// Through SOCKS5, with nothing left that stays inside the proxy, a magnet
/// and a torrent are refused at once and say why: no silent wait, no
/// fallback to what would leak. Bytes the proxy check cannot read are
/// refused too, never added as given.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn through_socks5_with_no_safe_way_to_find_peers_it_fails_closed() {
    use voltget_testserver::{TestProxy, TestProxyKind};
    use voltget_torrent::TorrentError;
    let dir = scratch("trackers-closed");
    let t = Trackers::start().await;
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let engine = magnet_engine(&dir.0, Some(format!("socks5://127.0.0.1:{}", proxy.port()))).await;

    let started = Instant::now();
    let r = engine.resolve(&t.magnet(&[t.udp_url()]), || false).await;
    assert!(matches!(r, Err(TorrentError::NoSafeDiscovery(_))), "{:?}", r.err());
    assert!(started.elapsed() < Duration::from_secs(1), "refused at once, not after the metadata timeout");
    assert!(r.unwrap_err().to_string().contains("proxy"));

    let content = body(11, 50_000);
    let (torrent, _seed) = make_torrent(&dir.0, "closed", &[("c.bin", content)]).await;
    let spec = |bytes: Bytes| AddSpec {
        torrent_bytes: bytes,
        output_dir: dir.0.join("out"),
        only_files: None,
        paused: false,
        download_limit_bps: None,
        upload_limit_bps: None,
        trackers: vec![t.udp_url()],
        multi_wan: None,
        uploaded_before: 0,
        replace_trackers: false,
        options: Default::default(),
        renamed: Vec::new(),
        writes: Default::default(),
    };
    assert!(matches!(engine.add(spec(torrent)).await, Err(TorrentError::NoSafeDiscovery(_))));
    assert!(matches!(engine.add(spec(Bytes::from_static(b"le"))).await, Err(TorrentError::InvalidTorrentFile(_))), "not added as given");

    assert!(!t.udp_heard(Duration::from_millis(500)).await);
    assert_eq!(count(&t.named.1), 0);
    assert!(proxy.stats.targets.lock().unwrap().is_empty(), "nothing was tried");
    engine.shutdown().await;
}

/// How many times `targets` asked a proxy for `port` on loopback.
fn asked_for(targets: &[String], port: u16) -> usize {
    targets.iter().filter(|t| **t == format!("127.0.0.1:{port}")).count()
}

/// One outage of the SOCKS5 proxy in the middle of a download.
async fn proxy_dies_once(round: u64) -> Result<String, String> {
    use voltget_testserver::{TcpRelay, TestProxy, TestProxyKind};
    let dir = scratch(&format!("proxy-dies-{round}"));
    let content = body(21, 2 * 1024 * 1024 + 777);
    let (torrent, seed_dir) = make_torrent(&dir.0, "dies", &[("d.bin", content.clone())]).await;
    let (_seeder, peer) = seeder_capped(torrent.clone(), &seed_dir, Some(256 * 1024)).await;
    // The peer as VoltGet knows it: every connection to it is seen here.
    let relay = TcpRelay::start(peer).await.unwrap();
    let tracker = tcp_tracker().await;
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let at = proxy.addr;
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: false,
        initial_peers: vec![relay.addr],
        socks5_proxy: Some(format!("socks5://{at}")),
        ..Default::default()
    })
    .await
    .unwrap();
    let out = dir.0.join("out");
    let id = engine
        .add(AddSpec {
            torrent_bytes: torrent,
            output_dir: out.clone(),
            only_files: None,
            paused: false,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: vec![format!("http://127.0.0.1:{}/announce", tracker.0)],
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();
    until(&engine, id, "under way", |s| s.downloaded_bytes >= 256 * 1024).await;

    let mut targets = proxy.stats.targets.lock().unwrap().clone();
    drop(proxy);
    let (relayed, trackered) = (relay.connections().len(), count(&tracker.1));
    tokio::time::sleep(Duration::from_secs(10)).await;
    let during = engine.snapshot(id).ok_or("the torrent is gone")?;
    let direct_peer = relay.connections().len() - relayed;
    let direct_tracker = count(&tracker.1) - trackered;

    let proxy = TestProxy::start_at(at, TestProxyKind::Socks5, None).await.map_err(|e| format!("restart on {at}: {e}"))?;
    let back = Instant::now();
    let mut done = None;
    while back.elapsed() < Duration::from_secs(90) {
        if engine.snapshot(id).is_some_and(|s| s.phase == TorrentPhase::Complete) {
            done = Some(back.elapsed());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let exact = std::fs::read(out.join("d.bin")).is_ok_and(|b| b == content);
    targets.extend(proxy.stats.targets.lock().unwrap().iter().cloned());
    // Everything that reached the peer or the tracker, the proxies carried.
    let peer_ok = relay.connections().len() <= asked_for(&targets, relay.addr.port());
    let tracker_ok = count(&tracker.1) as usize <= asked_for(&targets, tracker.0);
    engine.shutdown().await;
    let line = format!(
        "during the outage: {direct_peer} peer and {direct_tracker} tracker connections, phase {:?} at {} of {} bytes, error {:?}; \
         proxy back: finished after {done:?}, exact {exact}; all peer/tracker connections carried by a proxy: {peer_ok}/{tracker_ok}",
        during.phase,
        during.downloaded_bytes,
        during.selected_bytes,
        during.error
    );
    let ok = direct_peer == 0
        && direct_tracker == 0
        && during.phase != TorrentPhase::Complete
        && peer_ok
        && tracker_ok
        && (done.is_none() || exact);
    if ok { Ok(line) } else { Err(line) }
}

/// N-TOR-01: the SOCKS5 proxy dies mid-download. Nothing goes around it —
/// no peer and no tracker is reached directly — and the torrent cannot
/// finish without it; started again on its port, the proxy carries the rest
/// (how soon is reported). `VOLTGET_TORRENT_ROUNDS` rounds (5).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-TOR-01 loop: VOLTGET_TORRENT_ROUNDS"]
async fn when_the_socks5_proxy_dies_nothing_goes_around_it() {
    let rounds: u64 = std::env::var("VOLTGET_TORRENT_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(5);
    let mut failed = 0;
    for n in 1..=rounds {
        let r = proxy_dies_once(n).await;
        failed += r.is_err() as u32;
        println!("round {n}/{rounds} {}: {}", if r.is_ok() { "PASS" } else { "FAIL" }, r.unwrap_or_else(|e| e));
    }
    assert_eq!(failed, 0, "{failed} of {rounds} rounds failed");
}

/// TD-04: while the Core rules Windows' route out, the standard session's
/// own traffic is quiet: the listener peers know closes (nothing answers on
/// its port), and nothing else of its own goes out. Let go again, it
/// listens on the very same port.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quieted_session_closes_its_listener_and_gets_its_port_back() {
    let dir = scratch("quiet");
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let port = engine.listen_addr().expect("listening").port();
    // Whether anything answers on that port (a peer would connect there).
    let answers = || std::net::TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), Duration::from_millis(500)).is_ok();
    assert!(answers(), "the engine listens on {port}");
    engine.set_standard_traffic(false);
    assert!(engine.standard_traffic_quiet());
    let deadline = Instant::now() + Duration::from_secs(10);
    while answers() {
        assert!(Instant::now() < deadline, "the engine still answers on {port}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Asked twice, nothing changes.
    engine.set_standard_traffic(false);
    engine.set_standard_traffic(true);
    assert!(!engine.standard_traffic_quiet());
    let deadline = Instant::now() + Duration::from_secs(10);
    while engine.listen_addr().map(|a| a.port()) != Some(port) || !answers() {
        assert!(Instant::now() < deadline, "never listened on {port} again: {:?}", engine.listen_addr());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    engine.shutdown().await;
}

/// TD-07: a torrent that hit a file error (its file could not be written)
/// tries again when it is started again, from what is really on disk, and
/// completes once the file can be written. The error is not sticky, and
/// nothing a failed write lost is counted as had.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_error_clears_when_the_torrent_is_resumed() {
    let dir = scratch("fileerror");
    let content = body(17, 150_000);
    let (torrent, seed_dir) = make_torrent(&dir.0, "locked", &[("a.bin", content.clone())]).await;
    let (_seeder, peer) = seeder(torrent.clone(), &seed_dir).await;
    let out = dir.0.join("out");
    std::fs::create_dir_all(&out).unwrap();
    // The file is there and read-only: nothing can be written into it.
    let locked = out.join("a.bin");
    std::fs::write(&locked, vec![0u8; content.len()]).unwrap();
    let mut perms = std::fs::metadata(&locked).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&locked, perms.clone()).unwrap();

    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: vec![peer],
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let spec = AddSpec {
        torrent_bytes: torrent,
        output_dir: out.clone(),
        only_files: None,
        paused: false,
        download_limit_bps: None,
        upload_limit_bps: None,
        trackers: Vec::new(),
        multi_wan: None,
        uploaded_before: 0,
        replace_trackers: false,
        options: Default::default(),
        renamed: Vec::new(),
        writes: Default::default(),
    };
    let id = engine.add(spec.clone()).await.unwrap();
    until(&engine, id, "stopped by the file error", |s| s.phase == TorrentPhase::Error).await;

    // The user fixes it and resumes: it carries on and completes.
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&locked, perms).unwrap();
    // Started again the way the Core does (its retry adds it again).
    let id = engine.add(spec).await.unwrap();
    let done = until(&engine, id, "complete after the error was fixed", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!(done.downloaded_bytes, content.len() as u64);
    assert!(std::fs::read(&locked).unwrap() == content);
    engine.shutdown().await;
}

/// TD-15: a hybrid torrent is one torrent whichever identity it is asked for
/// by — its v1 hash or its v2 one (a job made from a v2-only magnet). The
/// Core's start-up reconcile finds the engine's torrents this way, so a job
/// never loses its torrent to an identity it did not happen to store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hybrid_torrent_is_found_by_either_of_its_identities() {
    let dir = scratch("hybrid");
    let src = dir.0.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.bin"), body(23, 100_000)).unwrap();
    let progress = voltget_torrent_lt::CreateProgress::default();
    let spec = voltget_torrent_lt::CreateSpec {
        root: src.join("a.bin"),
        piece_size: 32 * 1024,
        v1_only: false,
        v2_only: false,
        private: false,
        trackers: Vec::new(),
        web_seeds: Vec::new(),
        comment: None,
        creator: None,
    };
    let bytes = voltget_torrent_lt::create_torrent(&spec, &progress).unwrap();
    let info = TorrentInfo::from_bytes(&bytes).unwrap();
    let v2 = info.info_hash_v2.expect("hybrid: it has a v2 identity");
    let engine = TorrentEngine::start(TorrentEngineConfig { state_dir: dir.0.join("state"), dht: false, local_discovery: false, disable_trackers: true, ..Default::default() })
        .await
        .unwrap();
    let id = engine
        .add(AddSpec {
            torrent_bytes: Bytes::from(bytes),
            output_dir: dir.0.join("out"),
            only_files: None,
            paused: true,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: Vec::new(),
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();
    assert_eq!(engine.find(info.info_hash), Some(id), "by its canonical identity");
    assert_eq!(engine.find(voltget_torrent::InfoHash::V2(v2)), Some(id), "by its v2 identity");
    if let Some(v1) = info.hashes().v1 {
        assert_eq!(engine.find(voltget_torrent::InfoHash::V1(v1)), Some(id), "by its v1 identity");
    }
    engine.shutdown().await;
}

/// File priorities, live (S10): of two files, the one set High arrives
/// before the one left Normal; a Skip file is not fetched at all (beyond
/// the pieces it shares with chosen files).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_high_priority_file_arrives_before_a_normal_one() {
    let dir = scratch("priority");
    // Priority orders what is asked for, not strictly what arrives: a few
    // seconds' worth of requests are in flight at once. So the normal file
    // is large against the high one, and must still be mostly missing when
    // the high one is whole (without priorities it is near done by then).
    // Not whole pieces: the files share boundary pieces, as real ones do (and
    // the test creator writes one hash too many for piece-aligned content).
    let (normal, high, skip) = (body(31, 4 * 1024 * 1024 + 1000), body(32, 640 * 1024 + 2000), body(33, 640 * 1024 + 3000));
    let (torrent, seed_dir) = make_torrent(&dir.0, "prio", &[("a-normal.bin", normal.clone()), ("b-high.bin", high.clone()), ("c-skip.bin", skip)]).await;
    // Slow enough that the order shows.
    let (_seeder, peer) = seeder_capped(torrent.clone(), &seed_dir, Some(400 * 1024)).await;
    // The helper lists the folder in the file system's own order (by name on
    // NTFS, any order elsewhere): each file is found by its name.
    let listed: Vec<String> = TorrentInfo::from_bytes(&torrent).unwrap().files.iter().map(|f| f.path.join("/")).collect();
    let at = |name: &str| listed.iter().position(|p| p.ends_with(name)).unwrap_or_else(|| panic!("no {name} in {listed:?}"));
    let (normal_at, high_at, skip_at) = (at("a-normal.bin"), at("b-high.bin"), at("c-skip.bin"));
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: vec![peer],
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let out = dir.0.join("out");
    let id = engine
        .add(AddSpec {
            torrent_bytes: torrent,
            output_dir: out.clone(),
            only_files: None,
            paused: true,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: Vec::new(),
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();
    // Normal, High, Skip — set before it starts, as the Core does after add.
    let mut levels = [0; 3];
    (levels[normal_at], levels[high_at], levels[skip_at]) = (4, 6, 0);
    engine.set_file_levels(id, &levels).await.unwrap();
    engine.resume(id).await.unwrap();
    let s = until(&engine, id, "the high file whole", |s| s.file_progress.get(high_at).copied() == Some(high.len() as u64)).await;
    let normal_then = s.file_progress[normal_at];
    assert!(normal_then <= normal.len() as u64 / 2, "the normal file was at {normal_then} of {} when the high one finished", normal.len());
    let s = until(&engine, id, "complete", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!(s.selected_bytes, (normal.len() + high.len()) as u64, "Skip is not chosen");
    assert!(std::fs::read(out.join("a-normal.bin")).unwrap() == normal);
    assert!(std::fs::read(out.join("b-high.bin")).unwrap() == high);
    // The skipped file holds at most the one piece it shares with the high file.
    let skipped = std::fs::read(out.join("c-skip.bin")).unwrap_or_default();
    assert!(skipped.iter().filter(|b| **b != 0).count() <= 32 * 1024, "a skipped file is not downloaded");
    engine.shutdown().await;
}

/// A shutdown in the middle of a download is clean and quick: every
/// session is let go and closed, so the next start trusts what was saved.
/// (Found by timing: a list of the sessions kept for the final flush held
/// them past the close, which waited 5 s and then called the stop unclean.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shutdown_mid_download_is_clean_and_quick() {
    let dir = scratch("cleanstop");
    let content = body(41, 3 * 1024 * 1024 + 4321);
    let (torrent, seed_dir) = make_torrent(&dir.0, "stop", &[("stop.bin", content.clone())]).await;
    let (_seeder, peer) = seeder_capped(torrent.clone(), &seed_dir, Some(400 * 1024)).await;
    let state = dir.0.join("state");
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.clone(),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: vec![peer],
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let id = engine
        .add(AddSpec {
            torrent_bytes: torrent,
            output_dir: dir.0.join("out"),
            only_files: None,
            paused: false,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: Vec::new(),
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();
    until(&engine, id, "part-way", |s| s.downloaded_bytes > 256 * 1024).await;
    let t = Instant::now();
    engine.shutdown().await;
    assert!(t.elapsed() < Duration::from_secs(3), "shutdown took {:?}", t.elapsed());
    assert!(!state.join("lt").join("SESSION.lock").exists(), "the stop was not clean");
}

/// With Multi-WAN, a torrent with no source of its own (no tracker, web seed
/// or peer) is refused at once and says why: that session uses no DHT, so it
/// used to wait out the whole metadata timeout and then say no peer answered.
/// One with a tracker is not refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_multi_wan_a_torrent_with_no_tracker_is_refused_at_once() {
    use std::net::IpAddr;
    use voltget_torrent::TorrentError;
    let dir = scratch("mwnodisc");
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        metadata_timeout: Duration::from_secs(2),
        ..Default::default()
    })
    .await
    .unwrap();
    let adapters = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let hash = "c0ffee".repeat(6) + "c0ff";
    let bare = MagnetLink::parse(&format!("magnet:?xt=urn:btih:{hash}")).unwrap();
    let t = Instant::now();
    let r = engine.resolve_with(&bare, Some(&adapters), || false).await;
    assert!(matches!(r, Err(TorrentError::NoMultiWanDiscovery(_))), "{:?}", r.err());
    assert!(t.elapsed() < Duration::from_secs(2), "refused at once, not after the timeout: {:?}", t.elapsed());
    // With a tracker it is asked for (and times out here: nothing answers).
    let tracked = MagnetLink::parse(&format!("magnet:?xt=urn:btih:{hash}&tr=http%3A%2F%2F127.0.0.1%3A9%2Fannounce")).unwrap();
    let r = engine.resolve_with(&tracked, Some(&adapters), || false).await;
    assert!(!matches!(r, Err(TorrentError::NoMultiWanDiscovery(_))), "a tracker is a source");
    // A torrent file naming no tracker, added afresh for Multi-WAN: refused too.
    let (torrent, _seed_dir) = make_torrent(&dir.0, "bare", &[("bare.bin", body(63, 70_000))]).await;
    let added = engine
        .add(AddSpec {
            torrent_bytes: torrent,
            output_dir: dir.0.join("out"),
            only_files: None,
            paused: false,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: Vec::new(),
            multi_wan: Some(adapters.to_vec()),
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await;
    assert!(matches!(added, Err(TorrentError::NoMultiWanDiscovery(_))), "{:?}", added.err());
    engine.shutdown().await;
}

/// Piece modes (S10): one torrent, one slow seed, 128 pieces of 32 KiB.
async fn piece_mode_run(tag: &str, mode: voltget_torrent::engine::PieceMode, done: impl Fn(&[bool]) -> bool) -> Vec<bool> {
    let dir = scratch(tag);
    let content = body(81, 4 * 1024 * 1024 + 1000);
    let (torrent, seed_dir) = make_torrent(&dir.0, tag, &[("film.mkv", content)]).await;
    let (_seeder, peer) = seeder_capped(torrent.clone(), &seed_dir, Some(300 * 1024)).await;
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: vec![peer],
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let id = engine
        .add(AddSpec {
            torrent_bytes: torrent,
            output_dir: dir.0.join("out"),
            only_files: None,
            paused: true,
            download_limit_bps: None,
            upload_limit_bps: None,
            trackers: Vec::new(),
            multi_wan: None,
            uploaded_before: 0,
            replace_trackers: false,
            options: Default::default(),
            renamed: Vec::new(),
            writes: Default::default(),
        })
        .await
        .unwrap();
    engine.set_piece_mode(id, mode).unwrap();
    engine.resume(id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let have = engine.verified_pieces(id).await;
        if !have.is_empty() && done(&have) {
            engine.shutdown().await;
            return have;
        }
        assert!(Instant::now() < deadline, "{tag}: only {} pieces verified", have.iter().filter(|h| **h).count());
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// Sequential: what has arrived is, nearly all of it, one run from the start
/// (rarest first with one seed picks pieces in no order at all).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_order_pieces_arrive_from_the_start() {
    let have = piece_mode_run("seq", voltget_torrent::engine::PieceMode::Sequential, |h| h.iter().filter(|x| **x).count() >= 50).await;
    let verified = have.iter().filter(|h| **h).count();
    let run = have.iter().take_while(|h| **h).count();
    assert!(run * 100 >= verified * 85, "{run} of the {verified} verified pieces form the run from the start");
}

/// First and last: a file's first and last pieces arrive early, with most of
/// the rest still to come (a player reads the header and an index kept at the
/// end). Not strictly first: the requests libtorrent already has in flight
/// when the torrent starts are served before the deadlines it is given then.
/// Rarest first with one seed completes all four ends near the very end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_and_last_pieces_arrive_first() {
    let ends = |h: &[bool]| h.len() > 4 && h[0] && h[1] && h[h.len() - 2] && h[h.len() - 1];
    let have = piece_mode_run("ends", voltget_torrent::engine::PieceMode::FirstLast, ends).await;
    let (n, verified) = (have.len(), have.iter().filter(|h| **h).count());
    assert!(n > 100, "{n} pieces");
    assert!(verified * 100 <= n * 40, "both ends came only with {verified} of {n} pieces verified");
}

/// The session's state (the DHT nodes it knows) is saved while it runs, not
/// only at a clean shutdown: a crash loses at most one interval of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_session_state_is_saved_while_it_runs() {
    let dir = scratch("state");
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        session_state_every: Duration::from_secs(1),
        ..Default::default()
    })
    .await
    .unwrap();
    let saved = dir.0.join("state").join("lt").join("session.dat");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !saved.exists() {
        assert!(Instant::now() < deadline, "never saved while running");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Left without a shutdown, as a crash would.
    drop(engine);
    assert!(!std::fs::read(&saved).unwrap().is_empty());
}
