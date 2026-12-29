// SPDX-License-Identifier: AGPL-3.0-only
//! Crash and restart, with real processes (Torrent program S6, CR-*).
//!
//! The engine runs in a child process — this test binary started again with
//! `VOLTGET_CRASH_CHILD` set, running only [`child_engine`] — that reports
//! what is verified every 50 ms. The parent kills it with `TerminateProcess`
//! (no shutdown, no resume save, files left as the OS has them) at chosen
//! points, or stops it cleanly, and starts it again on the same state folder.
//!
//! What must hold, every round:
//! * **never complete early**: when a child says "complete", the file on
//!   disk is the torrent's, byte for byte;
//! * **nothing verified is lost to a clean stop**: after a graceful stop the
//!   next child starts with at least what the last one had verified;
//! * **a kill costs at most what was in flight**: the peer (behind a counting
//!   relay) never sends more than the torrent plus a bounded amount per kill;
//! * the file ends whole.
//!
//! Rounds: `VOLTGET_TORRENT_ROUNDS` (default 20). Kill points come from a
//! seeded generator; the seed is printed, and `VOLTGET_CRASH_SEED` replays it.

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use voltget_testserver::TcpRelay;
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::testing::{make_torrent, seed_with, SeedOptions};

const MIB: u64 = 1024 * 1024;

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed)).collect()
}

/// The child: one engine, one torrent, readings on stdout until killed,
/// stopped (stdin closed) or complete.
#[test]
#[ignore = "child process of the crash tests"]
fn child_engine() {
    let Ok(state) = std::env::var("VOLTGET_CRASH_CHILD") else { return };
    let torrent = std::fs::read(std::env::var("VOLTGET_CRASH_TORRENT").unwrap()).unwrap();
    let out = PathBuf::from(std::env::var("VOLTGET_CRASH_OUT").unwrap());
    let peer: SocketAddr = std::env::var("VOLTGET_CRASH_PEER").unwrap().parse().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    rt.block_on(async move {
        let engine = TorrentEngine::start(TorrentEngineConfig {
            state_dir: PathBuf::from(state),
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
                torrent_bytes: torrent.into(),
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
            })
            .await
            .unwrap();
        // A graceful stop is asked for by closing stdin.
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            let _ = stop_tx.send(());
        });
        loop {
            if let Some(s) = engine.snapshot(id) {
                let phase = match s.phase {
                    TorrentPhase::Checking => "checking",
                    TorrentPhase::Downloading => "downloading",
                    TorrentPhase::Complete => "complete",
                    TorrentPhase::Paused => "paused",
                    TorrentPhase::Error => "error",
                };
                if s.phase == TorrentPhase::Complete {
                    // The instant "complete" is said, the file must already be
                    // the torrent's, read back through the file system.
                    let want = std::env::var("VOLTGET_CRASH_SHA256").unwrap();
                    let on_disk = std::fs::read(std::path::Path::new(&std::env::var("VOLTGET_CRASH_OUT").unwrap()).join("crash.bin")).unwrap_or_default();
                    let got = hex::encode(ring::digest::digest(&ring::digest::SHA256, &on_disk));
                    println!("READING {} {} {}", s.downloaded_bytes, s.network_verified_bytes, if got == want { "complete" } else { "complete-but-wrong" });
                    break;
                }
                println!("READING {} {} {phase}", s.downloaded_bytes, s.network_verified_bytes);
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                _ = &mut stop_rx => {
                    engine.shutdown().await;
                    println!("STOPPED");
                    return;
                }
            }
        }
        engine.shutdown().await;
        println!("STOPPED");
    });
}

static EXPECTED: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn expected_sha256() -> String {
    EXPECTED.get().cloned().unwrap_or_default()
}

struct Reading {
    verified: u64,
    phase: String,
}

fn spawn_child(state: &Path, torrent: &Path, out: &Path, peer: SocketAddr) -> (Child, std::sync::mpsc::Receiver<Reading>) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_engine", "--ignored", "--nocapture", "--test-threads", "1"])
        .env("VOLTGET_CRASH_CHILD", state)
        .env("VOLTGET_CRASH_TORRENT", torrent)
        .env("VOLTGET_CRASH_OUT", out)
        .env("VOLTGET_CRASH_PEER", peer.to_string())
        .env("VOLTGET_CRASH_SHA256", expected_sha256())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let mut parts = line.split_whitespace();
            match parts.next() {
                Some("READING") => {
                    let verified = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                    let _network: u64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                    let phase = parts.next().unwrap_or("").to_string();
                    if tx.send(Reading { verified, phase }).is_err() {
                        return;
                    }
                }
                Some("STOPPED") => {
                    let _ = tx.send(Reading { verified: 0, phase: "stopped".into() });
                }
                _ => {}
            }
        }
    });
    (child, rx)
}

/// A small, seeded generator (xorshift), so kill points can be replayed.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// How a round ends.
#[derive(Clone, Copy, Debug)]
enum Stop {
    Kill,
    Graceful,
}

fn rounds(default: usize) -> usize {
    std::env::var("VOLTGET_TORRENT_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

async fn crash_loop(tag: &str, rounds: usize, stops: impl Fn(usize, &mut Rng) -> Stop) {
    let seed: u64 = std::env::var("VOLTGET_CRASH_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1
    });
    eprintln!("CRASH {tag}: seed {seed}, {rounds} rounds");
    let mut rng = Rng(seed);
    let dir = std::env::temp_dir().join(format!("voltget-crash-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let content = body(17, (24 * MIB + 12_345) as usize);
    let made = make_torrent(&dir.join("seed"), "Crash", &[("crash.bin", content.clone())]).await.unwrap();
    // Slow enough that every round stops part-way.
    let seeder = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { upload_bps: Some((3 * MIB) as u32), ..Default::default() }).await.unwrap();
    let relay = TcpRelay::start(seeder.addr).await.unwrap();
    let _ = EXPECTED.set(hex::encode(ring::digest::digest(&ring::digest::SHA256, &content)));
    let torrent_file = dir.join("crash.torrent");
    std::fs::write(&torrent_file, &made.bytes).unwrap();
    let (state, out) = (dir.join("state"), dir.join("out"));
    let total = content.len() as u64;

    let mut kills = 0u64;
    let mut after_clean_stop: Option<u64> = None;
    let mut complete = false;
    for round in 0..=rounds {
        let (mut child, rx) = spawn_child(&state, &torrent_file, &out, relay.addr);
        let stop = stops(round, &mut rng);
        // Stop 0.5 to 5 MiB past where this round started: every round makes
        // progress, and the last ones stop near the end (CR-05).
        let step = MIB / 2 + rng.next() % (9 * MIB / 2);
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut first_downloading: Option<u64> = None;
        let mut last;
        loop {
            let r = match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(r) => r,
                Err(e) => panic!("round {round}: the child went quiet ({e:?})"),
            };
            if r.phase == "downloading" && first_downloading.is_none() {
                first_downloading = Some(r.verified);
                if let Some(before) = after_clean_stop.take() {
                    assert!(
                        r.verified + 256 * 1024 >= before,
                        "round {round}: {} verified after a clean stop at {before}: verified data lost",
                        r.verified
                    );
                }
            }
            last = r.verified;
            assert_ne!(r.phase, "complete-but-wrong", "round {round}: complete was said before the file was the torrent's");
            if r.phase == "complete" {
                let on_disk = std::fs::read(out.join("crash.bin")).unwrap();
                assert!(on_disk == content, "round {round}: complete reported but the file is not the torrent's");
                complete = true;
                break;
            }
            if round < rounds && r.phase == "downloading" && first_downloading.is_some_and(|f| r.verified >= f + step) {
                break;
            }
            assert!(Instant::now() < deadline, "round {round}: stuck at {last} of {total} ({})", r.phase);
        }
        if complete {
            let _ = child.wait();
            eprintln!("CRASH {tag}: complete in round {round}");
            break;
        }
        match stop {
            Stop::Kill => {
                child.kill().unwrap();
                let _ = child.wait();
                kills += 1;
            }
            Stop::Graceful => {
                drop(child.stdin.take());
                loop {
                    match rx.recv_timeout(Duration::from_secs(30)) {
                        Ok(r) if r.phase == "stopped" => break,
                        Ok(r) => last = r.verified.max(last),
                        Err(e) => panic!("round {round}: a graceful stop never finished ({e:?})"),
                    }
                }
                let _ = child.wait();
                after_clean_stop = Some(last);
            }
        }
        eprintln!("CRASH {tag}: round {round} {stop:?} at {last} of {total} (back with {first_downloading:?})");
    }
    assert!(complete, "never completed");
    let sent: u64 = relay.connections().iter().map(|c| c.bytes_back).sum();
    // Each kill may cost what libtorrent had received but not yet written:
    // the pieces in flight (measured: about 50 KiB a kill on loopback; 1 MiB
    // allowed). Protocol overhead is the rest.
    let allowance = total + kills * MIB + MIB;
    eprintln!("CRASH {tag}: peer sent {sent} for {total} over {kills} kills (allowance {allowance})");
    assert!(sent <= allowance, "the peer sent {sent} bytes for a {total}-byte torrent over {kills} kills: verified data was fetched again");
    let _ = std::fs::remove_dir_all(&dir);
}

/// CR-02: forced kills at random points, every round.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "CR-02 loop: VOLTGET_TORRENT_ROUNDS"]
async fn forced_kills_at_random_points_never_lose_or_fake_verified_data() {
    crash_loop("kill", rounds(20), |_, _| Stop::Kill).await;
}

/// CR-01: graceful stops, every round: nothing verified is lost, nothing fetched again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "CR-01 loop: VOLTGET_TORRENT_ROUNDS"]
async fn graceful_restarts_keep_everything_verified() {
    crash_loop("graceful", rounds(20), |_, _| Stop::Graceful).await;
}

/// CR-11: kills and graceful stops mixed at random.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "CR-11 loop: VOLTGET_TORRENT_ROUNDS"]
async fn kills_and_graceful_stops_mixed_at_random() {
    crash_loop("mixed", rounds(20), |_, rng| if rng.next() % 2 == 0 { Stop::Kill } else { Stop::Graceful }).await;
}

/// A short run of the mixed loop that always runs: three rounds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_and_a_clean_stop_mid_download_end_whole() {
    crash_loop("short", 3, |round, _| if round % 2 == 0 { Stop::Kill } else { Stop::Graceful }).await;
}
