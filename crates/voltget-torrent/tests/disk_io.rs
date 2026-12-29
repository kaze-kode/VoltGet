// SPDX-License-Identifier: AGPL-3.0-only
//! libtorrent's disk back end on Windows, measured (Torrent program S8).
//!
//! libtorrent 2.1 offers memory-mapped files, pread / pwrite with its own
//! cache (its default on Windows: `default_disk_io_constructor`), and plain
//! POSIX-style calls. One run is one process: this test binary started once
//! per back end and round (`VOLTGET_DIO_BACKEND`), so each run's memory is its
//! own. In that process a seeder serves a two-file torrent (1 MiB pieces); the
//! engine under test downloads only the first file, then serves it to a second
//! engine. It prints one line:
//!
//! `DIO <backend> <download_ms> <serve_ms> <peak_ws_mib> <peak_commit_mib> <skip_size> <skip_nonzero>`
//!
//! * the time to complete (downloaded, verified, flushed, synced, resume
//!   data saved) and to serve the file once;
//! * the process's peak working set and peak private commit, less what it
//!   had before the engine started (the seeder and the second engine run in
//!   the same process and add the same to every back end: compare runs, not
//!   absolute numbers);
//! * what became of the file it was told to skip (size on disk, non-zero
//!   bytes).
//!
//! The first version ran the engine in a child process and stalled there,
//! every back end alike, after the download (the same scenario in-process
//! completes in seconds); see the S8 notes.
//!
//! Benchmark, not a gate: run under BENCH.LOCK, e.g.
//! `for b in mmap pread posix: VOLTGET_DIO_BACKEND=$b <disk_io exe> --ignored
//! --nocapture --exact disk_back_end_run`. `VOLTGET_DIO_MIB` sets the chosen
//! file's size (default 512).
#![cfg(windows)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bytes::Bytes;
use voltget_torrent::bencode::write::{bytes as b, int};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::testing::seed;
use voltget_torrent_lt::DiskIo;

use std::io::Write;

const MIB: u64 = 1024 * 1024;
const PIECE: u64 = MIB;

fn backend(name: &str) -> DiskIo {
    match name {
        "mmap" => DiskIo::Mmap,
        "pread" => DiskIo::Pread,
        "posix" => DiskIo::Posix,
        _ => DiskIo::Default,
    }
}

/// (peak working set, peak private commit, working set, private commit), bytes.
fn memory() -> (u64, u64, u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: the current process's pseudo-handle and a correctly sized struct.
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.PeakWorkingSetSize as u64, c.PeakPagefileUsage as u64, c.WorkingSetSize as u64, c.PagefileUsage as u64)
}

fn spec(torrent: Bytes, out: PathBuf, only: Option<Vec<usize>>) -> AddSpec {
    AddSpec {
        torrent_bytes: torrent,
        output_dir: out,
        only_files: only,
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

async fn until_complete(engine: &TorrentEngine, id: usize, within: Duration) {
    let deadline = Instant::now() + within;
    loop {
        let s = engine.snapshot(id).unwrap();
        if s.phase == TorrentPhase::Complete {
            return;
        }
        assert!(Instant::now() < deadline, "never completed: {s:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The child: download file 0, report, seed until stdin closes.
/// Writes the two files piece by piece (never all in memory) and the torrent.
fn make(dir: &Path, chosen: u64, skipped: u64) -> Bytes {
    let root = dir.join("seed").join("dio");
    std::fs::create_dir_all(&root).unwrap();
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut pieces = Vec::new();
    let mut pending: Vec<u8> = Vec::with_capacity(PIECE as usize);
    for (name, len) in [("big.bin", chosen), ("skip.bin", skipped)] {
        let mut f = std::io::BufWriter::new(std::fs::File::create(root.join(name)).unwrap());
        let mut left = len;
        while left > 0 {
            let n = left.min(64 * 1024);
            let mut chunk = Vec::with_capacity(n as usize);
            while (chunk.len() as u64) < n {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                chunk.extend_from_slice(&state.to_le_bytes());
            }
            chunk.truncate(n as usize);
            f.write_all(&chunk).unwrap();
            for byte in chunk {
                pending.push(byte);
                if pending.len() as u64 == PIECE {
                    pieces.extend_from_slice(ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &pending).as_ref());
                    pending.clear();
                }
            }
            left -= n;
        }
    }
    if !pending.is_empty() {
        pieces.extend_from_slice(ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &pending).as_ref());
    }
    let mut info = vec![b'd'];
    b(&mut info, b"files");
    info.push(b'l');
    for (name, len) in [("big.bin", chosen), ("skip.bin", skipped)] {
        info.push(b'd');
        b(&mut info, b"length");
        int(&mut info, len as i64);
        b(&mut info, b"path");
        info.push(b'l');
        b(&mut info, name.as_bytes());
        info.extend_from_slice(b"ee");
    }
    info.push(b'e');
    b(&mut info, b"name");
    b(&mut info, b"dio");
    b(&mut info, b"piece length");
    int(&mut info, PIECE as i64);
    b(&mut info, b"pieces");
    b(&mut info, &pieces);
    info.push(b'e');
    let mut t = vec![b'd'];
    b(&mut t, b"info");
    t.extend_from_slice(&info);
    t.push(b'e');
    Bytes::from(t)
}

fn same_file(a: &Path, b: &Path) -> bool {
    let (mut fa, mut fb) = (std::fs::File::open(a).unwrap(), std::fs::File::open(b).unwrap());
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        use std::io::Read;
        let n = fa.read(&mut ba).unwrap();
        let mut got = 0;
        while got < n {
            let m = fb.read(&mut bb[got..n]).unwrap();
            if m == 0 {
                return false;
            }
            got += m;
        }
        if n == 0 {
            return fb.read(&mut bb).unwrap() == 0;
        }
        if ba[..n] != bb[..n] {
            return false;
        }
    }
}

/// (size, bytes that are not zero) of a file, or (0, 0) when it is not there.
fn skipped_state(p: &Path) -> (u64, u64) {
    let Ok(data) = std::fs::read(p) else { return (0, 0) };
    (data.len() as u64, data.iter().filter(|b| **b != 0).count() as u64)
}


#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark: run on purpose, one back end per process"]
async fn disk_back_end_run() {
    let which = std::env::var("VOLTGET_DIO_BACKEND").unwrap_or_else(|_| "pread".into());
    let mib: u64 = std::env::var("VOLTGET_DIO_MIB").ok().and_then(|v| v.parse().ok()).unwrap_or(512);
    let dir = std::env::temp_dir().join(format!("voltget-dio-{which}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // The skipped file is a little over one piece away from a boundary on each side.
    let torrent = make(&dir, mib * MIB + 12_345, 64 * MIB + 777);
    // The seeder is given the folder holding the files (as `testing::make_torrent` returns it).
    let seeder = seed(torrent.clone(), &dir.join("seed").join("dio")).await.unwrap();
    let before = memory();
    let out = dir.join("out");
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: vec![seeder.addr],
        local_test_swarm: true,
        disk_io: backend(&which),
        ..Default::default()
    })
    .await
    .unwrap();
    let started = Instant::now();
    let id = engine.add(spec(torrent.clone(), out.clone(), Some(vec![0]))).await.unwrap();
    until_complete(&engine, id, Duration::from_secs(600)).await;
    let download_ms = started.elapsed().as_millis();
    let peak = memory();
    assert!(same_file(&out.join("big.bin"), &dir.join("seed").join("dio").join("big.bin")), "{which}: the chosen file is exact");
    let skip = skipped_state(&out.join("skip.bin"));
    drop(seeder);

    // It serves the file to a second engine (libtorrent's default back end).
    let port = engine.listen_addr().unwrap().port();
    let leecher = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.join("leecher-state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        initial_peers: vec![SocketAddr::from(([127, 0, 0, 1], port))],
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let served = Instant::now();
    let lid = leecher.add(spec(torrent, dir.join("leeched"), Some(vec![0]))).await.unwrap();
    until_complete(&leecher, lid, Duration::from_secs(600)).await;
    let serve_ms = served.elapsed().as_millis();
    leecher.shutdown().await;
    engine.shutdown().await;
    println!(
        "DIO {which} {download_ms} {serve_ms} {} {} {} {}",
        peak.0.saturating_sub(before.0) / MIB,
        peak.1.saturating_sub(before.1) / MIB,
        skip.0,
        skip.1
    );
    std::io::stdout().flush().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
