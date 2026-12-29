// SPDX-License-Identifier: AGPL-3.0-only
//! ENG-087: a `.torrent` the browser hands over goes on to the torrent flow
//! once it has downloaded: the Core says so (`CoreEvent::TorrentCaptured`)
//! for a real torrent from a browser hand-off, and for nothing else. The
//! shell side (the Torrent window opening) is the real-browser e2e, pending.
//!
//! A link from the browser may never reach this computer, so the origins bind
//! to one of the machine's own LAN addresses, as `media_analysis` does. A
//! machine without one fails this test: it is not skipped.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadSource, DownloadSourceKind, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::NetInterface;
use voltget_testserver::{Behaviour, TestOrigin};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An adapter the Core would use by default, with a LAN IPv4 address.
fn lan_adapter() -> NetInterface {
    voltget_core::interfaces::enumerate()
        .expect("adapters can be listed")
        .into_iter()
        .find(|i| i.eligible_by_default() && i.primary_ipv4().is_some_and(|a| !a.is_loopback() && !a.is_link_local()))
        .expect("this test needs a non-loopback IPv4 adapter to serve the torrent from")
}

async fn origin(adapter: &NetInterface, body: Vec<u8>) -> TestOrigin {
    let ip = adapter.primary_ipv4().unwrap();
    TestOrigin::start_on(format!("{ip}:0").parse().unwrap(), Behaviour::serving(bytes::Bytes::from(body))).await.unwrap()
}

/// A single-file torrent, as a tracker site serves it.
fn torrent_bytes() -> Vec<u8> {
    let mut b = b"d8:announce17:http://t.example/4:infod6:lengthi16384e4:name8:file.bin12:piece lengthi16384e6:pieces20:".to_vec();
    b.extend_from_slice(&[0xAB; 20]);
    b.extend_from_slice(b"ee");
    b
}

fn request(url: String, name: &str, browser: bool, mime: Option<&str>) -> CreateDownloadRequest {
    let mut req = CreateDownloadRequest::new(url, "");
    req.file_name = Some(name.into());
    req.mime_hint = mime.map(str::to_string);
    if browser {
        req.source = Some(DownloadSource { kind: DownloadSourceKind::BrowserHandoff, browser: Some("Edge".into()), private: false });
    }
    req
}

async fn completed(core: &VoltGetCore, id: DownloadId) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed {
            return;
        }
        assert!(Instant::now() < deadline, "never completed: {s:?}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_from_the_browser_goes_on_to_the_torrent_flow_and_nothing_else_does() {
    let dir = Dir(std::env::temp_dir().join(format!("voltget-torrent-capture-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let adapter = lan_adapter();
    let torrent = origin(&adapter, torrent_bytes()).await;
    let html = origin(&adapter, b"<!doctype html><title>Login required</title>".to_vec()).await;
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter]);
    cfg.network_probe = Some(Arc::new(|| true));
    cfg.schedule_ticks = false;
    let core = VoltGetCore::start(cfg).await.unwrap();
    let mut events = core.subscribe_events();

    // Clicked in the browser: a real torrent, by name and by type.
    let by_name = core.create_download(request(format!("{}?a", torrent.file_url()), "ubuntu.torrent", true, None)).await.unwrap();
    let by_type = core.create_download(request(format!("{}?b", torrent.file_url()), "download.php", true, Some("application/x-bittorrent"))).await.unwrap();
    // Not to be opened: a site's login page saved as .torrent; a .torrent
    // added in VoltGet itself (the user chose to download the file).
    let page = core.create_download(request(html.file_url(), "fake.torrent", true, None)).await.unwrap();
    let added = core.create_download(request(format!("{}?c", torrent.file_url()), "kept.torrent", false, None)).await.unwrap();
    for id in [by_name, by_type, page, added] {
        completed(&core, id).await;
    }
    let mut captured = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(CoreEvent::TorrentCaptured { id, path })) => captured.push((id, path)),
            Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) | Err(_) => {}
            Ok(Err(e)) => panic!("{e}"),
        }
    }
    captured.sort();
    let ids: Vec<DownloadId> = captured.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, vec![by_name, by_type], "only the browser's real torrents: {captured:?}");
    for (id, path) in &captured {
        assert_eq!(std::fs::read(path).unwrap(), torrent_bytes(), "{id:?}: the downloaded file");
        assert_eq!(core.get_download(*id).await.unwrap().summary.state, DownloadState::Completed, "the download stays as it is");
    }
    core.shutdown().await.unwrap();
}
