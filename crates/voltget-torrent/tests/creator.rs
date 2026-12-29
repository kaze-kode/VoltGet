// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent Creator (Torrent program S11, prep/09 "Torrent Creator").
//!
//! A torrent made of the user's files must be one that other clients can
//! download in full, made without touching those files, and refused rather
//! than made wrong. Each case makes a torrent with `voltget_torrent::create`
//! and checks it the hard way: a second engine downloads it from the first,
//! which seeds the very files it was made of, and gets them byte for byte.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_torrent::create::{create_blocking, create_torrent, CreateOptions, CreateProgress, TorrentFormat};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::{TorrentError, TorrentInfo};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("voltget-create-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed)).collect()
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Every file under `root`: relative path, length, SHA-256 and modified time.
fn fingerprint(root: &Path) -> Vec<(String, u64, String, Option<std::time::SystemTime>)> {
    use ring::digest::{digest, SHA256};
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let m = std::fs::metadata(&p).unwrap();
                let h = hex::encode(digest(&SHA256, &std::fs::read(&p).unwrap()));
                out.push((p.strip_prefix(root).unwrap().to_string_lossy().into_owned(), m.len(), h, m.modified().ok()));
            }
        }
    }
    out.sort();
    out
}

fn opts(source: &Path) -> CreateOptions {
    CreateOptions { source: source.to_path_buf(), piece_size: Some(32 * 1024), ..Default::default() }
}

async fn engine(state: &Path, peers: Vec<SocketAddr>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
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

fn spec(bytes: bytes::Bytes, out: PathBuf) -> AddSpec {
    AddSpec {
        torrent_bytes: bytes,
        output_dir: out,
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
    }
}

async fn until_complete(e: &TorrentEngine, id: usize, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "{what}: never complete: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The folder the engine is given for a torrent made of `source`: the shared
/// folder itself, or a single file's parent.
fn seed_dir(source: &Path, info: &TorrentInfo) -> PathBuf {
    if info.single_file {
        source.parent().unwrap().to_path_buf()
    } else {
        source.to_path_buf()
    }
}

/// One engine seeds `source` with `bytes`; another downloads it into `out`
/// and must end with exactly `source`'s files.
async fn round_trip(dir: &Path, source: &Path, bytes: bytes::Bytes, tag: &str) {
    let info = TorrentInfo::from_bytes(&bytes).unwrap();
    let seeder = engine(&dir.join(format!("{tag}-seeder")), Vec::new()).await;
    let sid = seeder.add(spec(bytes.clone(), seed_dir(source, &info))).await.unwrap();
    until_complete(&seeder, sid, &format!("{tag}: the seeder's check")).await;
    let port = seeder.listen_addr().expect("listening").port();
    // The seeder answers on its port before the leecher is given it. The
    // leecher knows it only by address (no tracker, DHT or peer exchange to
    // name it again), and libtorrent gives such a peer up for good once a few
    // attempts fail (s11/flake: reproduced with a peer refusing for 30 s).
    let answers = Instant::now() + Duration::from_secs(30);
    while std::net::TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), Duration::from_secs(1)).is_err() {
        assert!(Instant::now() < answers, "{tag}: the seeder never answered on {port}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let leecher = engine(&dir.join(format!("{tag}-leecher")), vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))]).await;
    let out = dir.join(format!("{tag}-out"));
    std::fs::create_dir_all(&out).unwrap();
    let lid = leecher.add(spec(bytes, out.clone())).await.unwrap();
    // On a stall, say what each side saw: where the seeder listens now and
    // listened then, who reaches that port, and each side's peers.
    let deadline = Instant::now() + Duration::from_secs(90);
    while leecher.snapshot(lid).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        if Instant::now() > deadline {
            let v4 = std::net::TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), Duration::from_secs(2)).map(|_| "accepts").unwrap_or("refuses");
            let v6 = std::net::TcpStream::connect_timeout(&SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)), Duration::from_secs(2)).map(|_| "accepts").unwrap_or("refuses");
            let netstat = std::process::Command::new("netstat").args(["-ano", "-p", "TCP"]).output().map(|o| String::from_utf8_lossy(&o.stdout).lines().filter(|l| l.contains(&format!(":{port} "))).map(str::trim).collect::<Vec<_>>().join(" | ")).unwrap_or_default();
            let netstat6 = std::process::Command::new("netstat").args(["-ano", "-p", "TCPv6"]).output().map(|o| String::from_utf8_lossy(&o.stdout).lines().filter(|l| l.contains(&format!(":{port} "))).map(str::trim).collect::<Vec<_>>().join(" | ")).unwrap_or_default();
            panic!(
                "{tag}: the download never completed. seeder listened on {port}, now {:?}; 127.0.0.1:{port} {v4}, [::1]:{port} {v6}; netstat v4 [{netstat}] v6 [{netstat6}]; this process {}; seeder {:?} peers {:?}; leecher {:?} peers {:?}",
                seeder.listen_addr(),
                std::process::id(),
                seeder.snapshot(sid).map(|s| (s.phase, s.peers_connected, s.peers_known)),
                seeder.peers(sid).await.iter().map(|p| (p.address.clone(), p.connection.clone())).collect::<Vec<_>>(),
                leecher.snapshot(lid).map(|s| (s.phase, s.peers_connected, s.peers_known, s.downloaded_bytes)),
                leecher.peers(lid).await.iter().map(|p| (p.address.clone(), p.connection.clone(), p.local.clone())).collect::<Vec<_>>(),
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    leecher.shutdown().await;
    seeder.shutdown().await;
    let got = if info.single_file { out.join(&info.files[0].path[0]) } else { out };
    if info.single_file {
        assert!(std::fs::read(&got).unwrap() == std::fs::read(source).unwrap(), "{tag}: not the same file");
    } else {
        let strip = |v: Vec<(String, u64, String, Option<std::time::SystemTime>)>| v.into_iter().map(|(p, l, h, _)| (p, l, h)).collect::<Vec<_>>();
        assert_eq!(strip(fingerprint(&got)), strip(fingerprint(source)), "{tag}: not the same files");
    }
}

/// A folder of every awkward kind — nested, an empty file, names in several
/// scripts, an exact multiple of the piece size — in each format: both readers
/// agree on it, it has the identities asked for, and it downloads whole. The
/// files are not touched (contents and times).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_is_shared_in_each_format_and_downloads_whole() {
    let dir = scratch("formats");
    let src = dir.0.join("Ünïcode 共有 папка");
    write(&src.join("a.bin"), &body(1, 100_000));
    write(&src.join("sub").join("exact.bin"), &body(2, 64 * 1024));
    write(&src.join("sub").join("deeper").join("ελληνικά.txt"), &body(3, 5_000));
    write(&src.join("empty.dat"), b"");
    let before = fingerprint(&src);
    for (format, v1, v2) in [(TorrentFormat::Hybrid, true, true), (TorrentFormat::V1, true, false), (TorrentFormat::V2, false, true)] {
        let made = create_torrent(CreateOptions { format, ..opts(&src) }, Arc::new(CreateProgress::default())).await.unwrap();
        let h = made.info.hashes();
        assert_eq!((h.v1.is_some(), h.v2.is_some()), (v1, v2), "{format:?}: identities");
        assert_eq!(made.info.name, "Ünïcode 共有 папка");
        assert_eq!(made.info.files.iter().filter(|f| !f.pad).count(), 4, "{format:?}: the empty file is listed too");
        round_trip(&dir.0, &src, made.bytes, &format!("{format:?}")).await;
    }
    assert_eq!(fingerprint(&src), before, "the shared files are only read");
}

/// One file, in each format: the torrent is the file, and it downloads whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_file_is_shared_as_itself() {
    let dir = scratch("single");
    let file = dir.0.join("film.mkv");
    write(&file, &body(4, 300_001));
    for format in [TorrentFormat::Hybrid, TorrentFormat::V1, TorrentFormat::V2] {
        let made = create_torrent(CreateOptions { format, ..opts(&file) }, Arc::new(CreateProgress::default())).await.unwrap();
        assert!(made.info.single_file, "{format:?}");
        assert_eq!(made.info.name, "film.mkv");
        round_trip(&dir.0, &file, made.bytes, &format!("single-{format:?}")).await;
    }
}

/// What is asked for is what is made: private, tracker tiers in order, web
/// seeds, a comment, a piece size; and libtorrent chooses a piece size itself
/// when none is given.
#[test]
fn a_private_torrent_carries_what_was_asked_for() {
    let dir = scratch("asked");
    let src = dir.0.join("pack");
    write(&src.join("a.bin"), &body(5, 200_000));
    let o = CreateOptions {
        private: true,
        trackers: vec![vec!["https://t1.example/announce".into()], vec!["udp://t2.example:6969".into(), "http://t3.example/a".into()]],
        web_seeds: vec!["https://mirror.example/files/".into()],
        comment: Some("made by VoltGet\r\nline two".into()),
        piece_size: Some(64 * 1024),
        ..opts(&src)
    };
    let made = create_blocking(&o, &CreateProgress::default()).unwrap();
    assert!(made.info.private);
    assert_eq!(made.info.trackers, vec!["https://t1.example/announce", "udp://t2.example:6969", "http://t3.example/a"]);
    assert_eq!(made.info.web_seeds, vec!["https://mirror.example/files/"]);
    assert_eq!(made.info.piece_length, 64 * 1024);
    let auto = create_blocking(&CreateOptions { piece_size: None, ..opts(&src) }, &CreateProgress::default()).unwrap();
    assert!(auto.info.piece_length.is_power_of_two() && auto.info.piece_length >= 16 * 1024);
}

/// Refused before anything is read: not a full path, not there, an empty
/// folder, piece sizes libtorrent does not take, addresses of the wrong kind,
/// a comment with control characters. The error never carries a passkey.
#[test]
fn what_cannot_be_shared_is_refused_with_a_reason() {
    let dir = scratch("refused");
    let src = dir.0.join("pack");
    write(&src.join("a.bin"), &body(6, 10_000));
    std::fs::create_dir_all(dir.0.join("empty")).unwrap();
    let cases: Vec<(CreateOptions, &str)> = vec![
        (CreateOptions { source: PathBuf::from("relative/pack"), ..opts(&src) }, "full path"),
        (CreateOptions { source: dir.0.join("not-there"), ..opts(&src) }, "not there"),
        (CreateOptions { source: dir.0.join("empty"), ..opts(&src) }, "nothing in it"),
        (CreateOptions { piece_size: Some(48 * 1024), ..opts(&src) }, "piece size"),
        (CreateOptions { piece_size: Some(8 * 1024), ..opts(&src) }, "piece size"),
        (CreateOptions { piece_size: Some(256 * 1024 * 1024), ..opts(&src) }, "piece size"),
        (CreateOptions { trackers: vec![vec!["ftp://t.example/?passkey=SECRET".into()]], ..opts(&src) }, "tracker"),
        (CreateOptions { web_seeds: vec!["udp://w.example/".into()], ..opts(&src) }, "web seed"),
        (CreateOptions { comment: Some("bell\u{7}".into()), ..opts(&src) }, "comment"),
        (CreateOptions { private: true, trackers: vec![vec!["https://t.example/announce?passkey=SECRET".into()]], ..opts(&src) }, "carries a secret"),
        (CreateOptions { trackers: vec![vec!["https://t.example/a1b2c3d4e5f6a7b8c9d0SECRET/announce".into()]], ..opts(&src) }, "carries a secret"),
        (CreateOptions { web_seeds: vec!["https://u:SECRET@w.example/f".into()], ..opts(&src) }, "carries a secret"),
    ];
    for (o, why) in cases {
        let e = create_blocking(&o, &CreateProgress::default()).expect_err(why).to_string();
        assert!(e.contains(why), "{why}: {e}");
        assert!(!e.contains("SECRET"), "a passkey in an error: {e}");
    }
}

/// Cancelled part-way: it stops, says so, and leaves the files as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creating_can_be_cancelled_part_way() {
    let dir = scratch("cancel");
    let src = dir.0.join("big");
    write(&src.join("big.bin"), &body(7, 96 * 1024 * 1024));
    let before = fingerprint(&src);
    let progress = Arc::new(CreateProgress::default());
    let job = tokio::spawn(create_torrent(CreateOptions { piece_size: Some(16 * 1024), ..opts(&src) }, progress.clone()));
    let deadline = Instant::now() + Duration::from_secs(60);
    while progress.hashed.load(Ordering::Relaxed) == 0 {
        assert!(Instant::now() < deadline && !job.is_finished(), "never started hashing");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    progress.cancel.store(1, Ordering::Relaxed);
    let r = job.await.unwrap();
    assert!(matches!(r, Err(TorrentError::Cancelled)), "{r:?}");
    let (hashed, total) = (progress.hashed.load(Ordering::Relaxed), progress.total.load(Ordering::Relaxed));
    assert!(hashed < total, "it stopped part-way: {hashed} of {total}");
    assert_eq!(fingerprint(&src), before);
}

/// Cancelled again and again, at every stage of hashing and in every format,
/// in one process: each stops, says so, and the process survives. (The cancel
/// once threw through libtorrent's hashing, past hash jobs still running in
/// its disk threads, which then used freed memory: an access violation seen
/// once in a counted run.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_at_any_moment_never_harms_the_process() {
    let dir = scratch("cancel-storm");
    let src = dir.0.join("storm");
    write(&src.join("a.bin"), &body(3, 6 * 1024 * 1024 + 7));
    write(&src.join("b.bin"), &body(4, 2 * 1024 * 1024 + 3));
    let before = fingerprint(&src);
    let formats = [TorrentFormat::V1, TorrentFormat::V2, TorrentFormat::Hybrid];
    let (mut cancelled, mut finished) = (0, 0);
    for round in 0..60u32 {
        let progress = Arc::new(CreateProgress::default());
        let format = formats[(round % 3) as usize];
        let job = tokio::spawn(create_torrent(CreateOptions { piece_size: Some(16 * 1024), format, ..opts(&src) }, progress.clone()));
        // Cancel after a different share of the pieces each round (0 = before
        // the first is reported).
        let at = i64::from(round % 20) * 25;
        let deadline = Instant::now() + Duration::from_secs(60);
        while progress.hashed.load(Ordering::Relaxed) < at && !job.is_finished() {
            assert!(Instant::now() < deadline, "round {round}: never reached piece {at}");
            tokio::task::yield_now().await;
        }
        progress.cancel.store(1, Ordering::Relaxed);
        match job.await.unwrap() {
            Err(TorrentError::Cancelled) => cancelled += 1,
            Ok(_) => finished += 1,
            Err(e) => panic!("round {round} ({format:?}): {e}"),
        }
    }
    eprintln!("cancel storm: {cancelled} cancelled, {finished} finished first");
    assert!(cancelled >= 40, "most rounds were cancelled part-way: {cancelled}");
    assert_eq!(fingerprint(&src), before, "the files are untouched");
}

/// A file that changes while it is read makes a torrent nobody could
/// complete: nothing is made, and the user is told why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_changes_while_it_is_read_makes_nothing() {
    let dir = scratch("changed");
    let src = dir.0.join("live");
    write(&src.join("a-first.bin"), &body(8, 64 * 1024 * 1024));
    write(&src.join("z-last.log"), b"line 1\n");
    let progress = Arc::new(CreateProgress::default());
    let job = tokio::spawn(create_torrent(CreateOptions { piece_size: Some(16 * 1024), ..opts(&src) }, progress.clone()));
    let deadline = Instant::now() + Duration::from_secs(60);
    while progress.hashed.load(Ordering::Relaxed) == 0 {
        assert!(Instant::now() < deadline && !job.is_finished(), "never started hashing");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // A log another program is writing to.
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(src.join("z-last.log")).unwrap();
        f.write_all(b"line 2\n").unwrap();
    }
    let r = job.await.unwrap();
    let e = r.expect_err("a torrent was made of files that changed").to_string();
    assert!(e.contains("changed"), "{e}");
}

/// Ten thousand small files: all listed, both readers agree, and it downloads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ten_thousand_small_files_are_shared() {
    let dir = scratch("many");
    let src = dir.0.join("many");
    for i in 0..10_000u32 {
        write(&src.join(format!("d{:02}", i % 50)).join(format!("f{i:05}.txt")), format!("file {i}\n").repeat(1 + (i as usize % 7)).as_bytes());
    }
    let t0 = Instant::now();
    let made = create_torrent(CreateOptions { piece_size: Some(16 * 1024), ..opts(&src) }, Arc::new(CreateProgress::default())).await.unwrap();
    eprintln!("CREATE 10k files: {:?}, {} bytes of metadata", t0.elapsed(), made.bytes.len());
    assert_eq!(made.info.files.iter().filter(|f| !f.pad).count(), 10_000);
    round_trip(&dir.0, &src, made.bytes, "many").await;
}

/// Paths longer than Windows' old 260-character limit are shared and
/// downloaded like any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paths_past_the_old_windows_limit_are_shared() {
    let dir = scratch("long");
    let src = dir.0.join("long");
    let mut deep = src.clone();
    for k in 0..6 {
        deep = deep.join(format!("{k}-{}", "x".repeat(45)));
    }
    let file = deep.join(format!("{}.bin", "y".repeat(40)));
    assert!(file.as_os_str().len() > 300, "{}", file.as_os_str().len());
    // Windows takes a path this long only with the prefix; elsewhere there
    // is no such limit and no such prefix.
    let prefix = if cfg!(windows) { "\\\\?\\" } else { "" };
    let long_name = format!("{prefix}{}", file.display());
    std::fs::create_dir_all(format!("{prefix}{}", deep.display())).unwrap();
    std::fs::write(&long_name, body(9, 50_000)).unwrap();
    let made = create_torrent(opts(&src), Arc::new(CreateProgress::default())).await.unwrap();
    assert_eq!(made.info.files.iter().filter(|f| !f.pad).count(), 1);
    round_trip(&dir.0, &src, made.bytes, "long").await;
}

/// A hidden file is a file: it is shared like the others (or, if libtorrent
/// leaves it out, nothing is made — never a torrent that silently lacks it).
#[test]
fn a_hidden_file_is_never_silently_left_out() {
    let dir = scratch("hidden");
    let src = dir.0.join("pack");
    write(&src.join("a.bin"), &body(10, 1_000));
    // Hidden by its attribute on Windows, by its leading dot elsewhere.
    #[cfg(windows)]
    {
        write(&src.join("secret.ini"), b"[x]\n");
        let status = std::process::Command::new("attrib").arg("+h").arg(src.join("secret.ini")).status().unwrap();
        assert!(status.success());
    }
    #[cfg(not(windows))]
    write(&src.join(".secret.ini"), b"[x]\n");
    match create_blocking(&opts(&src), &CreateProgress::default()) {
        Ok(made) => {
            eprintln!("HIDDEN: included");
            assert_eq!(made.info.files.iter().filter(|f| !f.pad).count(), 2);
        }
        Err(e) => {
            eprintln!("HIDDEN: refused: {e}");
            assert!(e.to_string().contains("files"), "{e}");
        }
    }
}
