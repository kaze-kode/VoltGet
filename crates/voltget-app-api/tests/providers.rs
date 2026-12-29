// SPDX-License-Identifier: AGPL-3.0-only
//! Providers (B4) through the public API: the registry, turning one on, and
//! an external resolver run out of process — including every way one can go
//! wrong, each of which must fail one download and nothing else.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::providers::{ProviderHealth, ProviderKind};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, ErrorCode, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

/// The adapter `ip` belongs to. A loopback address gets a synthetic one; this
/// machine's LAN address gets its real adapter's interface indexes, since
/// Windows pins a connection only to an adapter it has, and one it will not
/// pin is not made (NET-D3b).
fn adapter(ip: IpAddr) -> NetInterface {
    let (index, v6_index) = (!ip.is_loopback())
        .then(|| voltget_core::interfaces::enumerate().ok())
        .flatten()
        .and_then(|all| all.into_iter().find(|i| i.ipv4.iter().any(|a| IpAddr::V4(*a) == ip)))
        .map(|real| (real.id.if_index, real.ipv6_if_index))
        .unwrap_or((971, 971));
    NetInterface {
        id: InterfaceId::new(index),
        ipv6_if_index: v6_index,
        name: "Ethernet".into(),
        description: "test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: match ip {
            IpAddr::V4(v4) => vec![v4],
            IpAddr::V6(_) => vec![],
        },
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-providers-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Dir(d)
}

async fn start(dir: &Path, ip: IpAddr) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter(ip)]);
    cfg.network_probe = Some(std::sync::Arc::new(|| true));
    VoltGetCore::start(cfg).await.unwrap()
}

/// Install the test resolver as provider `id`, serving `host`.
fn install(state: &Path, id: &str, host: &str, timeout_secs: u32, program: &str) {
    let dir = state.join("providers").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_voltget-test-resolver"), dir.join("resolver.exe")).unwrap();
    let manifest = serde_json::json!({
        "id": id, "name": "Test resolver", "version": "1.0", "api_version": 1,
        "kind": "url_resolver", "program": program, "hosts": [host], "timeout_secs": timeout_secs
    });
    std::fs::write(dir.join("provider.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
}

async fn until_done(core: &VoltGetCore, id: DownloadId, within: Duration) -> DownloadState {
    let deadline = Instant::now() + within;
    loop {
        let s = core.get_download(id).await.unwrap().summary.state;
        if matches!(s, DownloadState::Completed | DownloadState::Failed) {
            return s;
        }
        assert!(Instant::now() < deadline, "still {s:?}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn loopback() -> IpAddr {
    "127.0.0.1".parse().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_registry_shows_every_provider_and_only_a_sound_one_can_be_turned_on() {
    let dir = scratch("registry");
    install(&dir.0.join("state"), "example", "files.example.invalid", 5, "resolver.exe");
    install(&dir.0.join("state"), "escapes", "other.example.invalid", 5, "..\\resolver.exe");
    let core = start(&dir.0, loopback()).await;
    let all = core.providers().await;
    let rd = all.iter().find(|p| p.id == "real_debrid").unwrap();
    assert!(rd.builtin && rd.permissions.holds_secret && rd.kind == ProviderKind::Debrid);
    assert_eq!(rd.health, ProviderHealth::NotConnected);
    let ex = all.iter().find(|p| p.id == "example").unwrap();
    assert_eq!((ex.enabled, &ex.health), (false, &ProviderHealth::Disabled), "installed is not enabled");
    assert!(!ex.permissions.holds_secret && ex.permissions.runs_program);
    let bad = all.iter().find(|p| p.id == "escapes").unwrap();
    assert!(matches!(bad.health, ProviderHealth::Broken { .. }));
    assert!(core.set_provider_enabled("escapes", true).await.is_err());
    assert!(core.set_provider_enabled("nothing", true).await.is_err());
    core.set_provider_enabled("example", true).await.unwrap();
    assert_eq!(core.providers().await.iter().find(|p| p.id == "example").unwrap().health, ProviderHealth::Ready);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_provider_that_misbehaves_fails_one_download_and_nothing_else() {
    let dir = scratch("misbehave");
    install(&dir.0.join("state"), "flaky", "files.example.invalid", 2, "resolver.exe");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let core = start(&dir.0, loopback()).await;
    core.set_provider_enabled("flaky", true).await.unwrap();
    // A download the provider has nothing to do with runs throughout.
    let bystander = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    for mode in ["hang", "crash", "garbage", "huge", "refuse", "login", "file"] {
        let started = Instant::now();
        let id = core.create_download(CreateDownloadRequest::new(format!("https://files.example.invalid/f?mode={mode}"), "")).await.unwrap();
        assert_eq!(until_done(&core, id, Duration::from_secs(20)).await, DownloadState::Failed, "{mode}");
        let err = core.get_download(id).await.unwrap().summary.error.unwrap();
        assert_eq!(err.code, ErrorCode::ProviderFailed, "{mode}: {}", err.message);
        if mode == "hang" {
            assert!(started.elapsed() < Duration::from_secs(8), "a hung provider is cut off at its timeout: {:?}", started.elapsed());
        }
    }
    assert!(matches!(core.providers().await.iter().find(|p| p.id == "flaky").unwrap().health, ProviderHealth::Failing { .. }));
    assert_eq!(until_done(&core, bystander, Duration::from_secs(20)).await, DownloadState::Completed);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_pointing_into_this_computer_is_refused() {
    let dir = scratch("loopback");
    install(&dir.0.join("state"), "sneaky", "files.example.invalid", 5, "resolver.exe");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1024))).await.unwrap();
    let core = start(&dir.0, loopback()).await;
    core.set_provider_enabled("sneaky", true).await.unwrap();
    let to = urlencoding::encode(&origin.file_url()).into_owned();
    let id = core.create_download(CreateDownloadRequest::new(format!("https://files.example.invalid/f?to={to}"), "")).await.unwrap();
    assert_eq!(until_done(&core, id, Duration::from_secs(20)).await, DownloadState::Failed);
    assert_eq!(core.get_download(id).await.unwrap().summary.error.unwrap().code, ErrorCode::BlockedDestination);
    assert_eq!(origin.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed), 0, "nothing reached it");
    core.shutdown().await.unwrap();
}

/// This machine's private LAN address, if it has one (no packet is sent).
fn lan_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    match ip {
        IpAddr::V4(v4) if v4.is_private() => Some(ip),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resolver_supplies_the_link_and_never_sees_or_passes_on_a_credential() {
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: no private LAN address on this machine");
        return;
    };
    let dir = scratch("resolved");
    install(&dir.0.join("state"), "good", "files.example.invalid", 5, "resolver.exe");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(200 * 1024));
    b.forbid_cookie_containing = Some("secret".into());
    let origin = TestOrigin::start_on(std::net::SocketAddr::new(ip, 0), b).await.unwrap();
    let core = start(&dir.0, ip).await;
    core.set_provider_enabled("good", true).await.unwrap();
    let to = urlencoding::encode(&origin.file_url()).into_owned();
    let mut req = CreateDownloadRequest::new(format!("https://files.example.invalid/f?to={to}"), "");
    req.cookie = Some("session=secret".into());
    let id = core.create_download(req).await.unwrap();
    assert_eq!(until_done(&core, id, Duration::from_secs(20)).await, DownloadState::Completed);
    let d = core.get_download(id).await.unwrap();
    // The provider named it "resolved/../name.bin": a name, never a path.
    assert!(!d.summary.file_name.contains(['/', '\\']), "the provider's name is sanitised: {}", d.summary.file_name);
    assert_eq!(Path::new(&d.summary.destination).parent().unwrap(), dir.0.join("downloads"), "and it lands in the folder");
    let used = core.journal(voltget_app_api::journal::JournalQuery { download: Some(id.0), kinds: vec![voltget_app_api::journal::EventKind::ProviderUsed], ..Default::default() }).await;
    assert_eq!(used[0].detail.as_deref(), Some("good"));
    core.shutdown().await.unwrap();
}
