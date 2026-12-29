// SPDX-License-Identifier: AGPL-3.0-only
//! A download never lands on a file that already exists, and the Add window's
//! probe reports what the origin actually said.
//!
//! The writer opens its destination without truncating (that is what makes
//! resume work), so a second download pointed at `report.pdf` would write
//! over the finished one in place. These tests prove the Core picks
//! `report (1).pdf` instead — at creation, and again when the origin
//! suggests a name that is taken.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, ProxyInput, ProxyKind, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(921),
        ipv6_if_index: 921,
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
        let dir = std::env::temp_dir().join(format!(
            "voltget-dup-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        let core = VoltGetCore::start(cfg).await.unwrap();
        Self { core, dir }
    }

    fn downloads(&self) -> PathBuf {
        self.dir.join("downloads")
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

fn file_name(d: &voltget_app_api::DownloadDetails) -> String {
    d.summary.file_name.clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_file_is_never_overwritten_by_a_second_download() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    // The user's own file, already there under the name the URL gives.
    let existing = h.downloads().join("file");
    std::fs::write(&existing, b"the user's document").unwrap();

    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let d = h.finish(id).await;
    assert_eq!(file_name(&d), "file (1)", "the new download is numbered, not written over the old file");
    assert_eq!(std::fs::read(&existing).unwrap(), b"the user's document", "the existing file is untouched");
    assert_eq!(std::fs::read(h.downloads().join("file (1)")).unwrap(), origin.body());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_downloads_of_one_url_never_share_a_file() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.start_immediately = false;
    // Both queued before either has written anything to disk.
    let a = h.core.create_download(req.clone()).await.unwrap();
    let b = h.core.create_download(req).await.unwrap();
    let (da, db) = (h.core.get_download(a).await.unwrap(), h.core.get_download(b).await.unwrap());
    assert_ne!(da.summary.destination, db.summary.destination);
    h.core.start_download(a).await.unwrap();
    h.core.start_download(b).await.unwrap();
    let (da, db) = (h.finish(a).await, h.finish(b).await);
    assert_ne!(da.summary.destination, db.summary.destination);
    assert_eq!(std::fs::read(&da.summary.destination).unwrap(), origin.body());
    assert_eq!(std::fs::read(&db.summary.destination).unwrap(), origin.body());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_origin_suggested_name_that_is_taken_is_not_used() {
    let h = Harness::start().await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.content_disposition = Some("attachment; filename=\"report.pdf\"".into());
    let origin = TestOrigin::start(b).await.unwrap();
    let existing = h.downloads().join("report.pdf");
    std::fs::write(&existing, b"finished earlier").unwrap();

    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let d = h.finish(id).await;
    assert_ne!(file_name(&d), "report.pdf", "the origin must not be able to name a file over an existing one");
    assert_eq!(std::fs::read(&existing).unwrap(), b"finished earlier");
    assert_eq!(std::fs::read(&d.summary.destination).unwrap(), origin.body());

    // With the name free, the origin's name is still used.
    std::fs::remove_file(&existing).unwrap();
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    assert_eq!(file_name(&h.finish(id).await), "report.pdf");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_probe_reports_what_the_origin_says_and_creates_nothing() {
    let h = Harness::start().await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(300 * 1024));
    b.content_disposition = Some("attachment; filename=\"Quarterly Report.pdf\"".into());
    let origin = TestOrigin::start(b).await.unwrap();

    let p = h.core.probe_url(&origin.file_url()).await.unwrap();
    assert_eq!(p.file_name, "Quarterly Report.pdf");
    assert_eq!(p.size, Some(300 * 1024));
    assert!(p.range_capable);
    assert_eq!(p.category, "documents");
    assert!(h.core.list_downloads().await.is_empty(), "a probe creates no download");
    assert_eq!(std::fs::read_dir(h.downloads()).unwrap().count(), 0, "and writes nothing");

    assert!(h.core.probe_url("ftp://example.com/x").await.is_err());
    assert!(h.core.probe_url("not a url").await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_probe_never_bypasses_a_proxy_that_cannot_be_reached() {
    let h = Harness::start().await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1024))).await.unwrap();
    // A proxy on a port nothing listens on.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    h.core
        .set_proxy(Some(ProxyInput { kind: ProxyKind::Http, host: "127.0.0.1".into(), port, username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    assert!(h.core.probe_url(&origin.file_url()).await.is_err(), "no direct fallback");
    assert_eq!(origin.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0, "the origin was never contacted directly");
}
