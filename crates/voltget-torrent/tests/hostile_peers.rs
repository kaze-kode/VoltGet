// SPDX-License-Identifier: AGPL-3.0-only
//! Hostile input from the swarm (Torrent program S15; prep/12 layer 4 and the
//! tracker-response corpus).
//!
//! * A peer can only serve metadata that hashes to the link's info hash, so
//!   the hostile case is a torrent made hostile by whoever published it: files
//!   that would leave their folder, Windows device names, two files Windows
//!   would merge. libtorrent reads such a torrent (it sanitizes paths its own
//!   way); VoltGet's reader must refuse the metadata before anything is created
//!   (HM-01…HM-03).
//! * A tracker that answers with garbage, a huge peer list, a failure reason
//!   full of control characters, or redirects to itself must not stop a
//!   download that has a good peer, nor crash anything; what it said reaches
//!   the tracker list bounded and printable (HT-01).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
use voltget_torrent::testing::write_v1;
use voltget_torrent::{MagnetLink, TorrentError};
use voltget_torrent_lt::{LtAdd, LtConfig, LtSession};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-hostile-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

/// A peer on 127.0.0.1 that has `torrent`'s metadata (no data): it answers a
/// metadata request, as any peer of a torrent does.
async fn peer_with_metadata(torrent: &[u8], dir: &Path) -> (LtSession, SocketAddr) {
    let s = LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))],
        outgoing: vec![IpAddr::from(Ipv4Addr::LOCALHOST)],
        multiple_connections_per_ip: true,
        utp: true,
        ..Default::default()
    })
    .unwrap();
    std::fs::create_dir_all(dir).unwrap();
    let id = s.add(LtAdd { torrent: Some(torrent), save_path: Some(dir), ..Default::default() }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !s.status(id).is_some_and(|st| st.has_metadata) || s.listen_port().is_none() {
        assert!(Instant::now() < deadline, "the peer never loaded the torrent");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let port = s.listen_port().unwrap();
    (s, SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

async fn engine(state: &Path, trackers: bool, peers: Vec<SocketAddr>) -> TorrentEngine {
    TorrentEngine::start(TorrentEngineConfig {
        state_dir: state.to_path_buf(),
        dht: false,
        local_discovery: false,
        disable_trackers: !trackers,
        initial_peers: peers,
        local_test_swarm: true,
        metadata_timeout: Duration::from_secs(20),
        ..Default::default()
    })
    .await
    .unwrap()
}

/// Every file under `dir`, recursively.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files_under(&p));
        } else {
            out.push(p);
        }
    }
    out
}

/// The search for `torrent`'s metadata, from a peer that has it, ends in a
/// refusal (not a time-out: the metadata came and was read) and nothing of the
/// torrent's files exists anywhere under the test's folder.
async fn metadata_is_refused(tag: &str, torrent: bytes::Bytes, hostile_name: &str) {
    let dir = scratch(tag);
    let info_hash = {
        // libtorrent's reading of it: the identity the link names.
        let p = voltget_torrent_lt::parse_torrent(&torrent).expect("libtorrent reads the hostile torrent");
        hex(&p.identities.0.expect("a v1 torrent"))
    };
    let (_peer, at) = peer_with_metadata(&torrent, &dir.0.join("peer")).await;
    let e = engine(&dir.0.join("leech"), false, Vec::new()).await;
    let magnet = MagnetLink::parse(&format!("magnet:?xt=urn:btih:{info_hash}&x.pe={at}")).unwrap();
    let r = e.resolve(&magnet, || false).await;
    match &r {
        Err(TorrentError::MetadataTimeout) => panic!("{tag}: the metadata never came (the fixture is wrong, not a refusal)"),
        Err(_) => {}
        Ok(r) => panic!("{tag}: hostile metadata was accepted: {:?}", r.info.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>()),
    }
    e.shutdown().await;
    let leaked: Vec<PathBuf> = files_under(&dir.0)
        .into_iter()
        .filter(|p| !p.starts_with(dir.0.join("peer")))
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().contains(hostile_name)))
        .collect();
    assert!(leaked.is_empty(), "{tag}: a file of the refused torrent was created: {leaked:?}");
    // Nor above the test's own folder.
    assert!(!dir.0.parent().unwrap().join(hostile_name).exists(), "{tag}: a file was written outside");
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// HM-01: a torrent whose file would leave its folder (`../`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metadata_with_a_path_out_of_its_folder_is_refused_and_nothing_is_created() {
    let data = vec![7u8; 40_000];
    let t = write_v1("Pack", &[(vec!["..".into(), "s15-escaped.bin".into()], &data), (vec!["ok.bin".into()], &data)], false, &[]);
    metadata_is_refused("dotdot", t, "s15-escaped").await;
}

/// HM-02: a torrent with a Windows device name for a file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metadata_naming_a_windows_device_is_refused_and_nothing_is_created() {
    let data = vec![9u8; 40_000];
    let t = write_v1("Pack", &[(vec!["CON.txt".into()], &data), (vec!["ok.bin".into()], &data)], false, &[]);
    metadata_is_refused("device", t, "CON").await;
}

/// HM-03: two files Windows would store as one (they differ only in case).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metadata_with_two_files_windows_would_merge_is_refused_and_nothing_is_created() {
    let data = vec![3u8; 40_000];
    let t = write_v1("Pack", &[(vec!["s15-Twin.bin".into()], &data), (vec!["s15-twin.bin".into()], &data)], false, &[]);
    metadata_is_refused("twins", t, "s15-").await;
}

/// HM-04 (S15, from the differential review of libtorrent's reader): an old
/// BitComet torrent, whose padding files are named `_____padding_file_…`
/// rather than marked, is added and downloads: VoltGet reads those files as
/// padding, as libtorrent does (before, the engine's own reading differed and
/// the torrent was refused at once); no padding file is created.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_bitcomet_torrent_with_named_padding_files_downloads() {
    let dir = scratch("bitcomet");
    let pad = "_____padding_file_0_if you see this file, please update to BitComet 0.85 or above____";
    let a: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    let b: Vec<u8> = (0..5_000u32).map(|i| (i % 241) as u8).collect();
    let zeros = vec![0u8; 49_152 - 40_000];
    let torrent = write_v1("Old", &[(vec!["a.bin".into()], &a), (vec![pad.into()], &zeros), (vec!["b.bin".into()], &b)], false, &[]);
    let data = dir.0.join("seed-data");
    std::fs::create_dir_all(data.join("Old")).unwrap();
    std::fs::write(data.join("Old").join("a.bin"), &a).unwrap();
    std::fs::write(data.join("Old").join("b.bin"), &b).unwrap();
    let seed = LtSession::start(&LtConfig {
        listen: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))],
        outgoing: vec![IpAddr::from(Ipv4Addr::LOCALHOST)],
        multiple_connections_per_ip: true,
        utp: true,
        ..Default::default()
    })
    .unwrap();
    let sid = seed.add(LtAdd { torrent: Some(&torrent), save_path: Some(&data), ..Default::default() }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !seed.status(sid).is_some_and(|st| st.seeding) {
        assert!(Instant::now() < deadline, "the seed never finished checking: {:?}", seed.status(sid).map(|s| s.total_wanted_done));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let at = SocketAddr::from((Ipv4Addr::LOCALHOST, seed.listen_port().unwrap()));
    let e = engine(&dir.0.join("leech"), false, vec![at]).await;
    let out = dir.0.join("out");
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: out.clone(), ..Default::default() }).await.expect("an old BitComet torrent is accepted");
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "never complete: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(std::fs::read(out.join("a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(out.join("b.bin")).unwrap(), b);
    assert!(!out.join(pad).exists(), "a padding file was written");
    e.shutdown().await;
}

/// A tracker that answers each announce with the next of `answers` (the last
/// one again once they run out): raw HTTP responses.
async fn hostile_tracker(answers: Vec<Vec<u8>>) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener.accept().await else { return };
            let n = c.fetch_add(1, Ordering::SeqCst);
            let answer = answers[n.min(answers.len() - 1)].clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 2048];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = conn.write_all(&answer).await;
                let _ = conn.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}/announce"), count, task)
}

fn http(body: &[u8]) -> Vec<u8> {
    let mut v = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
    v.extend_from_slice(body);
    v
}

/// HT-01: garbage, a huge peer list, a failure reason full of control
/// characters (and long), a redirect to itself: the download still completes
/// from its good peer, exact; the engine answers throughout; what the tracker
/// said reaches the tracker list bounded and without control characters.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hostile_tracker_harms_nothing_and_what_it_says_is_shown_safely() {
    use voltget_torrent::testing::{make_torrent_with, seed};
    let dir = scratch("tracker");
    // 100 000 unreachable peers (port 1 on a documentation range), compact.
    let mut huge = b"d8:intervali30e5:peers600000:".to_vec();
    for i in 0..100_000u32 {
        huge.extend_from_slice(&[192, 0, 2, (i % 250) as u8, 0, 1]);
    }
    huge.push(b'e');
    // A failure reason never reaches the list (the shim shows libtorrent's own
    // error for a failing tracker); a working tracker's warning does. Last,
    // and given from then on: a good answer with a hostile warning.
    let text = "S15MARK\u{1b}[31m\u{7}\u{202e}tracker\r\n\t".repeat(500);
    let mut reason = b"d8:intervali1800e5:peers0:15:warning message".to_vec();
    reason.extend_from_slice(format!("{}:{}e", text.len(), text).as_bytes());
    let (url, count, _t) = hostile_tracker(vec![
        http(b"<html>not bencode</html>"),
        http(&huge),
        b"HTTP/1.1 302 Found\r\nLocation: /announce\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        // Last, and given from then on: what the tracker list shows.
        http(&reason),
    ])
    .await;
    let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let made = make_torrent_with(&dir.0.join("seed"), "with a bad tracker", &[("f.bin", content.clone())], vec![url.clone()]).await.unwrap();
    let seeder = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let e = engine(&dir.0.join("leech"), true, vec![seeder.addr]).await;
    let out = dir.0.join("out");
    let id = e.add(AddSpec { torrent_bytes: made.bytes.clone(), output_dir: out.clone(), trackers: vec![url.clone()], ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline, "never complete: {:?}", e.snapshot(id));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(std::fs::read(out.join("f.bin")).unwrap(), content, "exact");
    // Every answer given at least once (announce now, until it has).
    let deadline = Instant::now() + Duration::from_secs(60);
    while count.load(Ordering::SeqCst) < 4 {
        assert!(Instant::now() < deadline, "the tracker was asked {} times", count.load(Ordering::SeqCst));
        let _ = e.reannounce(id);
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // After the failure reason, what the list shows is bounded and printable.
    let mut seen = Vec::new();
    for _ in 0..40 {
        for t in e.tracker_status(id).await {
            if let Some(m) = t.message {
                seen.push(m);
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let distinct: std::collections::BTreeSet<&String> = seen.iter().collect();
    println!("HT-01 messages seen: {} ({} distinct): {:?}", seen.len(), distinct.len(), distinct.iter().map(|m| m.chars().take(80).collect::<String>()).collect::<Vec<_>>());
    assert!(seen.iter().any(|m| m.contains("S15MARK")), "the tracker's warning never reached the tracker list: {distinct:?}");
    for m in &seen {
        assert!(m.chars().count() <= 512, "an unbounded tracker message ({} chars)", m.chars().count());
        assert!(!m.chars().any(|c| c.is_control() || ('\u{202a}'..='\u{202e}').contains(&c) || ('\u{2066}'..='\u{2069}').contains(&c)), "a control or bidi character in a tracker message: {m:?}");
    }
    // The engine still answers.
    assert!(e.snapshot(id).is_some());
    e.shutdown().await;
}
