// SPDX-License-Identifier: AGPL-3.0-only
//! librqbit → libtorrent: torrents downloaded by the old engine carry on in
//! the new one (Torrent program S7, MG-*).
//!
//! The old engine *was* a librqbit session writing into the exact folder the
//! Core chose, with its own fast-resume store beside the Core's state. Each
//! case here makes that state for real — librqbit downloads part of a torrent
//! the way VoltGet 0.x did, and is stopped — and then hands the same folder to
//! the libtorrent engine, which never reads librqbit's store.
//!
//! What must hold:
//! * the new engine finds every piece the old one wrote (it checks the files:
//!   librqbit's resume format is not libtorrent's, and is never trusted);
//! * the peer (behind a counting relay) sends only what is missing, plus at
//!   most the pieces the old engine had not finished;
//! * the files are where they were — no new folder, nothing renamed; a file
//!   the user did not choose stays as the old engine left it;
//! * the end result is the torrent, byte for byte.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use librqbit::{AddTorrent, AddTorrentOptions, ListenerOptions, Session, SessionOptions};
use voltget_testserver::TcpRelay;
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::testing::{make_torrent, make_single_file_torrent, seed, TEST_PIECE};
use voltget_torrent::TorrentInfo;

const MIB: u64 = 1024 * 1024;

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(41).wrapping_add(seed)).collect()
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("voltget-migrate-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

/// What VoltGet 0.x left on disk: librqbit, set up as the old engine set it
/// up (its JSON fast-resume store under `state/torrent/session`, the exact
/// output folder, the chosen files), stopped once `stop_at` bytes of the
/// chosen files are verified.
async fn old_engine_partial(torrent: &bytes::Bytes, state: &Path, out: &Path, only: Option<Vec<usize>>, peer: SocketAddr, stop_at: u64) -> u64 {
    voltget_core::net::tls::install_crypto_provider();
    let store = state.join("torrent");
    std::fs::create_dir_all(&store).unwrap();
    let session = Session::new_with_opts(
        store.clone(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            persistence: Some(librqbit::SessionPersistenceConfig::Json { folder: Some(store.join("session")) }),
            fastresume: true,
            listen: Some(ListenerOptions { listen_addr: (Ipv4Addr::LOCALHOST, 0).into(), ..Default::default() }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let resp = session
        .add_torrent(
            AddTorrent::from_bytes(torrent.clone()),
            Some(AddTorrentOptions {
                only_files: only,
                overwrite: true,
                output_folder: Some(out.to_string_lossy().into_owned()),
                initial_peers: Some(vec![peer]),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    let librqbit::AddTorrentResponse::Added(_, handle) = resp else { panic!("not added") };
    let deadline = Instant::now() + Duration::from_secs(120);
    let reached = loop {
        let s = handle.stats();
        if s.progress_bytes >= stop_at || s.finished {
            break s.progress_bytes;
        }
        assert!(Instant::now() < deadline, "the old engine never got to {stop_at}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let _ = session.pause(&handle).await;
    session.stop().await;
    reached
}

/// The chosen files' bytes that lie in pieces valid on disk now, hashed here
/// against the torrent itself: the truth the old engine left, whatever it
/// claimed (librqbit can stop with verified pieces not yet written).
fn valid_on_disk(torrent: &[u8], out: &Path, info: &TorrentInfo, only: Option<&[usize]>) -> u64 {
    use voltget_torrent::bencode::{decode, Limits};
    let top = decode(torrent, Limits::default()).unwrap();
    let inf = top.get("info").unwrap();
    let hashes = inf.get("pieces").unwrap().bytes().unwrap();
    let plen = info.piece_length as usize;
    let mut data = Vec::new();
    let mut spans = Vec::new();
    for (i, f) in info.files.iter().enumerate() {
        let start = data.len();
        let p = f.path.iter().fold(out.to_path_buf(), |p, c| p.join(c));
        let mut bytes = if f.pad { Vec::new() } else { std::fs::read(&p).unwrap_or_default() };
        bytes.resize(f.length as usize, 0);
        data.extend_from_slice(&bytes);
        let wanted = !f.pad && only.is_none_or(|o| o.contains(&i));
        spans.push((start, data.len(), wanted));
    }
    let mut valid = 0u64;
    for (k, chunk) in data.chunks(plen).enumerate() {
        let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, chunk);
        if digest.as_ref() != &hashes[k * 20..k * 20 + 20] {
            continue;
        }
        let (a, b) = (k * plen, k * plen + chunk.len());
        for (s0, s1, wanted) in &spans {
            if *wanted {
                valid += (b.min(*s1)).saturating_sub(a.max(*s0)) as u64;
            }
        }
    }
    valid
}

async fn new_engine(state: &Path, peer: SocketAddr) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        // The new engine's own folder: state/torrent/lt (the old store stays beside it, unread).
        state_dir: state.join("torrent"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: vec![peer],
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap()
}

/// Every file and folder under `root`, relative, except libtorrent's part
/// file (`.<hash>.parts`: pieces that straddle a file the user did not choose).
fn tree(root: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeSet<String>) {
        for e in std::fs::read_dir(at).unwrap().flatten() {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if rel.ends_with(".parts") {
                continue;
            }
            out.insert(rel);
            if p.is_dir() {
                walk(root, &p, out);
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, root, &mut out);
    out
}

struct Case<'a> {
    tag: &'a str,
    files: Vec<(&'a str, Vec<u8>)>,
    single: bool,
    only: Option<Vec<usize>>,
    /// Stop the old engine at this share of the chosen files.
    at_percent: u64,
    /// Damage this many verified pieces on disk before the new engine starts.
    corrupt: usize,
}

async fn migrate(case: Case<'_>) {
    let dir = scratch(case.tag);
    let made = if case.single {
        make_single_file_torrent(&dir.0.join("seed"), case.files[0].0, &case.files[0].1).await.unwrap()
    } else {
        make_torrent(&dir.0.join("seed"), case.tag, &case.files).await.unwrap()
    };
    let info = TorrentInfo::from_bytes(&made.bytes).unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let wanted: u64 = info.files.iter().enumerate().filter(|(i, _)| case.only.as_ref().is_none_or(|o| o.contains(i))).map(|(_, f)| f.length).sum();
    let (state, out) = (dir.0.join("state"), dir.0.join("out"));
    std::fs::create_dir_all(&out).unwrap();

    // 1. The old engine, part-way (straight from the seeder: not counted).
    let had = old_engine_partial(&made.bytes, &state, &out, case.only.clone(), seeder.addr, wanted * case.at_percent / 100).await;
    let before = tree(&out);
    // What the old engine left that is really there (after any damage below).
    let unchosen_before: Vec<(String, Vec<u8>)> = info
        .files
        .iter()
        .enumerate()
        .filter(|(i, _)| case.only.as_ref().is_some_and(|o| !o.contains(i)))
        .map(|(_, f)| {
            let p = f.path.iter().fold(out.clone(), |p, c| p.join(c));
            (f.display_path(), std::fs::read(&p).unwrap_or_default())
        })
        .collect();
    let mut damaged = 0u64;
    if case.corrupt > 0 {
        // Flip a byte in the first pieces of the first chosen file.
        let (idx, f) = info.files.iter().enumerate().find(|(i, _)| case.only.as_ref().is_none_or(|o| o.contains(i))).unwrap();
        let _ = idx;
        let p = f.path.iter().fold(out.clone(), |p, c| p.join(c));
        let mut bytes = std::fs::read(&p).unwrap();
        for k in 0..case.corrupt {
            let at = k * TEST_PIECE + 100;
            if at < bytes.len() {
                bytes[at] ^= 0xff;
                damaged += TEST_PIECE as u64;
            }
        }
        std::fs::write(&p, bytes).unwrap();
    }

    let valid = valid_on_disk(&made.bytes, &out, &info, case.only.as_deref());

    // 2. The new engine, through a counting relay.
    let relay = TcpRelay::start(seeder.addr).await.unwrap();
    let engine = new_engine(&state, relay.addr).await;
    let id = engine
        .add(AddSpec {
            torrent_bytes: made.bytes.clone(),
            output_dir: out.clone(),
            only_files: case.only.clone(),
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
    let deadline = Instant::now() + Duration::from_secs(120);
    let done = loop {
        let s = engine.snapshot(id).unwrap();
        if s.phase == TorrentPhase::Complete {
            break s;
        }
        assert!(Instant::now() < deadline, "{}: never completed after the takeover: {s:?}", case.tag);
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    engine.shutdown().await;

    // 3. What it took, and what is there.
    let sent: u64 = relay.connections().iter().map(|c| c.bytes_back).sum();
    let missing = wanted.saturating_sub(valid);
    // Pieces shared with a file not chosen are fetched whole (the rest of
    // them goes to libtorrent's part file); nothing else may be fetched again.
    // The relay counts the wire, not payload: handshakes, bitfields and each
    // 16 KiB block's 13-byte header are protocol, not data fetched again.
    let protocol = 4096 + missing / 1000;
    let slack = protocol + if case.only.is_some() { 4 * TEST_PIECE as u64 } else { 0 };
    let _ = damaged; // damaged pieces are not valid on disk: they are in `missing`
    eprintln!("MIGRATE {}: old engine claimed {had}, {valid} of {wanted} valid on disk; new engine fetched {sent} (missing {missing}, slack {slack})", case.tag);
    assert!(sent <= missing + slack, "{}: {sent} bytes fetched for {missing} missing: verified data was fetched again", case.tag);
    assert_eq!(done.downloaded_bytes, wanted, "{}: the chosen files are whole", case.tag);
    for (i, f) in info.files.iter().enumerate() {
        let p = f.path.iter().fold(out.clone(), |p, c| p.join(c));
        let chosen = case.only.as_ref().is_none_or(|o| o.contains(&i));
        if chosen {
            let expect = &case.files.iter().find(|(n, _)| *n == f.display_path() || case.single).unwrap().1;
            assert!(std::fs::read(&p).unwrap() == *expect, "{}: {} is not the torrent's", case.tag, f.display_path());
        }
    }
    let after = tree(&out);
    assert_eq!(after, before.union(&after).cloned().collect::<BTreeSet<_>>(), "{}: something the old engine left was removed", case.tag);
    let added: Vec<_> = after.difference(&before).collect();
    assert!(added.is_empty(), "{}: the new engine created {added:?} where the old one had nothing", case.tag);
    for (name, was) in unchosen_before {
        let p = info.files.iter().find(|f| f.display_path() == name).unwrap().path.iter().fold(out.clone(), |p, c| p.join(c));
        // A file not chosen holds nothing but its own true content, and of
        // that at most the pieces it shares with chosen files (at its edges),
        // zeros elsewhere — as with the old engine's placeholders. Nothing
        // foreign is ever written into it, and nothing it had is lost.
        let now = std::fs::read(&p).unwrap_or_default();
        let real = &case.files.iter().find(|(n, _)| *n == name).unwrap().1;
        let plen = info.piece_length as usize;
        assert!(now.len() >= was.len() && now[..was.len()] == was[..], "{}: {name}, not chosen, lost bytes it had", case.tag);
        for (i, b) in now.iter().enumerate() {
            if *b != 0 {
                assert_eq!(*b, real[i], "{}: {name}, not chosen, holds a byte that is not its own at {i}", case.tag);
                assert!(i < plen || i + plen >= real.len(), "{}: {name}, not chosen, holds data away from its edges at {i}", case.tag);
            }
        }
    }
    assert!(state.join("torrent").join("session").exists(), "the old store is left alone, unread");
}

/// MG-01: one file, half done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_half_done_single_file_carries_on_where_it_was() {
    migrate(Case { tag: "single", files: vec![("film.mkv", body(1, (6 * MIB + 777) as usize))], single: true, only: None, at_percent: 50, corrupt: 0 }).await;
}

/// MG-02: a folder of files in folders, most of it done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_folder_torrent_keeps_its_layout() {
    migrate(Case {
        tag: "nested",
        files: vec![
            ("a.bin", body(2, 900_001)),
            ("disc 1/b.bin", body(3, 1_300_002)),
            ("disc 1/extras/c.bin", body(4, 700_003)),
            ("disc 2/d.bin", body(5, 1_100_004)),
        ],
        single: false,
        only: None,
        at_percent: 70,
        corrupt: 0,
    })
    .await;
}

/// MG-03: two of five files not chosen (the old engine made them as empty
/// placeholders of their full size): they stay as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_not_chosen_stay_as_the_old_engine_left_them() {
    migrate(Case {
        tag: "unchosen",
        files: vec![("1.bin", body(6, 500_001)), ("2.bin", body(7, 600_002)), ("3.bin", body(8, 700_003)), ("4.bin", body(9, 400_004)), ("5.bin", body(10, 300_005))],
        single: false,
        only: Some(vec![0, 2, 4]),
        at_percent: 60,
        corrupt: 0,
    })
    .await;
}

/// MG-14: a piece the old engine had verified is damaged on disk before the
/// takeover: that piece, and nothing else, is fetched again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_piece_is_found_and_only_it_is_fetched_again() {
    migrate(Case { tag: "damaged", files: vec![("d.bin", body(11, (4 * MIB + 5) as usize))], single: false, only: None, at_percent: 80, corrupt: 3 }).await;
}

/// MG-06: finished by the old engine: nothing is fetched at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_torrent_is_found_whole() {
    migrate(Case { tag: "finished", files: vec![("f.bin", body(12, (3 * MIB + 9) as usize))], single: false, only: None, at_percent: 100, corrupt: 0 }).await;
}

/// MG-12: many small files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_small_files_carry_on() {
    let files: Vec<(String, Vec<u8>)> = (0..400).map(|i| (format!("f/{:03}/{i}.txt", i % 20), body(i as u8, 2_000 + (i * 37) % 9_000))).collect();
    let files: Vec<(&str, Vec<u8>)> = files.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    migrate(Case { tag: "many", files, single: false, only: None, at_percent: 50, corrupt: 0 }).await;
}
