// SPDX-License-Identifier: AGPL-3.0-only
//! What the log says when a running download's adapters change: which
//! adapters, by interface number, and never an address.
//!
//! An adapter set is compared by its addresses (a new DHCP lease is a change),
//! and a real log once carried them: `adapters=[(3, [192.168.x.y]), (12, …)]`.
//!
//! Its own test binary, because the log is captured by a process-wide
//! subscriber (as `voltget-core/tests/link_refusal.rs` does).

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, RetryPolicy, RetryTiming, VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

// ── the log, captured ──────────────────────────────────────────────────────

fn log_buffer() -> &'static Arc<Mutex<Vec<u8>>> {
    static BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = buf.clone();
        // INFO and up: what the app's log file keeps.
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || Capture(sink.clone()))
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one subscriber per test binary");
        buf
    })
}

struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn log_text() -> String {
    String::from_utf8_lossy(&log_buffer().lock().unwrap()).into_owned()
}

// ── fixtures ───────────────────────────────────────────────────────────────

fn adapter(index: u32, name: &str, ip: &str) -> NetInterface {
    NetInterface {
        id: InterfaceId::new(index),
        ipv6_if_index: index,
        name: name.into(),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec![ip.parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

fn aliases() -> bool {
    ["127.0.0.2:0", "127.0.0.3:0"].iter().all(|a| std::net::TcpListener::bind(a).is_ok())
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

// ── the test ───────────────────────────────────────────────────────────────

/// Wi-Fi gets a new lease mid-download: the change is logged once per
/// change, naming both adapters by number, and nothing at INFO or above
/// carries an address (the adapters' or the origin's) or the URL.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_of_adapters_is_logged_by_interface_number_without_addresses() {
    if !aliases() {
        eprintln!("skipped: 127.0.0.2 and 127.0.0.3 are not bindable on this host");
        return;
    }
    log_buffer();
    let mut b = Behaviour::serving(Behaviour::pseudo_random((24 * MIB) as usize));
    b.throttle_bps = Some(2_000_000);
    let origin = TestOrigin::start(b).await.unwrap();

    let dir = Scratch(std::env::temp_dir().join(format!("voltget-adapter-log-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let ethernet = adapter(921, "Ethernet", "127.0.0.1");
    let list = Arc::new(RwLock::new(vec![ethernet.clone(), adapter(922, "Wi-Fi", "127.0.0.2")]));
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Dynamic(list.clone());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    // The adapter check shares the retry ticker.
    cfg.retry_timing = RetryTiming { tick: Duration::from_millis(50), ..RetryTiming::default() };
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.set_retry_policy(RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();

    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.downloaded_bytes >= 4 * MIB {
            break;
        }
        assert!(!s.state.is_terminal(), "ended early: {:?} {:?}", s.state, s.error);
        assert!(Instant::now() < deadline, "stuck at {} bytes", s.downloaded_bytes);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Same adapter, new DHCP lease: a change only its address shows.
    *list.write().unwrap() = vec![ethernet, adapter(922, "Wi-Fi", "127.0.0.3")];
    let deadline = Instant::now() + Duration::from_secs(90);
    let s = loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state.is_terminal() {
            break s;
        }
        assert!(Instant::now() < deadline, "did not finish: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);

    let log = log_text();
    let changed: Vec<&str> = log.lines().filter(|l| l.contains("a running download's adapters changed")).collect();
    assert_eq!(changed.len(), 1, "one change, logged once:\n{log}");
    assert!(changed[0].contains("INFO"), "{}", changed[0]);
    assert!(changed[0].contains("adapters=if#921, if#922"), "{}", changed[0]);

    let url = origin.file_url();
    let port = url.rsplit(':').next().unwrap().split('/').next().unwrap().to_string();
    for needle in [url.as_str(), "127.0.0.", &format!(":{port}")] {
        assert!(!log.contains(needle), "the log contains {needle:?}:\n{log}");
    }
}
