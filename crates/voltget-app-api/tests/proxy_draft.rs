// SPDX-License-Identifier: AGPL-3.0-only
//! Testing the proxy the Options window holds, before it is saved (GUI-091).
//!
//! The test connects through a real local proxy with the values typed, not
//! the saved ones: the proxy's own counters say which one carried it. Nothing
//! is saved, and the password typed for the test is in no answer, event, log
//! line or file.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tracing_subscriber::prelude::*;
use voltget_app_api::{CoreApiError, CoreConfig, InterfaceSource, ProxyInput, ProxyKind, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin, TestProxy, TestProxyKind};

const SECRET: &str = "typed-not-saved-9f3c";

/// Everything every VoltGet crate logs in this test binary, at every level.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct V<'a>(&'a mut String);
        impl tracing::field::Visit for V<'_> {
            fn record_debug(&mut self, f: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!(" {}={value:?}", f.name()));
            }
        }
        let mut line = String::new();
        event.record(&mut V(&mut line));
        self.0.lock().unwrap().push(line);
    }
}

fn log() -> &'static Capture {
    static LOG: OnceLock<Capture> = OnceLock::new();
    LOG.get_or_init(|| {
        let capture = Capture::default();
        let all = tracing_subscriber::filter::Targets::new()
            .with_target("voltget_app_api", tracing::Level::TRACE)
            .with_target("voltget_core", tracing::Level::TRACE);
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(capture.clone().with_filter(all))).unwrap();
        capture
    })
}

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(906),
        ipv6_if_index: 906,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for proxy tests".into(),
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
    async fn start(tag: &str) -> Self {
        log();
        let dir = std::env::temp_dir().join(format!("voltget-proxy-draft-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.schedule_ticks = false;
        tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
        let h = Self { core: VoltGetCore::start(cfg).await.unwrap(), dir };
        // The Core's first second learns the adapter's name and saves it. The
        // tests compare the store before and after a proxy test, so that save
        // comes first, however slow the machine.
        let by = std::time::Instant::now() + Duration::from_secs(30);
        while !String::from_utf8_lossy(&h.store()).contains("TestLink") {
            assert!(std::time::Instant::now() < by, "the adapter's name was never saved");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        h
    }

    fn store(&self) -> Vec<u8> {
        std::fs::read(self.dir.join("state").join("voltget-jobs.json")).unwrap_or_default()
    }

    async fn finish(self) {
        self.core.shutdown().await.unwrap();
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn http(port: u16, user: Option<&str>, password: Option<&str>) -> ProxyInput {
    ProxyInput {
        kind: ProxyKind::Http,
        host: "127.0.0.1".into(),
        port,
        username: user.map(str::to_string),
        password: password.map(str::to_string),
        windows_sign_in: false,
        plain_http_via_get: false,
    }
}

fn tunnels(p: &TestProxy) -> u64 {
    p.stats.tunnels.load(std::sync::atomic::Ordering::Relaxed)
}

fn auth_failures(p: &TestProxy) -> u64 {
    p.stats.auth_failures.load(std::sync::atomic::Ordering::Relaxed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_values_in_the_window_are_tested_and_nothing_is_saved() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(4096))).await.unwrap();
    let typed = TestProxy::start(TestProxyKind::Http, Some(("alice", SECRET))).await.unwrap();
    let saved = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let h = Harness::start("values").await;
    // A working proxy is saved; the window holds another one, unsaved.
    h.core.set_proxy(Some(ProxyInput { kind: ProxyKind::Socks5, ..http(saved.port(), None, None) })).await.unwrap();
    let settings = h.core.settings().await;
    let store = h.store();
    let mut events = h.core.subscribe_events();
    let target = Some(origin.file_url());

    // The typed proxy and password carry the test, not the saved proxy.
    let t = h.core.test_proxy_draft(Some(http(typed.port(), Some("alice"), Some(SECRET))), None, target.clone()).await.unwrap();
    assert!(t.ok, "{t:?}");
    assert_eq!(t.via, Some(format!("127.0.0.1:{}", typed.port())));
    assert!(tunnels(&typed) >= 1, "the typed proxy was not used");
    assert_eq!(tunnels(&saved), 0, "the saved proxy was tested instead of the window's");

    // A wrong typed password: the proxy refuses, and the answer says so
    // without the password.
    let refused_before = auth_failures(&typed);
    let t = h.core.test_proxy_draft(Some(http(typed.port(), Some("alice"), Some("wr0ng-typed"))), None, target.clone()).await.unwrap();
    assert!(!t.ok, "{t:?}");
    assert!(auth_failures(&typed) > refused_before, "the proxy was never asked to sign in");
    assert!(!t.message.as_deref().unwrap_or_default().contains("wr0ng-typed"), "{t:?}");

    // No password typed, for an account that is not the saved one: none is
    // made up, so the proxy refuses.
    let t = h.core.test_proxy_draft(Some(http(typed.port(), Some("alice"), None)), None, target.clone()).await.unwrap();
    assert!(!t.ok, "{t:?}");

    // The window's "Connect directly to" list counts too: the origin is
    // reached directly, around the typed proxy.
    let through = tunnels(&typed);
    let t = h.core.test_proxy_draft(Some(http(typed.port(), Some("alice"), Some(SECRET))), Some(vec![" 127.0.0.1 ".into()]), target.clone()).await.unwrap();
    assert!(t.ok && t.via.is_none(), "{t:?}");
    assert_eq!(tunnels(&typed), through);

    // "No proxy" in the window: a direct connection.
    let t = h.core.test_proxy_draft(None, None, target.clone()).await.unwrap();
    assert!(t.ok && t.via.is_none(), "{t:?}");

    // A form Save would refuse is refused the same way, before anything.
    let e = h.core.test_proxy_draft(Some(http(0, None, None)), None, target.clone()).await.unwrap_err();
    assert!(matches!(e, CoreApiError::InvalidRequest(_)), "{e:?}");
    let e = h.core.test_proxy_draft(Some(ProxyInput { host: String::new(), ..http(typed.port(), None, None) }), None, target.clone()).await.unwrap_err();
    assert!(matches!(e, CoreApiError::InvalidRequest(_)), "{e:?}");

    // Nothing saved, nothing changed, and the password nowhere.
    assert_eq!(h.core.settings().await, settings, "a test changed the settings");
    assert_eq!(h.store(), store, "a test wrote the store");
    let mut seen = 0;
    while let Ok(ev) = events.try_recv() {
        seen += 1;
        assert!(!serde_json::to_string(&ev).unwrap().contains(SECRET), "an event carried the password");
    }
    println!("{seen} events checked");
    assert!(!serde_json::to_string(&h.core.snapshot().await).unwrap().contains(SECRET));
    let lines = log().0.lock().unwrap().clone();
    assert!(!lines.is_empty(), "the log was captured");
    assert!(lines.iter().all(|l| !l.contains(SECRET) && !l.contains("wr0ng-typed")), "the password reached the log");
    h.finish().await;
}

/// The saved account with the password field left empty: the saved password
/// is used, as Save would keep it, and still nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_saved_account_with_its_password_left_empty_uses_the_saved_password() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(4096))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, Some(("alice", SECRET))).await.unwrap();
    let h = Harness::start("saved-account").await;
    h.core.set_proxy(Some(http(proxy.port(), Some("alice"), Some(SECRET)))).await.unwrap();
    let store = h.store();
    let t = h.core.test_proxy_draft(Some(http(proxy.port(), Some("alice"), None)), None, Some(origin.file_url())).await.unwrap();
    assert!(t.ok, "{t:?}");
    // Another account on the same proxy does not get the saved password.
    let t = h.core.test_proxy_draft(Some(http(proxy.port(), Some("bob"), None)), None, Some(origin.file_url())).await.unwrap();
    assert!(!t.ok, "{t:?}");
    assert_eq!(h.store(), store);
    h.finish().await;
}

/// "Follow Windows" in the window is tested as Windows answers, saved or
/// not; the lookup a test configures here would be Windows itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn following_windows_unsaved_is_tested_as_windows_answers() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(4096))).await.unwrap();
    let h = Harness::start("system").await;
    let store = h.store();
    let system = ProxyInput { kind: ProxyKind::System, ..http(0, None, None) };
    let t = h.core.test_proxy_draft(Some(system), None, Some(origin.file_url())).await.unwrap();
    // This machine's own answer decides; a direct one connects directly.
    match voltget_core::net::system_proxy::windows_proxy_for(&origin.file_url()) {
        Ok((list, _)) if list.first().is_none_or(|p| *p == voltget_core::net::system_proxy::SystemProxy::Direct) => {
            assert!(t.ok && t.via.is_none(), "{t:?}");
        }
        other => println!("this machine sends 127.0.0.1 elsewhere ({other:?}); route checked only: {t:?}"),
    }
    assert!(h.core.settings().await.proxy.is_none(), "following Windows was saved by a test");
    assert_eq!(h.store(), store);
    h.finish().await;
}
