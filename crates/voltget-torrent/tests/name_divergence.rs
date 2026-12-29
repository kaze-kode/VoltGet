// SPDX-License-Identifier: AGPL-3.0-only
//! Audit run 3, F27 (voltget-torrent:engine:multi-file-path-divergence-unchecked).
//! A torrent of several files whose names libtorrent 2.1.2 reads differently
//! from VoltGet (`sanitize_append_path_element`, `resolve_duplicate_filenames`)
//! would be written under names VoltGet never checked, showed, scanned or
//! marked as downloaded. Such a torrent is refused, twice over: by VoltGet's
//! own reader, and by the engine before its session is given the torrent
//! (every file's place on disk as libtorrent would write it must be the one
//! VoltGet names). Nothing is left on disk either way.
//!
//! The refusal tests were written to fail on b5c3e438. Generated dummy data,
//! loopback only.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentPhase};
use voltget_torrent::testing::{plain_seed, write_v1, TEST_PIECE};
use voltget_torrent::{MagnetLink, TorrentError};
use voltget_torrent_lt::{LtAdd, LtConfig, LtSession};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("vg-f27-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 9) as u8).collect()
}

/// Every file under `dir`, relative, `/`-separated (folders alone are not listed).
fn on_disk(dir: &Path) -> Vec<String> {
    fn walk(at: &Path, rel: &str, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(at) else { return };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            if e.path().is_dir() {
                walk(&e.path(), &rel, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out);
    out.sort();
    out
}

/// A long name is told by its length and ends, not printed whole.
fn brief(names: &[String]) -> Vec<String> {
    names
        .iter()
        .map(|n| if n.chars().count() > 60 { format!("{}…{} ({} characters)", n.chars().take(12).collect::<String>(), n.chars().rev().take(20).collect::<Vec<_>>().into_iter().rev().collect::<String>(), n.chars().count()) } else { n.clone() })
        .collect()
}

async fn engine(dir: &Path, peers: Vec<SocketAddr>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        local_test_swarm: true,
        initial_peers: peers,
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn until_complete(e: &TorrentEngine, id: TorrentHandleId) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "never complete: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn v1(name: &str, files: &[(Vec<String>, &[u8])]) -> Bytes {
    write_v1(name, files, false, &[])
}

fn path(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

/// The audit's example: 255 bytes. libtorrent writes its first 240
/// characters, `AAA….exe`; VoltGet read (and would show) `AAA….exeBBB…`.
fn audit_name() -> (String, String) {
    let written = format!("{}.exe", "A".repeat(236));
    (format!("{written}{}", "B".repeat(15)), written)
}

/// The whole chain, with a seed that has the files as libtorrent names them:
/// before the fix the torrent was added, downloaded, and its program written
/// under the name VoltGet never showed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_whose_file_libtorrent_would_write_under_another_name_is_refused_and_writes_nothing() {
    let dir = scratch("refuse");
    let (shown, written) = audit_name();
    let (a, b) = (body(1, 70_001), body(2, 50_003));
    let torrent = v1("pack", &[(path(&["a.bin"]), &a), (vec![shown.clone()], &b)]);
    // The seed is a plain libtorrent session: it looks for the files where
    // libtorrent's own reading puts them.
    let seed_dir = dir.0.join("seed");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack").join("a.bin"), &a).unwrap();
    std::fs::write(seed_dir.join("pack").join(&written), &b).unwrap();
    let seed = plain_seed(&torrent, &seed_dir, None).await.expect("libtorrent reads the torrent and finds its files under its own names");
    let e = engine(&dir.0, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, seed.port))]).await;
    let out = dir.0.join("out");
    let added = e.add(AddSpec { torrent_bytes: torrent, output_dir: out.clone(), ..Default::default() }).await;
    if let Ok(id) = added {
        // Not refused: let it run, to say what it wrote.
        let deadline = Instant::now() + Duration::from_secs(30);
        while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let wrote = on_disk(&out);
        let shown_there = out.join(&shown).exists();
        e.shutdown().await;
        seed.session.close();
        panic!("the torrent was added; VoltGet's name for its second file exists: {shown_there}; on disk: {:?}", brief(&wrote));
    }
    let why = added.unwrap_err().to_string();
    // Anything the engine might still have been doing would show by now.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(on_disk(&out), Vec::<String>::new(), "nothing is written for a refused torrent ({why})");
    assert!(!out.join("pack").exists() && !out.join(&written).exists());
    println!("refused: {why}");
    e.shutdown().await;
    seed.session.close();
}

/// The other shapes, at the engine: refused, nothing written. (No seed: a
/// refused torrent has nobody to ask.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_shape_libtorrent_would_rename_is_refused_at_the_engine() {
    let dir = scratch("shapes");
    let e = engine(&dir.0, Vec::new()).await;
    let (a, b) = (body(3, 40_001), body(4, 20_003));
    let (shown, _) = audit_name();
    let cases: Vec<(&str, Vec<Vec<String>>)> = vec![
        ("a name cut at 240 characters", vec![path(&["a.bin"]), vec![shown]]),
        ("a folder cut at 240 characters", vec![path(&["a.bin"]), vec!["d".repeat(250), "b.exe".to_string()]]),
        ("a dropped character (U+2060)", vec![path(&["a.bin"]), path(&["b.exe\u{2060}"])]),
        ("a dropped character (U+061C)", vec![path(&["a.bin"]), path(&["b\u{61c}.exe"])]),
        ("a replaced character (U+007F)", vec![path(&["a.bin"]), path(&["b\u{7f}.exe"])]),
        ("a replaced character (U+0085)", vec![path(&["a.bin"]), path(&["sub\u{85}", "b.exe"])]),
        ("a file and a folder of one name", vec![path(&["setup.exe"]), path(&["setup.exe", "x.bin"])]),
        ("a folder and a file of one name, in another case", vec![path(&["Setup.exe", "x.bin"]), path(&["setup.EXE"])]),
    ];
    for (n, (what, names)) in cases.into_iter().enumerate() {
        let torrent = v1("pack", &[(names[0].clone(), &a), (names[1].clone(), &b)]);
        let out = dir.0.join(format!("out{n}"));
        let added = e.add(AddSpec { torrent_bytes: torrent, output_dir: out.clone(), ..Default::default() }).await;
        assert!(added.is_err(), "{what}: added");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(on_disk(&out), Vec::<String>::new(), "{what}: something was written");
        println!("{what}: refused: {}", added.unwrap_err());
    }
    e.shutdown().await;
}

/// A magnet link: its metadata comes from the swarm and is read by VoltGet's
/// reader before anything is made of it (the search itself runs in upload
/// mode, in VoltGet's own state folder). Before the fix the metadata was
/// taken, and the download that followed wrote the program under the name
/// VoltGet never showed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_whose_metadata_libtorrent_would_write_under_other_names_is_refused_and_writes_nothing() {
    let dir = scratch("magnet");
    let (shown, written) = audit_name();
    let (a, b) = (body(21, 70_001), body(22, 50_003));
    let torrent = v1("pack", &[(path(&["a.bin"]), &a), (vec![shown.clone()], &b)]);
    let seed_dir = dir.0.join("seed");
    std::fs::create_dir_all(seed_dir.join("pack")).unwrap();
    std::fs::write(seed_dir.join("pack").join("a.bin"), &a).unwrap();
    std::fs::write(seed_dir.join("pack").join(&written), &b).unwrap();
    let seed = plain_seed(&torrent, &seed_dir, None).await.expect("libtorrent seeds it under its own names");
    // `write_v1` with no trackers: `d4:info<info>e`.
    assert!(torrent.starts_with(b"d4:info") && torrent.ends_with(b"e"));
    let info = &torrent[b"d4:info".len()..torrent.len() - 1];
    let hash: String = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, info).as_ref().iter().map(|b| format!("{b:02x}")).collect();
    let e = engine(&dir.0, vec![SocketAddr::from((Ipv4Addr::LOCALHOST, seed.port))]).await;
    let magnet = MagnetLink::parse(&format!("magnet:?xt=urn:btih:{hash}")).unwrap();
    let out = dir.0.join("out");
    match e.resolve(&magnet, || false).await {
        Ok(resolved) => {
            // Not refused: carry on as the app does, to say what it wrote.
            let added = e.add(AddSpec { torrent_bytes: resolved.torrent_bytes, output_dir: out.clone(), ..Default::default() }).await;
            if let Ok(id) = &added {
                let deadline = Instant::now() + Duration::from_secs(30);
                while e.snapshot(*id).map(|s| s.phase) != Some(TorrentPhase::Complete) && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            let wrote = on_disk(&out);
            e.shutdown().await;
            seed.session.close();
            panic!("the magnet's metadata was taken (download added: {}); on disk: {:?}", added.is_ok(), brief(&wrote));
        }
        Err(why) => {
            assert!(matches!(why, TorrentError::UnsafePath(_)), "refused for another reason: {why}");
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert_eq!(on_disk(&out), Vec::<String>::new(), "nothing is written for a refused magnet ({why})");
            // Nor did the search write any of its files where it ran.
            let searched = on_disk(&dir.0.join("state"));
            assert!(searched.iter().all(|f| !f.ends_with("a.bin") && !f.contains("AAAA")), "{:?}", brief(&searched));
            println!("refused: {why}");
        }
    }
    e.shutdown().await;
    seed.session.close();
}

// ── the engine's own check, under VoltGet's reader ─────────────────────────
//
// What follows goes straight to the libtorrent session, as `TorrentEngine`
// does after VoltGet's reader has passed a torrent, with the names VoltGet's
// reader would have named had it let the torrent through.

fn b(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(format!("{}:", s.len()).as_bytes());
    out.extend_from_slice(s);
}

/// A v1 torrent of `entries` (path, content, padding), hashes exact.
fn v1_with_padding(name: &str, entries: &[(Vec<String>, Vec<u8>, bool)]) -> Vec<u8> {
    let all: Vec<u8> = entries.iter().flat_map(|(_, c, _)| c.iter().copied()).collect();
    let mut pieces = Vec::new();
    for chunk in all.chunks(TEST_PIECE) {
        pieces.extend_from_slice(ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, chunk).as_ref());
    }
    let mut t = b"d4:infod5:filesl".to_vec();
    for (path, content, pad) in entries {
        t.push(b'd');
        if *pad {
            t.extend_from_slice(b"4:attr1:p");
        }
        t.extend_from_slice(format!("6:lengthi{}e4:pathl", content.len()).as_bytes());
        for c in path {
            b(&mut t, c.as_bytes());
        }
        t.extend_from_slice(b"ee");
    }
    t.push(b'e');
    b(&mut t, b"name");
    b(&mut t, name.as_bytes());
    t.extend_from_slice(format!("12:piece lengthi{TEST_PIECE}e").as_bytes());
    b(&mut t, b"pieces");
    b(&mut t, &pieces);
    t.extend_from_slice(b"ee");
    t
}

fn session() -> LtSession {
    LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))],
        outgoing: vec![std::net::IpAddr::from(Ipv4Addr::LOCALHOST)],
        ..Default::default()
    })
    .unwrap()
}

fn lt_add(s: &LtSession, torrent: &[u8], out: &Path, expect: &[&str], renamed: Vec<(usize, String)>) -> Result<voltget_torrent_lt::LtId, voltget_torrent_lt::LtError> {
    s.add(LtAdd {
        torrent: Some(torrent),
        save_path: Some(out),
        flatten_root: true,
        only_given_trackers: true,
        renamed,
        expect_names: expect.iter().map(|n| n.to_string()).collect(),
        ..Default::default()
    })
}

#[test]
fn the_engine_refuses_a_torrent_it_would_write_under_other_names_than_voltget_s() {
    let dir = scratch("lt-refuse");
    let s = session();
    let (shown, _) = audit_name();
    let deep = "d".repeat(250);
    let folder = format!("{deep}/a.bin");
    let (x, y) = (body(5, 40_001), body(6, 20_003));
    let f = |p: &[&str]| (path(p),x.clone(), false);
    let g = |p: &[&str]| (path(p),y.clone(), false);
    let pad = |p: &[&str], n: usize| (path(p),vec![0u8; n], true);
    // (what, torrent, VoltGet's names by index: "" for padding)
    let cases: Vec<(&str, Vec<u8>, Vec<&str>)> = vec![
        ("a name cut at 240 characters", v1_with_padding("pack", &[f(&["a.bin"]), g(&[shown.as_str()])]), vec!["a.bin", shown.as_str()]),
        ("a folder cut at 240 characters", v1_with_padding("pack", &[f(&[deep.as_str(), "a.bin"])]), vec![folder.as_str()]),
        ("a dropped character", v1_with_padding("pack", &[f(&["a.bin"]), g(&["b.exe\u{2060}"])]), vec!["a.bin", "b.exe\u{2060}"]),
        ("a replaced character", v1_with_padding("pack", &[f(&["a.bin"]), g(&["b\u{7f}.exe"])]), vec!["a.bin", "b\u{7f}.exe"]),
        ("a file and a folder of one name", v1_with_padding("pack", &[f(&["setup.exe"]), g(&["setup.exe", "x.bin"])]), vec!["setup.exe", "setup.exe/x.bin"]),
        ("a padding file, then a file of its name", v1_with_padding("pack", &[pad(&["setup.exe"], 100), f(&["setup.exe"]), g(&["b.bin"])]), vec!["", "setup.exe", "b.bin"]),
        ("a file, then a padding file of its name", v1_with_padding("pack", &[f(&["setup.exe"]), pad(&["SETUP.EXE"], 100), g(&["b.bin"])]), vec!["setup.exe", "", "b.bin"]),
        ("a padding file libtorrent reads as a file's name", v1_with_padding("pack", &[pad(&["setup\u{200b}.exe"], 100), f(&["setup.exe"])]), vec!["", "setup.exe"]),
        ("a padding file in a folder of a file's name", v1_with_padding("pack", &[f(&["a.bin"]), pad(&["a.bin", "p"], 100), g(&["b.bin"])]), vec!["a.bin", "", "b.bin"]),
        ("two padding files of one name and two sizes", v1_with_padding("pack", &[f(&["a.bin"]), pad(&["p"], 100), g(&["b.bin"]), pad(&["p"], 200)]), vec!["a.bin", "", "b.bin", ""]),
    ];
    let mut wrong = Vec::new();
    for (n, (what, torrent, expect)) in cases.into_iter().enumerate() {
        let out = dir.0.join(format!("o{n}"));
        match lt_add(&s, &torrent, &out, &expect, Vec::new()) {
            Err(e) => {
                println!("{what}: refused: {e}");
                if !e.to_string().contains("another name") {
                    wrong.push(format!("{what}: refused for another reason: {e}"));
                }
            }
            Ok(id) => {
                wrong.push(format!("{what}: added"));
                let _ = s.remove(id, false);
            }
        }
        std::thread::sleep(Duration::from_millis(200));
        if !on_disk(&out).is_empty() || out.exists() {
            wrong.push(format!("{what}: something was written: {:?}", brief(&on_disk(&out))));
        }
    }
    s.close();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_engine_takes_a_torrent_it_would_write_exactly_where_voltget_names() {
    let dir = scratch("lt-accept");
    let s = session();
    let (x, y) = (body(7, 40_001), body(8, 20_003));
    let long = format!("{}.bin", "n".repeat(236));
    let longer = format!("{}.exe", "m".repeat(240));
    let (shown, _) = audit_name();
    let f = |p: &[&str]| (path(p),x.clone(), false);
    let g = |p: &[&str]| (path(p),y.clone(), false);
    let pad = |p: &[&str], n: usize| (path(p),vec![0u8; n], true);
    // (what, torrent, VoltGet's names by index, the user's renames)
    type Case<'a> = (&'a str, Vec<u8>, Vec<&'a str>, Vec<(usize, String)>);
    let cases: Vec<Case> = vec![
        ("ordinary names", v1_with_padding("pack", &[f(&["a.bin"]), g(&["sub", "b.exe"])]), vec!["a.bin", "sub/b.exe"], vec![]),
        ("a torrent name libtorrent cleans up (its folder is not used)", v1_with_padding("pa:ck?", &[f(&["a.bin"]), g(&["b.exe"])]), vec!["a.bin", "b.exe"], vec![]),
        ("240 characters, and 240 with an extension after them", v1_with_padding("pack", &[f(&[long.as_str()]), g(&[longer.as_str()])]), vec![long.as_str(), longer.as_str()], vec![]),
        ("names that are not ASCII", v1_with_padding("pack", &[f(&["الموسم 1", "حلقة.mkv"]), g(&["日本語のファイル.bin"])]), vec!["الموسم 1/حلقة.mkv", "日本語のファイル.bin"], vec![]),
        ("padding of one name and size, twice", v1_with_padding("pack", &[f(&["a.bin"]), pad(&[".pad", "100"], 100), g(&["b.bin"]), pad(&[".pad", "100"], 100), f(&["c.bin"])]), vec!["a.bin", "", "b.bin", "", "c.bin"], vec![]),
        ("a file the user renamed, a folder deeper", v1_with_padding("pack", &[f(&["a.bin"]), g(&["b.exe"])]), vec!["a.bin", "mine/renamed.exe"], vec![(1, "mine/renamed.exe".to_string())]),
        ("a name libtorrent would cut, renamed by the user", v1_with_padding("pack", &[f(&["a.bin"]), g(&[shown.as_str()])]), vec!["a.bin", "short.exe"], vec![(1, "short.exe".to_string())]),
        ("no names expected: no check (a seed's own session)", v1_with_padding("pack", &[f(&["a.bin"]), g(&[shown.as_str()])]), vec![], vec![]),
    ];
    let mut wrong = Vec::new();
    for (n, (what, torrent, expect, renamed)) in cases.into_iter().enumerate() {
        let out = dir.0.join(format!("o{n}"));
        match lt_add(&s, &torrent, &out, &expect, renamed) {
            Ok(id) => {
                let _ = s.remove(id, false);
            }
            Err(e) => wrong.push(format!("{what}: refused: {e}")),
        }
    }
    s.close();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// ── controls: what must keep working ───────────────────────────────────────

/// Long, non-ASCII, nested and user-renamed files download to exactly the
/// places VoltGet names (the torrent's own folder flattened away), and the
/// same torrent is taken again from its resume data after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinary_long_non_ascii_and_renamed_files_still_download_where_voltget_names_them() {
    let dir = scratch("control");
    let long = format!("{}.bin", "L".repeat(196));
    let names: Vec<Vec<String>> = vec![path(&["a.bin"]), vec![long.clone()], path(&["الموسم 1", "حلقة.mkv"]), path(&["日本語のファイル.bin"]), path(&["sub", "deeper", "tool.exe"])];
    let bodies: Vec<Vec<u8>> = (0..names.len()).map(|i| body(10 + i as u8, 60_001 + 7_919 * i)).collect();
    let files: Vec<(Vec<String>, &[u8])> = names.iter().cloned().zip(bodies.iter().map(|b| &b[..])).collect();
    let torrent = v1("Control Pack", &files);
    let seed_dir = dir.0.join("seed");
    for (p, content) in &files {
        let at = p.iter().fold(seed_dir.join("Control Pack"), |d, c| d.join(c));
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, content).unwrap();
    }
    let seed = plain_seed(&torrent, &seed_dir, None).await.unwrap();
    let peers = vec![SocketAddr::from((Ipv4Addr::LOCALHOST, seed.port))];
    let out = dir.0.join("out");
    // The last file is the user's `mine/renamed.exe`.
    let renamed = vec![(4usize, path(&["mine", "renamed.exe"]))];
    let spec = || AddSpec { torrent_bytes: torrent.clone(), output_dir: out.clone(), renamed: renamed.clone(), ..Default::default() };
    let e = engine(&dir.0, peers.clone()).await;
    let id = e.add(spec()).await.expect("an ordinary torrent is added");
    until_complete(&e, id).await;
    let mut expected: Vec<String> = vec!["a.bin".into(), long.clone(), "الموسم 1/حلقة.mkv".into(), "日本語のファイル.bin".into(), "mine/renamed.exe".into()];
    for (rel, content) in expected.iter().zip(&bodies) {
        let at = rel.split('/').fold(out.clone(), |d, c| d.join(c));
        assert_eq!(std::fs::read(&at).ok().as_deref(), Some(&content[..]), "{:?}", brief(std::slice::from_ref(rel)));
    }
    expected.sort();
    assert_eq!(brief(&on_disk(&out)), brief(&expected), "exactly VoltGet's names, the torrent's own folder flattened away");
    e.shutdown().await;
    // After a restart, from its resume data: still taken, still complete.
    let e = engine(&dir.0, peers).await;
    let id = e.add(spec()).await.expect("taken again from its resume data");
    until_complete(&e, id).await;
    assert_eq!(brief(&on_disk(&out)), brief(&expected));
    e.shutdown().await;
    seed.session.close();
}
