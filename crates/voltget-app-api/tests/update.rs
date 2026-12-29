// SPDX-License-Identifier: AGPL-3.0-only
//! The updater through the Core's real network: a local HTTPS origin, the
//! engine's adapter-bound sockets, the user's proxy, TLS verification. The
//! service's logic is tested in `voltget-update`; these prove the transport
//! the product uses carries it correctly and keeps it apart from downloads.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use voltget_app_api::update::testing::{fake_installer, package_name, ManifestSpec, TestSigner};
use voltget_app_api::update::{AssetPolicy, FaultCode, ManifestSource, UpdateService, UpdateSource, UpdateState, UpdateStatus};
use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, InterfaceSource, ProxyInput, ProxyKind, UpdaterConfig, VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, Route, TestOrigin, TestProxy, TestProxyKind};

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(907),
        ipv6_if_index: 907,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for updater tests".into(),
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

const VERSION: &str = "1.4.0";

struct Rig {
    core: VoltGetCore,
    dir: PathBuf,
    origin: TestOrigin,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn package_path() -> String {
    format!("/releases/{}", package_name(VERSION))
}

/// An HTTPS origin publishing a signed `VERSION`, and a Core whose updater
/// reads it. `shape` adjusts the origin before it starts.
async fn rig(len: usize, shape: impl FnOnce(&mut Behaviour, &TestSigner, &[u8]), allow_local: bool) -> Rig {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let signer = TestSigner::generate();
    let pkg = fake_installer(len);
    let mut b = Behaviour::serving(pkg.clone());
    shape(&mut b, &signer, &pkg);
    let (origin, ca) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca);
    // The manifest names this origin, so it is added once the port is known.
    let sig = signer.sign_release(&pkg, VERSION);
    let asset = origin.url(&package_path());
    origin.set(|b| {
        // A scenario that shaped its own manifest keeps it.
        if !b.routes.iter().any(|r| r.path == "/latest.json") {
            b.routes.push(Route::new(
                "/latest.json",
                "application/json",
                signer.manifest(&ManifestSpec { version: VERSION, url: &asset, signature: &sig, package: &pkg, notes: "What changed.", ..Default::default() }),
            ));
        }
    });

    let dir = std::env::temp_dir().join(format!(
        "voltget-update-it-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    cfg.schedule_ticks = false;
    let source = ManifestSource::new(
        &origin.url("/latest.json"),
        AssetPolicy::https(["localhost"], "/releases/").allowing_any_port_for_testing(),
    )
    .unwrap();
    let mut u = UpdaterConfig::new("1.3.9");
    u.source = Some(Arc::new(source) as Arc<dyn UpdateSource>);
    u.public_key = Some(signer.public_b64());
    u.allow_local = allow_local;
    u.tune = Some(|c| c.idle_timeout = Duration::from_secs(3));
    cfg.updater = Some(u);
    tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
    Rig { core: VoltGetCore::start(cfg).await.unwrap(), dir, origin }
}

fn updater(r: &Rig) -> Arc<UpdateService> {
    r.core.updater().expect("the desktop Core has an updater")
}

async fn settle(svc: &UpdateService) -> UpdateStatus {
    let mut rx = svc.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let s = rx.borrow_and_update().clone();
        if !matches!(s.state, UpdateState::Downloading | UpdateState::Verifying | UpdateState::Checking) {
            return s;
        }
        tokio::time::timeout_at(deadline, rx.changed()).await.expect("settled in time").unwrap();
    }
}

fn staged(r: &Rig) -> Vec<String> {
    std::fs::read_dir(r.dir.join("state").join("updates"))
        .map(|d| d.flatten().map(|e| e.file_name().into_string().unwrap()).collect())
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_update_is_found_downloaded_and_verified_over_https() {
    let r = rig(600 * 1024, |_, _, _| {}, true).await;
    let svc = updater(&r);
    let s = svc.check(true).await;
    assert_eq!(s.state, UpdateState::Available, "{:?}", s.fault);
    assert_eq!(s.release.as_ref().unwrap().version, VERSION);
    svc.download();
    let s = settle(&svc).await;
    assert_eq!(s.state, UpdateState::Ready, "{:?}", s.fault);
    assert_eq!(s.received, 600 * 1024);
    assert_eq!(staged(&r), [format!("VoltGet-{VERSION}-setup.exe")]);
    assert_eq!(r.origin.stats().path_hits("/latest.json"), 1);

    // An update is not a download: nothing in the list or the history.
    let snap = r.core.snapshot().await;
    assert!(snap.downloads.is_empty(), "the update became a download");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_traffic_goes_through_the_users_proxy() {
    let r = rig(64 * 1024, |_, _, _| {}, true).await;
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    r.core
        .set_proxy(Some(ProxyInput { kind: ProxyKind::Http, host: "127.0.0.1".into(), port: proxy.port(), username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    let svc = updater(&r);
    assert_eq!(svc.check(true).await.state, UpdateState::Available);
    svc.download();
    assert_eq!(settle(&svc).await.state, UpdateState::Ready);
    let tunnels = proxy.stats.tunnels.load(std::sync::atomic::Ordering::Relaxed);
    assert!(tunnels >= 1, "the updater bypassed the proxy");
    let targets = proxy.stats.targets.lock().unwrap().clone();
    assert!(targets.iter().all(|t| t == &r.origin.authority()), "{targets:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_https_to_http_redirect_is_refused() {
    let r = rig(
        1024,
        |b, _, _| {
            b.routes.push(Route::redirect("/latest.json", "http://127.0.0.1:9/latest.json"));
        },
        true,
    )
    .await;
    let s = updater(&r).check(true).await;
    assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(FaultCode::InsecureUrl)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_listening_is_offline_not_a_storage_problem() {
    let r = rig(1024, |_, _, _| {}, true).await;
    // A port with nothing behind it.
    let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let mut cfg = CoreConfig::new(r.dir.join("state2"), r.dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    cfg.schedule_ticks = false;
    let mut u = UpdaterConfig::new("1.3.9");
    u.source = Some(Arc::new(
        ManifestSource::new(&format!("https://localhost:{port}/latest.json"), AssetPolicy::https(["localhost"], "/")).unwrap(),
    ) as Arc<dyn UpdateSource>);
    u.public_key = Some(TestSigner::generate().public_b64());
    u.allow_local = true;
    cfg.updater = Some(u);
    let core = VoltGetCore::start(cfg).await.unwrap();
    let s = core.updater().unwrap().check(true).await;
    assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(FaultCode::Offline)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversized_manifest_is_cut_off() {
    let r = rig(
        1024,
        |b, _, _| {
            b.routes.push(Route::new("/latest.json", "application/json", vec![b' '; 200 * 1024]));
        },
        true,
    )
    .await;
    let s = updater(&r).check(true).await;
    assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(FaultCode::ManifestTooLarge)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn server_errors_become_update_faults() {
    for (status, fault) in [(404, FaultCode::NotFound), (429, FaultCode::RateLimited), (503, FaultCode::ServerError)] {
        let r = rig(
            1024,
            |b, _, _| {
                let mut route = Route::new("/latest.json", "text/plain", b"no".to_vec());
                route.status = status;
                b.routes.push(route);
            },
            true,
        )
        .await;
        let s = updater(&r).check(true).await;
        assert_eq!((s.state, s.fault), (UpdateState::Failed, Some(fault)), "HTTP {status}");
    }
}

/// An origin without a version tag cannot be resumed against: what arrived
/// is not kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_package_download_leaves_nothing_behind_without_a_version_tag() {
    let r = rig(
        512 * 1024,
        |b, _, _| {
            b.fail_after_bytes = Some(100 * 1024);
            b.etag = None;
            b.last_modified = None;
        },
        true,
    )
    .await;
    let svc = updater(&r);
    assert_eq!(svc.check(true).await.state, UpdateState::Available);
    svc.download();
    let s = settle(&svc).await;
    assert_eq!((s.state, s.security), (UpdateState::Failed, false), "{:?}", s.fault);
    assert!(staged(&r).is_empty(), "{:?}", staged(&r));
}

/// Over the real network: a package download cut off by the connection is
/// kept under its one resumable name, and the next attempt asks the origin
/// only for the rest, with `If-Range` naming the version it began with. The
/// result is verified whole, exactly as an uninterrupted one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_package_download_resumes_over_https() {
    let len = 512 * 1024;
    let r = rig(
        len,
        |b, _, _| {
            b.fail_after_bytes = Some(100 * 1024);
            b.honour_if_range = true;
        },
        true,
    )
    .await;
    let svc = updater(&r);
    assert_eq!(svc.check(true).await.state, UpdateState::Available);
    svc.download();
    let s = settle(&svc).await;
    assert_eq!((s.state, s.fault, s.security), (UpdateState::Failed, Some(FaultCode::Offline), false));
    assert_eq!(staged(&r), [format!("VoltGet-{VERSION}-setup.exe.part")]);
    let kept = std::fs::metadata(r.dir.join("state").join("updates").join(format!("VoltGet-{VERSION}-setup.exe.part"))).unwrap().len();
    assert!(kept > 0 && kept < len as u64, "kept {kept}");
    assert!(svc.prepare_install().is_err(), "a partial package is never installable");

    r.origin.set(|b| b.fail_after_bytes = None);
    let served_before = r.origin.stats().bytes_served.load(std::sync::atomic::Ordering::Relaxed);
    svc.download();
    let s = settle(&svc).await;
    assert_eq!(s.state, UpdateState::Ready, "{:?}", s.fault);
    assert_eq!(staged(&r), [format!("VoltGet-{VERSION}-setup.exe")]);
    assert_eq!(r.origin.stats().header_seen("range").as_deref(), Some(format!("bytes={kept}-").as_str()));
    assert_eq!(r.origin.stats().header_seen("if-range").as_deref(), Some("\"v1\""));
    let served = r.origin.stats().bytes_served.load(std::sync::atomic::Ordering::Relaxed) - served_before;
    assert_eq!(served, len as u64 - kept, "only the rest was sent again");
}

/// The origin has a new version of the package's bytes by the time the
/// download is resumed (its tag changed): `If-Range` makes it send the whole
/// file, which is written over from its first byte and verified.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_against_a_changed_version_fetches_the_whole_package() {
    let len = 256 * 1024;
    let r = rig(
        len,
        |b, _, _| {
            b.fail_after_bytes = Some(64 * 1024);
            b.honour_if_range = true;
        },
        true,
    )
    .await;
    let svc = updater(&r);
    assert_eq!(svc.check(true).await.state, UpdateState::Available);
    svc.download();
    assert_eq!(settle(&svc).await.fault, Some(FaultCode::Offline));
    r.origin.set(|b| {
        b.fail_after_bytes = None;
        b.etag = Some("\"v2\"".into());
    });
    let served_before = r.origin.stats().bytes_served.load(std::sync::atomic::Ordering::Relaxed);
    svc.download();
    let s = settle(&svc).await;
    assert_eq!(s.state, UpdateState::Ready, "{:?}", s.fault);
    let served = r.origin.stats().bytes_served.load(std::sync::atomic::Ordering::Relaxed) - served_before;
    assert_eq!(served, len as u64, "the whole package, from its first byte");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_package_tampered_in_transit_is_rejected_and_removed() {
    // The origin serves a different body from the one that was signed.
    let r = rig(
        128 * 1024,
        |b, _, pkg| {
            let mut evil = pkg.to_vec();
            evil[70_000] ^= 0x55;
            b.body = evil.into();
        },
        true,
    )
    .await;
    let svc = updater(&r);
    assert_eq!(svc.check(true).await.state, UpdateState::Available);
    svc.download();
    let s = settle(&svc).await;
    assert_eq!((s.state, s.fault, s.security), (UpdateState::Failed, Some(FaultCode::SignatureInvalid), true));
    assert!(staged(&r).is_empty());
    assert!(svc.prepare_install().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_traffic_may_not_reach_this_machine() {
    // The product's setting: a release is never fetched from loopback.
    let r = rig(1024, |_, _, _| {}, false).await;
    let s = updater(&r).check(true).await;
    // Refused, and reported as the network rather than a failure of trust.
    assert_eq!((s.state, s.fault, s.security), (UpdateState::Failed, Some(FaultCode::Offline), false));
    assert_eq!(r.origin.stats().path_hits("/latest.json"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn active_work_counts_what_an_install_would_interrupt() {
    let r = rig(1024, |_, _, _| {}, true).await;
    assert!(r.core.active_work().await.is_idle());
    // A slow download, running.
    let slow = TestOrigin::start(Behaviour { throttle_bps: Some(64 * 1024), ..Behaviour::serving(vec![7u8; 4 * 1024 * 1024]) })
        .await
        .unwrap();
    let id = r
        .core
        .create_download(CreateDownloadRequest {
            file_name: Some("busy.bin".into()),
            ..CreateDownloadRequest::new(slow.file_url(), r.dir.join("downloads").to_string_lossy())
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let w = r.core.active_work().await;
        if w.downloads == 1 {
            assert_eq!((w.torrents, w.debrid, w.extractions), (0, 0, 0));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the download never ran");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    r.core.pause(id).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !r.core.active_work().await.is_idle() {
        assert!(tokio::time::Instant::now() < deadline, "still busy after a pause");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_core_without_an_updater_has_none() {
    let dir = std::env::temp_dir().join(format!("voltget-update-none-{}", std::process::id()));
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    cfg.schedule_ticks = false;
    let core = VoltGetCore::start(cfg).await.unwrap();
    assert!(core.updater().is_none());
    drop(core);
    let _ = std::fs::remove_dir_all(dir);
}
