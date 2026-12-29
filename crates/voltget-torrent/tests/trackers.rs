// SPDX-License-Identifier: AGPL-3.0-only
//! The engine and its trackers, against a tracker this test runs itself.
//!
//! Every other swarm test hands the engine its peer directly. Here the only
//! way to the seeder is an HTTP tracker on loopback that answers announces
//! with the seeder's address, so what is under test is finding peers through
//! a tracker, and what a tracker that is down, comes back or misbehaves does
//! to a download. Nothing leaves the machine.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase, TorrentSnapshot};
use voltget_torrent::testing::{SeedOptions, make_torrent, make_torrent_with, seed, seed_with};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-trackers-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed)).collect()
}

/// An HTTP tracker on loopback that knows one peer.
struct Tracker {
    port: u16,
    /// Announces answered, and when each came.
    announces: Arc<std::sync::Mutex<Vec<(Instant, String)>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Tracker {
    /// Answer every announce with `peer` and ask for the next one in
    /// `interval` seconds. `port` 0 picks one.
    async fn start(port: u16, peer: SocketAddr, interval: u64) -> Tracker {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let announces = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = announces.clone();
        let SocketAddr::V4(peer) = peer else { panic!("an IPv4 peer") };
        let mut answer = format!("d8:intervali{interval}e5:peers6:").into_bytes();
        answer.extend_from_slice(&peer.ip().octets());
        answer.extend_from_slice(&peer.port().to_be_bytes());
        answer.push(b'e');
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut conn, _)) = listener.accept().await else { return };
                let (seen, answer) = (seen.clone(), answer.clone());
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 2048];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match conn.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buf[..n]),
                        }
                    }
                    let line = String::from_utf8_lossy(&request).lines().next().unwrap_or_default().to_string();
                    seen.lock().unwrap().push((Instant::now(), line));
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
                    let _ = conn.write_all(head.as_bytes()).await;
                    let _ = conn.write_all(&answer).await;
                    let _ = conn.shutdown().await;
                });
            }
        });
        Tracker { port, announces, task }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/announce", self.port)
    }

    fn count(&self) -> usize {
        self.announces.lock().unwrap().len()
    }
}

impl Drop for Tracker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A loopback port nothing listens on (for now).
fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
}

/// An engine whose only way to a peer is a tracker.
async fn engine(state: PathBuf) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state,
        dht: false,
        local_discovery: false,
        disable_trackers: false,
        metadata_timeout: Duration::from_secs(30),
        ..Default::default()
    })
    .await
    .unwrap()
}

fn spec(torrent: bytes::Bytes, out: PathBuf, trackers: Vec<String>) -> AddSpec {
    AddSpec {
        torrent_bytes: torrent,
        output_dir: out,
        only_files: None,
        paused: false,
        download_limit_bps: None,
        upload_limit_bps: None,
        trackers,
        multi_wan: None,
        uploaded_before: 0,
        replace_trackers: false,
        options: Default::default(),
        renamed: Vec::new(),
        writes: Default::default(),
    }
}

async fn until_complete(engine: &TorrentEngine, id: usize, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if engine.snapshot(id).is_some_and(|s| s.phase == TorrentPhase::Complete) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// The peer is found through the tracker alone, and a dead tracker listed
/// first does not hold the download up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tracker_finds_the_peer_and_a_dead_one_beside_it_does_no_harm() {
    let dir = scratch("found");
    let content = body(1, 300_000);
    let made = make_torrent(&dir.0.join("seed"), "Tracked", &[("t.bin", content.clone())]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let tracker = Tracker::start(0, seeder.addr, 1800).await;
    let dead = format!("http://127.0.0.1:{}/announce", free_port());

    let engine = engine(dir.0.join("state")).await;
    let out = dir.0.join("out");
    let id = engine.add(spec(made.bytes.clone(), out.clone(), vec![dead.clone(), tracker.url()])).await.unwrap();
    assert!(until_complete(&engine, id, Duration::from_secs(60)).await, "never finished through the tracker");
    assert_eq!(std::fs::read(out.join("t.bin")).unwrap(), content);
    let first = tracker.announces.lock().unwrap()[0].1.clone();
    assert!(first.contains("event=started"), "the first announce says it started: {first}");
    assert!(first.contains("info_hash="), "{first}");
    // How each answered (S10, Properties › Trackers): the one that answered
    // works, the dead one is failing.
    use voltget_torrent::engine::TrackerState;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list = engine.tracker_status(id).await;
        let state = |u: &str| list.iter().find(|t| t.url == u).map(|t| t.state);
        if state(&tracker.url()) == Some(TrackerState::Working) && state(&dead) == Some(TrackerState::Failing) {
            break;
        }
        assert!(Instant::now() < deadline, "tracker states never settled: {list:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    engine.shutdown().await;
}

/// Poll until `want` holds, or fail saying what the engine last reported.
async fn until(engine: &TorrentEngine, id: usize, what: &str, want: impl Fn(&TorrentSnapshot) -> bool) -> TorrentSnapshot {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last = None;
    while Instant::now() < deadline {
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

/// Resume, stressed: the engine is stopped and started again four times
/// part-way through one download, twice after holding the torrent (as the
/// Core stops one) and twice by shutting down with it running (as VoltGet
/// exits). Each time the torrent comes back from the engine's store, finds
/// the peer again through its tracker (given with the add, as a magnet's
/// trackers are), keeps what it had verified, and the file arrives whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn verified_pieces_survive_repeated_stops_and_restarts() {
    const MIB: u64 = 1024 * 1024;
    let dir = scratch("stress");
    let content = body(13, 10 * MIB as usize + 4_321);
    let made = make_torrent(&dir.0.join("seed"), "Stress", &[("stress.bin", content.clone())]).await.unwrap();
    // 2 MiB/s: about five seconds, so every stop lands part-way.
    let seeder = seed_with(made.bytes.clone(), &made.data_dir, SeedOptions { upload_bps: Some(2 * MIB as u32), ..Default::default() })
        .await
        .unwrap();
    let tracker = Tracker::start(0, seeder.addr, 1800).await;
    let (out, state) = (dir.0.join("out"), dir.0.join("state"));
    let add = || spec(made.bytes.clone(), out.clone(), vec![tracker.url()]);
    let total = content.len() as u64;
    let mut stopped_at = 0u64;
    for (round, held) in [true, false, true, false].into_iter().enumerate() {
        let engine = engine(state.clone()).await;
        let id = engine.add(add()).await.unwrap();
        let back = until(&engine, id, "running", |s| s.phase == TorrentPhase::Downloading).await;
        assert!(
            back.downloaded_bytes + 64 * 1024 >= stopped_at,
            "round {round}: {} verified after the restart, {stopped_at} before the stop",
            back.downloaded_bytes
        );
        // Progress is reported as libtorrent writes pieces out, in bursts of
        // up to a couple of megabytes: a third of the file is left as margin.
        let goal = (round as u64 + 1) * total / 6;
        let s = until(&engine, id, "part-way", |s| s.downloaded_bytes >= goal).await;
        assert!(s.downloaded_bytes < total, "round {round} finished before it could be stopped");
        if held {
            engine.hold(id).await.unwrap();
            until(&engine, id, "held", |s| s.phase == TorrentPhase::Paused).await;
        }
        stopped_at = engine.snapshot(id).unwrap().downloaded_bytes;
        eprintln!("STRESS round={round} held={held} back_with={} stopped_at={stopped_at} announces={}", back.downloaded_bytes, tracker.count());
        engine.shutdown().await;
    }
    let engine = engine(state.clone()).await;
    let id = engine.add(add()).await.unwrap();
    let done = until(&engine, id, "finished after the last restart", |s| s.phase == TorrentPhase::Complete).await;
    assert_eq!(done.downloaded_bytes, total);
    assert!(std::fs::read(out.join("stress.bin")).unwrap() == content, "whole, byte for byte");
    engine.shutdown().await;
}

/// MEASUREMENT (run by hand, `--ignored --nocapture`): how a tracker that
/// asks for its next announce in 0 seconds is treated, and how soon a
/// tracker that was down is announced to once it is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, run by hand"]
async fn tracker_behaviour_probe() {
    let dir = scratch("probe");
    let made = make_torrent(&dir.0.join("seed"), "Probe", &[("p.bin", body(2, 200_000))]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();

    // 1. interval 0.
    {
        let tracker = Tracker::start(0, seeder.addr, 0).await;
        let engine = engine(dir.0.join("state-zero")).await;
        let id = engine.add(spec(made.bytes.clone(), dir.0.join("out-zero"), vec![tracker.url()])).await.unwrap();
        let done = until_complete(&engine, id, Duration::from_secs(30)).await;
        let start = Instant::now();
        let before = tracker.count();
        tokio::time::sleep(Duration::from_secs(5)).await;
        let in_5s = tracker.count() - before;
        println!("PROBE interval=0 complete={done} announces_before={before} announces_in_next_5s={in_5s} ({:?})", start.elapsed());
        engine.shutdown().await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let after_shutdown = tracker.count();
        tokio::time::sleep(Duration::from_secs(2)).await;
        println!("PROBE interval=0 announces_in_2s_after_shutdown={}", tracker.count() - after_shutdown);
    }

    // 2. interval 1800 (a normal tracker), for comparison.
    {
        let tracker = Tracker::start(0, seeder.addr, 1800).await;
        let engine = engine(dir.0.join("state-normal")).await;
        let id = engine.add(spec(made.bytes.clone(), dir.0.join("out-normal"), vec![tracker.url()])).await.unwrap();
        let done = until_complete(&engine, id, Duration::from_secs(30)).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let lines: Vec<String> = tracker.announces.lock().unwrap().iter().map(|(_, l)| l.split("event=").nth(1).map(|e| e.split('&').next().unwrap_or("").to_string()).unwrap_or_else(|| "(none)".into())).collect();
        println!("PROBE interval=1800 complete={done} announces={} events={lines:?}", tracker.count());
        engine.shutdown().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        println!("PROBE interval=1800 announces_after_shutdown={}", tracker.count());
    }

    // 3. A tracker that is down at the start and back 3 s later.
    {
        let port = free_port();
        let url = format!("http://127.0.0.1:{port}/announce");
        let engine = engine(dir.0.join("state-back")).await;
        let started = Instant::now();
        let id = engine.add(spec(made.bytes.clone(), dir.0.join("out-back"), vec![url])).await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let tracker = Tracker::start(port, seeder.addr, 1800).await;
        let back = Instant::now();
        let done = until_complete(&engine, id, Duration::from_secs(120)).await;
        let first = tracker.announces.lock().unwrap().first().map(|(t, _)| t.duration_since(back));
        println!("PROBE back: tracker up {:?} after add; first announce {first:?} after it was up; complete={done} at {:?}", back.duration_since(started), started.elapsed());
        engine.shutdown().await;
    }
}

/// A tracker hears a torrent's life (S10): `started` first, `completed` once
/// it is whole (with what it downloaded), `stopped` when it is held. Private
/// trackers keep their users' ratios from these.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tracker_hears_started_completed_and_stopped() {
    let dir = scratch("events");
    let content = body(5, 400_000);
    let made = make_torrent(&dir.0.join("seed"), "Told", &[("t.bin", content.clone())]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let tracker = Tracker::start(0, seeder.addr, 1800).await;
    let engine = engine(dir.0.join("state")).await;
    let id = engine.add(spec(made.bytes.clone(), dir.0.join("out"), vec![tracker.url()])).await.unwrap();
    assert!(until_complete(&engine, id, Duration::from_secs(60)).await, "never finished");
    let lines = |tracker: &Tracker| tracker.announces.lock().unwrap().iter().map(|(_, l)| l.clone()).collect::<Vec<_>>();
    let saw = |tracker: &Tracker, event: &str| lines(tracker).iter().any(|l| l.contains(&format!("event={event}")));
    let deadline = Instant::now() + Duration::from_secs(30);
    while !saw(&tracker, "completed") {
        assert!(Instant::now() < deadline, "no completed announce: {:?}", lines(&tracker));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let all = lines(&tracker);
    assert!(all[0].contains("event=started"), "started comes first: {all:?}");
    let completed = all.iter().find(|l| l.contains("event=completed")).unwrap();
    assert!(completed.contains(&format!("downloaded={}", content.len())) || completed.contains("left=0"), "{completed}");
    engine.hold(id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !saw(&tracker, "stopped") {
        assert!(Instant::now() < deadline, "no stopped announce when held: {:?}", lines(&tracker));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    engine.shutdown().await;
}

/// The user's trackers (S10): a list given at the add replaces the torrent's
/// own, so a tracker the user took out is never asked; a list set later
/// replaces the running one, and "announce now" asks it at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_users_trackers_replace_the_torrents_own() {
    let dir = scratch("replace");
    let content = body(7, 300_000);
    let seeder_dir = dir.0.join("seed");
    // The torrent names its own tracker; both trackers know the seeder.
    let own_port = free_port();
    let own_url = format!("http://127.0.0.1:{own_port}/announce");
    let made = make_torrent_with(&seeder_dir, "Mine", &[("t.bin", content.clone())], vec![own_url.clone()]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let own = Tracker::start(own_port, seeder.addr, 1800).await;
    let users = Tracker::start(0, seeder.addr, 1800).await;

    let engine = engine(dir.0.join("state")).await;
    let mut add = spec(made.bytes.clone(), dir.0.join("out"), vec![users.url()]);
    add.replace_trackers = true;
    let id = engine.add(add).await.unwrap();
    assert!(until_complete(&engine, id, Duration::from_secs(60)).await, "never finished through the user's tracker");
    assert!(users.count() > 0, "the user's tracker was asked");
    assert_eq!(own.count(), 0, "the torrent's own tracker, taken out, was never asked");

    // Swapped while it runs, then announced now: only the new list is asked.
    engine.set_trackers(id, &[own.url()]).unwrap();
    engine.reannounce(id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while own.count() == 0 {
        assert!(Instant::now() < deadline, "announce now never reached the new tracker");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let users_then = users.count();
    let own_then = own.count();
    engine.reannounce(id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while own.count() == own_then {
        assert!(Instant::now() < deadline, "a second announce now never came");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(users.count(), users_then, "the replaced tracker is not asked any more");
    let list = engine.tracker_status(id).await;
    assert_eq!(list.iter().map(|t| t.url.as_str()).collect::<Vec<_>>(), vec![own.url().as_str()], "{list:?}");
    engine.shutdown().await;
}

/// A tracker that asks to be announced to every second is not obeyed (S10):
/// the session's minimum interval (five minutes) holds, so a misconfigured
/// or hostile tracker cannot make VoltGet hammer it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tracker_asking_for_one_second_intervals_is_not_obeyed() {
    let dir = scratch("clamp");
    let made = make_torrent(&dir.0.join("seed"), "Clamped", &[("t.bin", body(9, 200_000))]).await.unwrap();
    // The peer it names never answers, so the torrent stays incomplete and
    // only the interval would bring another announce.
    let nobody: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let tracker = Tracker::start(0, nobody, 1).await;
    let engine = engine(dir.0.join("state")).await;
    let id = engine.add(spec(made.bytes.clone(), dir.0.join("out"), vec![tracker.url()])).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while tracker.count() == 0 {
        assert!(Instant::now() < deadline, "never announced");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(8)).await;
    let lines: Vec<String> = tracker.announces.lock().unwrap().iter().map(|(_, l)| l.clone()).collect();
    assert_eq!(lines.len(), 1, "one announce in eight seconds, not one a second: {lines:?}");
    let list = engine.tracker_status(id).await;
    assert!(list.iter().all(|t| t.next_announce_secs.is_none_or(|s| s > 200)), "the next one is minutes away: {list:?}");
    engine.shutdown().await;
}

/// Probe (run by hand): when announces come to a tracker asking for 1 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn interval_probe() {
    let dir = scratch("clamp-probe");
    let made = make_torrent(&dir.0.join("seed"), "Probe", &[("t.bin", body(9, 200_000))]).await.unwrap();
    let nobody: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let tracker = Tracker::start(0, nobody, 1).await;
    let engine = engine(dir.0.join("state")).await;
    let start = Instant::now();
    let id = engine.add(spec(made.bytes.clone(), dir.0.join("out"), vec![tracker.url()])).await.unwrap();
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let next = engine.tracker_status(id).await.first().and_then(|t| t.next_announce_secs);
        let at: Vec<String> = tracker.announces.lock().unwrap().iter().map(|(t, l)| format!("{:.1}s {}", t.duration_since(start).as_secs_f32(), l.split("event=").nth(1).map(|e| e.split('&').next().unwrap_or("")).unwrap_or("-"))).collect();
        println!("PROBE t={:?} next={next:?} announces={at:?}", start.elapsed().as_secs());
    }
    engine.shutdown().await;
}

/// A peer that shakes hands, says it can send the metadata, and never does.
async fn silent_peer() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut theirs = [0u8; 68];
                if conn.read_exact(&mut theirs).await.is_err() {
                    return;
                }
                let mut ours = theirs;
                ours[20..28].copy_from_slice(&[0, 0, 0, 0, 0, 0x10, 0, 0]);
                ours[48..68].copy_from_slice(b"-XX0000-silentpeer01");
                let ext = b"d1:md11:ut_metadatai1ee13:metadata_sizei4096ee";
                let mut msg = ((ext.len() + 2) as u32).to_be_bytes().to_vec();
                msg.extend_from_slice(&[20, 0]);
                msg.extend_from_slice(ext);
                if conn.write_all(&ours).await.is_err() || conn.write_all(&msg).await.is_err() {
                    return;
                }
                // Hear its requests and answer none.
                let mut buf = [0u8; 4096];
                while matches!(conn.read(&mut buf).await, Ok(n) if n > 0) {}
            });
        }
    });
    (addr, task)
}

/// A magnet's metadata search says what it has found (S10): the peers it is
/// connected to and knows of, while none of them has sent the details.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metadata_search_says_which_peers_it_has_found() {
    use voltget_torrent::engine::MetadataSearch;
    let dir = scratch("search");
    let (peer, task) = silent_peer().await;
    let engine = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.0.join("state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        metadata_timeout: Duration::from_secs(8),
        ..Default::default()
    })
    .await
    .unwrap();
    let link = format!("magnet:?xt=urn:btih:{}&x.pe={peer}", "c0ffee".repeat(6) + "c0ff");
    let magnet = voltget_torrent::MagnetLink::parse(&link).unwrap();
    let seen = std::sync::Mutex::new(Vec::<MetadataSearch>::new());
    let r = engine.resolve_watching(&magnet, None, || false, |s| {
        seen.lock().unwrap().push(s);
        true
    }).await;
    assert!(matches!(r, Err(voltget_torrent::TorrentError::MetadataTimeout)), "{:?}", r.map(|_| ()));
    let seen = seen.into_inner().unwrap();
    assert!(seen.iter().any(|s| s.peers_connected >= 1 && s.peers_known >= 1), "the silent peer was reported connected: {seen:?}");
    assert!(seen.windows(2).all(|w| w[0] != w[1]), "told only on a change: {seen:?}");
    engine.shutdown().await;
    task.abort();
}

/// A private torrent (BEP 27) may find peers only through its trackers: it is
/// added with the DHT, peer exchange and local discovery off for it, besides
/// libtorrent's own checks; a public one may use all three.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_private_torrent_uses_no_dht_pex_or_local_discovery() {
    use voltget_torrent::engine::TorrentDiscovery;
    use voltget_torrent::testing::write_v1_with;
    let dir = scratch("private");
    let content = body(11, 100_000);
    let files = [(vec!["p.bin".to_string()], content.as_slice())];
    let private = write_v1_with("Private", &files, true, &[], true);
    let public = write_v1_with("Public", &files, true, &[], false);
    assert!(voltget_torrent::TorrentInfo::from_bytes(&private).unwrap().private, "the fixture is private");
    let engine = engine(dir.0.join("state")).await;
    let mut p = spec(private, dir.0.join("out-p"), Vec::new());
    p.paused = true;
    let mut q = spec(public, dir.0.join("out-q"), Vec::new());
    q.paused = true;
    let (p, q) = (engine.add(p).await.unwrap(), engine.add(q).await.unwrap());
    assert_eq!(engine.discovery(p), Some(TorrentDiscovery { dht: false, pex: false, lsd: false }));
    assert_eq!(engine.discovery(q), Some(TorrentDiscovery { dht: true, pex: true, lsd: true }));
    engine.shutdown().await;
}
