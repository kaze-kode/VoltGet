// SPDX-License-Identifier: AGPL-3.0-only
//! A download given no name, that the origin redirects, is saved under the
//! name of where it landed: the name the Add window's probe shows, and the
//! one a browser would use. Before, the Add window showed `7z2408-x64.exe`
//! for a SourceForge `…/download` link while a download created without a
//! name (the CLI, a batch, the local API) was saved as `download`, with no
//! extension (found by the Final Proof Pack's public corpus: g17, g18).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, Route, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(941),
        ipv6_if_index: 941,
        name: "Ethernet".into(),
        description: "synthetic loopback adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("voltget-redirect-names-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        let core = VoltGetCore::start(cfg).await.unwrap();
        Self { core, dir }
    }

    async fn finish(&self, id: DownloadId) -> voltget_app_api::DownloadDetails {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let d = self.core.get_download(id).await.unwrap();
            if d.summary.state.is_terminal() {
                assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
                return d;
            }
            assert!(Instant::now() < deadline, "did not finish");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

/// An origin serving its file at every path but the redirecting ones.
async fn origin(redirects: &[(&str, &str)], disposition: Option<&str>) -> TestOrigin {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(256 * 1024));
    b.content_disposition = disposition.map(str::to_string);
    let o = TestOrigin::start(b).await.unwrap();
    let routes: Vec<Route> = redirects.iter().map(|(from, to)| Route::redirect(*from, o.url(to))).collect();
    o.set(move |b| b.routes = routes.clone());
    o
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redirected_download_is_named_by_where_it_landed() {
    let h = Harness::start().await;
    for (path, to, want) in [
        ("/projects/sevenzip/files/7z2408-x64.exe/download", "/pub/7z2408-x64.exe", "7z2408-x64.exe"),
        ("/stub", "/pub/Firefox%20Installer.exe", "Firefox Installer.exe"),
        // An opaque object id does not replace a real name.
        ("/files/report.pdf", "/objects/9f8e7d6c", "report.pdf"),
    ] {
        let o = origin(&[(path, to)], None).await;
        let url = o.url(path);
        let probed = h.core.probe_url(&url).await.unwrap();
        let id = h.core.create_download(CreateDownloadRequest::new(url.clone(), "")).await.unwrap();
        let d = h.finish(id).await;
        assert_eq!(d.summary.file_name, want, "{path}: saved name");
        assert_eq!(probed.file_name, want, "{path}: the Add window and the download disagree");
        assert_eq!(std::fs::read(&d.summary.destination).unwrap(), o.body(), "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_origins_name_and_the_users_name_still_win() {
    let h = Harness::start().await;
    let o = origin(&[("/download", "/pub/setup.exe")], Some("attachment; filename=\"Real Name.exe\"")).await;
    let id = h.core.create_download(CreateDownloadRequest::new(o.url("/download"), "")).await.unwrap();
    assert_eq!(h.finish(id).await.summary.file_name, "Real Name.exe", "Content-Disposition comes first");

    let o = origin(&[("/download", "/pub/setup.exe")], None).await;
    let mut req = CreateDownloadRequest::new(o.url("/download"), "");
    req.file_name = Some("mine.bin".into());
    let id = h.core.create_download(req).await.unwrap();
    assert_eq!(h.finish(id).await.summary.file_name, "mine.bin", "a name the user gave is kept");

    // No redirect: the address's own name.
    let o = origin(&[], None).await;
    let id = h.core.create_download(CreateDownloadRequest::new(o.url("/a/file.zip"), "")).await.unwrap();
    assert_eq!(h.finish(id).await.summary.file_name, "file.zip");
}
