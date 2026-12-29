// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent-wide policies at the Core (Torrent program S11): kept in the
//! settings, applied by the engine from its first connection, changed live
//! without a connection made under the old policy carrying on, and kept over
//! a restart.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, TorrentEncryption, TorrentRequest, VoltGetCore};
use voltget_torrent::testing::{make_single_file_torrent, seed};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-tpolicy-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn body(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(61).wrapping_add(seed)).collect()
}

async fn start(dir: &Path, peers: Vec<SocketAddr>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = peers;
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    VoltGetCore::start(cfg).await.unwrap()
}

async fn add(core: &VoltGetCore, torrent: &[u8]) -> DownloadId {
    let info = voltget_torrent::TorrentInfo::from_bytes(torrent).unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", info.info_hash), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(torrent.to_vec()), files: None });
    core.create_download(req).await.unwrap()
}

/// Nothing at all arrives for `secs` seconds.
async fn nothing_for(core: &VoltGetCore, id: DownloadId, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        let s = core.get_download(id).await.unwrap().summary;
        assert_eq!(s.downloaded_bytes, 0, "bytes arrived from a peer that cannot encrypt: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn until_complete(core: &VoltGetCore, id: DownloadId) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed {
            return s;
        }
        assert!(Instant::now() < deadline, "never complete: {:?} {:?}", s.state, s.error.as_ref().map(|e| e.code));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// S11 row 6: "Require" is kept in the settings and is what the engine
/// applies from its first connection: a torrent whose only peer cannot
/// encrypt gets nothing. Turned to "Allow" live, the engine starts again with
/// it and the torrent finishes. "Require" again, then a restart: still
/// "Require".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_encryption_policy_is_applied_changed_live_and_kept_over_a_restart() {
    let dir = scratch("encryption");
    let content = body(1, 900_007);
    let made = make_single_file_torrent(&dir.0.join("seed"), "a.bin", &content).await.unwrap();
    // The only peer speaks the plain protocol (it cannot encrypt).
    let plain = seed(made.bytes.clone(), &made.data_dir).await.unwrap();
    let core = start(&dir.0, vec![plain.addr]).await;
    assert_eq!(core.settings().await.torrent_encryption, TorrentEncryption::Allow, "allow by default");
    core.set_torrent_encryption(TorrentEncryption::Require).await.unwrap();
    let id = add(&core, &made.bytes).await;
    nothing_for(&core, id, 5).await;
    assert_eq!(core.torrent_encryption_applied().await, Some(TorrentEncryption::Require), "what the engine applies");

    core.set_torrent_encryption(TorrentEncryption::Allow).await.unwrap();
    assert_eq!(core.torrent_encryption_applied().await, Some(TorrentEncryption::Allow), "applied live (a new engine)");
    let s = until_complete(&core, id).await;
    assert!(std::fs::read(&s.destination).unwrap() == content, "exact");

    core.set_torrent_encryption(TorrentEncryption::Require).await.unwrap();
    core.shutdown().await.unwrap();
    let core = start(&dir.0, vec![plain.addr]).await;
    assert_eq!(core.settings().await.torrent_encryption, TorrentEncryption::Require, "kept over a restart");
    let other = body(2, 500_009);
    let made2 = make_single_file_torrent(&dir.0.join("seed2"), "b.bin", &other).await.unwrap();
    let plain2 = seed(made2.bytes.clone(), &made2.data_dir).await.unwrap();
    drop(plain);
    core.shutdown().await.unwrap();
    let core = start(&dir.0, vec![plain2.addr]).await;
    let id2 = add(&core, &made2.bytes).await;
    nothing_for(&core, id2, 5).await;
    assert_eq!(core.torrent_encryption_applied().await, Some(TorrentEncryption::Require));
    core.shutdown().await.unwrap();
}

/// A VoltGet engine seeding `torrent` from `data`, listening on every loopback
/// address, and its port.
async fn engine_seed(dir: &Path, torrent: &bytes::Bytes, data: &Path) -> (voltget_torrent::engine::TorrentEngine, u16) {
    use voltget_torrent::engine::{AddSpec, TorrentEngine, TorrentEngineConfig, TorrentPhase};
    let e = TorrentEngine::start(TorrentEngineConfig {
        state_dir: dir.join("seed-state"),
        dht: false,
        local_discovery: false,
        disable_trackers: true,
        local_test_swarm: true,
        ..Default::default()
    })
    .await
    .unwrap();
    let id = e.add(AddSpec { torrent_bytes: torrent.clone(), output_dir: data.to_path_buf(), ..Default::default() }).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while e.snapshot(id).map(|s| s.phase) != Some(TorrentPhase::Complete) {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let port = e.listen_addr().unwrap().port();
    (e, port)
}

/// S11 row 7: the IP filter is read from a list (lines it cannot read are
/// counted, not fatal), in force from the engine's first connection, kept
/// over a restart, fails closed when what was kept cannot be read, and can
/// be turned off. A list with no rule at all is refused, leaving the filter
/// as it was. The blocked address stands in front of the seed as a relay that
/// counts every connection made to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ip_filter_is_applied_kept_over_a_restart_and_fails_closed() {
    use voltget_app_api::ErrorCode;
    let dir = scratch("ipfilter");
    let content = body(3, 700_001);
    let made = make_single_file_torrent(&dir.0.join("seed"), "c.bin", &content).await.unwrap();
    let (seed_engine, port) = engine_seed(&dir.0, &made.bytes, &made.data_dir).await;
    // Other hosts: relays on other loopback addresses in front of the seed
    // (libtorrent listens only on addresses an adapter has).
    let relay = voltget_testserver::TcpRelay::start_on("127.0.0.2:0".parse().unwrap(), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let allowed = voltget_testserver::TcpRelay::start_on("127.0.0.3:0".parse().unwrap(), SocketAddr::from(([127, 0, 0, 1], port))).await.unwrap();
    let peers = vec![relay.addr, allowed.addr];

    let core = start(&dir.0, peers.clone()).await;
    assert!(core.set_torrent_ip_filter(Some("nothing here\nnor here\n".into())).await.is_err(), "a list with no rule is refused");
    assert_eq!(core.torrent_ip_filter().await, None, "and leaves the filter as it was");
    let info = core.set_torrent_ip_filter(Some("# blocked\n127.0.0.2\nnot an address\n".into())).await.unwrap().unwrap();
    assert_eq!((info.rules, info.rejected, info.ranges), (1, 1, 1));
    let id = add(&core, &made.bytes).await;
    let s = until_complete(&core, id).await;
    assert!(std::fs::read(&s.destination).unwrap() == content);
    assert_eq!(relay.connections().len(), 0, "the blocked address was connected");
    assert_eq!(core.torrent_ip_filter_applied().await, Some(1));
    core.shutdown().await.unwrap();

    // Kept over a restart, in force from the engine's first connection.
    let other = body(4, 500_003);
    let made2 = make_single_file_torrent(&dir.0.join("seed2"), "d.bin", &other).await.unwrap();
    let (seed2, port2) = engine_seed(&dir.0.join("s2"), &made2.bytes, &made2.data_dir).await;
    let relay2 = voltget_testserver::TcpRelay::start_on("127.0.0.2:0".parse().unwrap(), SocketAddr::from(([127, 0, 0, 1], port2))).await.unwrap();
    let allowed2 = voltget_testserver::TcpRelay::start_on("127.0.0.3:0".parse().unwrap(), SocketAddr::from(([127, 0, 0, 1], port2))).await.unwrap();
    let core = start(&dir.0, vec![relay2.addr, allowed2.addr]).await;
    assert_eq!(core.torrent_ip_filter().await, Some(info), "kept over a restart");
    let id2 = add(&core, &made2.bytes).await;
    until_complete(&core, id2).await;
    assert_eq!(relay2.connections().len(), 0, "after a restart the blocked address was connected");
    core.shutdown().await.unwrap();

    // What was kept is damaged: torrents stay stopped rather than run unfiltered.
    let kept = dir.0.join("state").join("torrent-ipfilter.bin");
    let mut b = std::fs::read(&kept).unwrap();
    let mid = b.len() / 2;
    b[mid] ^= 0x55;
    std::fs::write(&kept, &b).unwrap();
    let third = body(5, 300_007);
    let made3 = make_single_file_torrent(&dir.0.join("seed3"), "e.bin", &third).await.unwrap();
    let (seed3, port3) = engine_seed(&dir.0.join("s3"), &made3.bytes, &made3.data_dir).await;
    let relay3 = voltget_testserver::TcpRelay::start_on("127.0.0.2:0".parse().unwrap(), SocketAddr::from(([127, 0, 0, 1], port3))).await.unwrap();
    let allowed3 = voltget_testserver::TcpRelay::start_on("127.0.0.3:0".parse().unwrap(), SocketAddr::from(([127, 0, 0, 1], port3))).await.unwrap();
    let core = start(&dir.0, vec![relay3.addr, allowed3.addr]).await;
    let id3 = add(&core, &made3.bytes).await;
    // The engine refuses to start: the torrent fails with the engine's code
    // (and may be queued again to retry, which fails the same way); for a
    // while nothing at all is fetched or connected. A retry is dispatched
    // through Probing before the engine refuses it again
    // (`power.rs`, ENG-089): that is the attempt being made, not the torrent
    // running. Running is Downloading or anything after it, a byte fetched,
    // or a peer connected.
    let not_running = |state| matches!(state, DownloadState::Failed | DownloadState::Queued | DownloadState::Probing);
    let (mut failed_once, until) = (false, Instant::now() + Duration::from_secs(8));
    while Instant::now() < until {
        let s = core.get_download(id3).await.unwrap().summary;
        failed_once |= s.error.as_ref().map(|e| e.code) == Some(ErrorCode::TorrentEngineFailed);
        assert!(not_running(s.state), "a torrent ran with the IP filter unreadable: {:?}", s.state);
        assert_eq!(s.downloaded_bytes, 0);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(failed_once, "it said why");
    assert_eq!(relay3.connections().len(), 0);
    // What comes next acts on a settled torrent: an attempt still being
    // dispatched is waited out (it fails as every other did), never resumed.
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let s = core.get_download(id3).await.unwrap().summary;
        assert!(not_running(s.state), "a torrent ran with the IP filter unreadable: {:?}", s.state);
        if matches!(s.state, DownloadState::Failed | DownloadState::Queued) {
            break;
        }
        assert!(Instant::now() < until, "a retry never settled: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Turned off: it runs, and the address is no longer blocked.
    assert_eq!(core.set_torrent_ip_filter(None).await.unwrap(), None);
    assert!(!kept.exists(), "the kept list is gone");
    // Started by hand, unless a queued retry was dispatched first, between
    // reading the state and acting on it: then that attempt is the one that
    // runs, with the filter already off.
    let asked = match core.get_download(id3).await.unwrap().summary.state {
        DownloadState::Queued => core.start_download(id3).await,
        _ => core.resume(id3).await,
    };
    if let Err(e) = asked {
        assert!(
            matches!(e, voltget_app_api::CoreApiError::InvalidTransition { state: DownloadState::Probing | DownloadState::Downloading | DownloadState::Verifying | DownloadState::Completed, .. }),
            "{e:?}"
        );
    }
    let s = until_complete(&core, id3).await;
    assert!(std::fs::read(&s.destination).unwrap() == third);
    core.shutdown().await.unwrap();
    for e in [seed_engine, seed2, seed3] {
        e.shutdown().await;
    }
}
