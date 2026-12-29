// SPDX-License-Identifier: AGPL-3.0-only
//! The per-origin connection cap counts connections to the origin a download
//! lands on, after redirects (ENG-013). It used to be keyed on the address
//! the download was given: two downloads that two redirectors sent to one
//! host each had a pool of their own there, and together opened twice the
//! host's cap.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, ServerLimit, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(1013),
        ipv6_if_index: 1013,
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

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

const PER_ORIGIN: usize = 3;

async fn start() -> Harness {
    start_with("voltget-origin-permits", PER_ORIGIN).await
}

async fn start_with(tag: &str, per_origin: usize) -> Harness {
    let dir = std::env::temp_dir().join(format!("{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.session.limits.per_origin = per_origin;
    Harness { core: VoltGetCore::start(cfg).await.unwrap(), dir }
}

async fn finish(core: &VoltGetCore, id: DownloadId) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed {
            return;
        }
        assert!(Instant::now() < deadline, "never finished; is {:?} ({:?})", s.state, s.error);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_redirected_to_one_host_share_its_cap() {
    let h = start().await;
    // Each connection is held to 1 MB/s, so a download climbs to every
    // connection it may have.
    let mut b = Behaviour::serving(Behaviour::pseudo_random(12 * 1024 * 1024));
    b.throttle_bps = Some(1_000_000);
    let host = TestOrigin::start(b).await.unwrap();
    let redirector = |to: String| {
        let mut r = Behaviour::serving(Vec::<u8>::new());
        r.redirect_to = Some((302, to));
        r
    };
    let r1 = TestOrigin::start(redirector(host.file_url())).await.unwrap();
    let r2 = TestOrigin::start(redirector(host.file_url())).await.unwrap();

    let a = h.core.create_download(CreateDownloadRequest::new(r1.url("/redirect-to"), "")).await.unwrap();
    let b = h.core.create_download(CreateDownloadRequest::new(r2.url("/redirect-to"), "")).await.unwrap();
    finish(&h.core, a).await;
    finish(&h.core, b).await;
    for id in [a, b] {
        let path = h.core.get_download(id).await.unwrap().summary.destination;
        assert!(std::fs::read(&path).unwrap() == host.body().as_ref(), "exact file at {path}");
    }
    let peak = host.stats().peak_flowing();
    println!("peak connections at the host: {peak} (cap {PER_ORIGIN})");
    // The cap, and at most one more: each download's first request (its
    // probe) is made before it holds a permit.
    assert!(peak <= PER_ORIGIN + 1, "the host saw {peak} connections at once; its cap is {PER_ORIGIN}");
}

/// IDM-REA feature 5: a site's own connection cap holds its server to that
/// many connections at once, across downloads and after a redirect onto it,
/// however many the general cap would allow.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sites_own_cap_holds_its_server_across_downloads_and_redirects() {
    const GENERAL: usize = 8;
    const SITE_CAP: u32 = 2;
    let h = start_with("voltget-site-cap", GENERAL).await;
    h.core.set_server_limits(vec![ServerLimit { site: "127.0.0.1".into(), max_connections: SITE_CAP }]).await.unwrap();
    let mut b = Behaviour::serving(Behaviour::pseudo_random(12 * 1024 * 1024));
    b.throttle_bps = Some(1_000_000);
    let host = TestOrigin::start(b).await.unwrap();
    let mut r = Behaviour::serving(Vec::<u8>::new());
    r.redirect_to = Some((302, host.file_url()));
    let redirector = TestOrigin::start(r).await.unwrap();

    let a = h.core.create_download(CreateDownloadRequest::new(host.file_url(), "")).await.unwrap();
    let b = h.core.create_download(CreateDownloadRequest::new(redirector.url("/redirect-to"), "")).await.unwrap();
    finish(&h.core, a).await;
    finish(&h.core, b).await;
    for id in [a, b] {
        let path = h.core.get_download(id).await.unwrap().summary.destination;
        assert!(std::fs::read(&path).unwrap() == host.body().as_ref(), "exact file at {path}");
    }
    let peak = host.stats().peak_flowing();
    println!("MEASURE site-cap peak connections at the host: {peak} (site cap {SITE_CAP}, general {GENERAL})");
    // The cap, and at most one more for each download: its probe is made
    // before it holds a permit.
    assert!(peak <= SITE_CAP as usize + 2, "the host saw {peak} connections at once; its site cap is {SITE_CAP}");
}
