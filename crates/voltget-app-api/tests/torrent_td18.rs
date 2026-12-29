// SPDX-License-Identifier: AGPL-3.0-only
//! TD-18 at the Core (Torrent program S13): the details say, per tracker and
//! in the list's order, whether a SOCKS5 proxy can carry it — the engine's own
//! rule (`voltget_torrent::strict::proxyable_tracker`: http or https with a
//! host; a UDP tracker never goes through the proxy) — so the window never
//! re-derives it. The addresses themselves stay masked.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, InterfaceSource, TorrentRequest, VoltGetCore};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config(dir: &Path) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    cfg
}

const KEY: &str = "f0e1d2c3b4a5968778695a4b";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_details_say_which_trackers_the_proxy_can_carry_by_the_engines_rule() {
    let d = std::env::temp_dir().join(format!("voltget-td18-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let dir = Dir(d);
    let trackers: Vec<String> = vec![
        "http://127.0.0.1:9/announce".into(),
        "udp://127.0.0.1:9/announce".into(),
        format!("https://tracker.example/announce/{KEY}"),
        "wss://tracker.example/announce".into(),
    ];
    let content = vec![7u8; 40_000];
    let bytes = voltget_torrent::testing::write_v1("td18.bin", &[(vec!["td18.bin".into()], content.as_slice())], true, &trackers);
    let want: Vec<bool> = trackers.iter().map(|t| voltget_torrent::strict::proxyable_tracker(t)).collect();
    assert_eq!(want, vec![true, false, true, false], "the engine's rule, as this test reads it");

    let core = VoltGetCore::start(config(&dir.0)).await.unwrap();
    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}", voltget_torrent::TorrentInfo::from_bytes(&bytes).unwrap().info_hash), dir.0.join("got").to_string_lossy().into_owned());
    req.torrent = Some(TorrentRequest { torrent_file: Some(bytes.to_vec()), files: None });
    let id = core.create_download(req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let t = loop {
        if let Some(t) = core.get_download(id).await.and_then(|d| d.torrent) {
            if !t.trackers.is_empty() {
                break t;
            }
        }
        assert!(Instant::now() < deadline, "no torrent details");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(t.trackers.len(), trackers.len(), "{:?}", t.trackers);
    assert_eq!(t.trackers_proxyable, want, "one answer per tracker, in order, from the engine's rule");
    assert!(t.trackers.iter().all(|u| !u.contains(KEY)), "addresses stay masked: {:?}", t.trackers);
    core.shutdown().await.unwrap();
}
