// SPDX-License-Identifier: AGPL-3.0-only
//! 75 Pause latency through the public Core API, as the app's Pause button
//! drives it (`VoltGetCore::pause`). A download climbs to many connections on
//! an origin worth 1 MiB/s a connection; it is paused, and every 10 ms the
//! origin's sent bytes and the TCP connections it still has open are sampled:
//! the requests stopping, and the client letting go of its sockets. It is then
//! resumed and finished, and the file checked byte for byte.
//!
//! Ignored: a measurement (one JSON line per run to `$PAUSE_OUT` or stdout),
//! not a gate. `PAUSE_TRIALS` (default 3), `PAUSE_ENGINE` label.
//!
//!   cargo test -p voltget-app-api --test pause_latency -- --ignored --nocapture --test-threads 1

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn wired() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(921),
        ipv6_if_index: 921,
        name: "Ethernet".into(),
        description: "synthetic loopback adapter for pause latency".into(),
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

fn emit(line: &str) {
    println!("{line}");
    if let Ok(p) = std::env::var("PAUSE_OUT") {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap();
        writeln!(f, "{line}").unwrap();
    }
}

async fn one(h2: bool, at_least: usize, trial: u32, engine: &str) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let body = Behaviour::pseudo_random((256 * MIB) as usize);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(MIB);
    b.response_delay = Some(Duration::from_millis(25));
    let origin = if h2 {
        let (origin, ca) = TestOrigin::start_tls(b).await.unwrap();
        voltget_core::net::tls::test_roots::add_der(ca);
        origin
    } else {
        TestOrigin::start(b).await.unwrap()
    };
    let dir: PathBuf = std::env::temp_dir().join(format!("voltget-pause75-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    tokio::fs::create_dir_all(dir.join("downloads")).await.unwrap();
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![wired()]);
    cfg.progress_interval = Duration::from_millis(100);
    let core = VoltGetCore::start(cfg).await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();

    // Climb to `at_least` connections (or 25 s), then 1.5 s more at the level.
    let climb = Instant::now();
    loop {
        let d = core.get_download(id).await.unwrap();
        let active = d.volt_boost.as_ref().map_or(0, |b| b.active_connections);
        if active >= at_least || climb.elapsed() > Duration::from_secs(25) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let st = origin.stats();
    let active_before = core.get_download(id).await.unwrap().volt_boost.as_ref().map_or(0, |b| b.active_connections);
    let open_before = st.open_connections.load(Ordering::Relaxed);
    let sent0 = st.body_bytes_sent.load(Ordering::Relaxed);

    let asked = Instant::now();
    core.pause(id).await.unwrap();
    let pause_call = asked.elapsed();
    let (mut last_sent, mut sent_stop) = (sent0, Duration::ZERO);
    let (mut paused_at, mut closed_at) = (None, None);
    let mut open_1s = None;
    while asked.elapsed() < Duration::from_secs(15) {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let s = st.body_bytes_sent.load(Ordering::Relaxed);
        if s > last_sent {
            last_sent = s;
            sent_stop = asked.elapsed();
        }
        let open = st.open_connections.load(Ordering::Relaxed);
        if closed_at.is_none() && open == 0 {
            closed_at = Some(asked.elapsed());
        }
        if open_1s.is_none() && asked.elapsed() >= Duration::from_secs(1) {
            open_1s = Some(open);
        }
        if paused_at.is_none() && core.get_download(id).await.unwrap().summary.state == DownloadState::Paused {
            paused_at = Some(asked.elapsed());
        }
        if paused_at.is_some() && closed_at.is_some() && asked.elapsed() > sent_stop + Duration::from_secs(1) {
            break;
        }
    }

    // Resume and finish at full speed: the paused bytes must splice exactly.
    origin.set(|b| b.throttle_bps = None);
    core.resume(id).await.unwrap();
    let done = Instant::now();
    let d = loop {
        let d = core.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() || done.elapsed() > Duration::from_secs(120) {
            break d;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let exact = d.summary.state == DownloadState::Completed
        && std::fs::read(&d.summary.destination).is_ok_and(|got| Sha256::digest(&got) == Sha256::digest(body.as_ref()));
    let ms = |d: Option<Duration>| d.map_or(-1, |d| d.as_millis() as i64);
    emit(&format!(
        r#"{{"engine":{engine:?},"scenario":"app-pause-{}","trial":{trial},"active_before":{active_before},"origin_open_before":{open_before},"pause_call_ms":{},"paused_state_ms":{},"origin_stop_ms":{},"origin_sent_after":{},"origin_closed_ms":{},"origin_open_at_1s":{},"resumed_bytes":{},"completed_exact":{exact}}}"#,
        if h2 { "h2" } else { "h1" },
        pause_call.as_millis(),
        ms(paused_at),
        sent_stop.as_millis(),
        last_sent - sent0,
        ms(closed_at),
        open_1s.map_or(-1, |n| n as i64),
        d.resumed_bytes,
    ));
    core.shutdown().await.unwrap();
    voltget_testserver::scratch::remove_dir(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "75 pause latency measurement; run with --ignored"]
async fn pause_latency_runs() {
    let trials: u32 = std::env::var("PAUSE_TRIALS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let engine = std::env::var("PAUSE_ENGINE").unwrap_or_else(|_| "?".to_string());
    for trial in 1..=trials {
        one(true, 32, trial, &engine).await;
        one(false, 32, trial, &engine).await;
    }
}
