// SPDX-License-Identifier: AGPL-3.0-only
//! ENG-028: a speed limit lifted mid-download gives the download back its
//! full speed at once: within 3 s it runs at 90 % or more of what the same
//! download runs at with no limit. 20 rounds (`LIFT_ROUNDS` to change).
//!
//! One connection, so the unlimited pace is the origin's own (a fixed
//! 8 MB/s), the same in the control and in every round.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::{Acceleration, CoreConfig, CreateDownloadRequest, DownloadId, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const PACE: u64 = 8_000_000;
const LIMIT: u64 = 256 * 1024;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(969),
        ipv6_if_index: 969,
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

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.network_probe = Some(Arc::new(|| true));
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    VoltGetCore::start(cfg).await.unwrap()
}

async fn bytes(core: &VoltGetCore, id: DownloadId) -> u64 {
    core.get_download(id).await.unwrap().summary.downloaded_bytes
}

async fn begin(core: &VoltGetCore, origin: &TestOrigin, name: &str) -> DownloadId {
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some(name.into());
    let id = core.create_download(req).await.unwrap();
    let t = Instant::now();
    while bytes(core, id).await == 0 {
        assert!(t.elapsed() < Duration::from_secs(10), "{name} never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    id
}

/// After the lift, how long until a 500 ms window runs at `target` B/s or
/// more (the window ending by then); `None` if none ends within `within`.
async fn recovery(core: &VoltGetCore, id: DownloadId, target: f64, within: Duration) -> Option<Duration> {
    let lifted = Instant::now();
    let mut samples = vec![(Instant::now(), bytes(core, id).await)];
    while lifted.elapsed() <= within {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = (Instant::now(), bytes(core, id).await);
        samples.push(now);
        if let Some(&(t0, b0)) = samples.iter().rev().find(|(t, _)| now.0.duration_since(*t) >= Duration::from_millis(500)) {
            let rate = (now.1 - b0) as f64 / now.0.duration_since(t0).as_secs_f64();
            if rate >= target {
                let at = now.0.duration_since(lifted);
                return (at <= within).then_some(at);
            }
        }
    }
    None
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lifted_limit_gives_back_full_speed_within_three_seconds() {
    let rounds: usize = std::env::var("LIFT_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
    let dir = Dir(std::env::temp_dir().join(format!("voltget-limit-lift-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let mut b = Behaviour::serving(Behaviour::pseudo_random(96 * 1024 * 1024));
    b.throttle_bps = Some(PACE);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    core.set_acceleration(Acceleration::SingleConnection).await.unwrap();

    // The control: the same download with no limit, its pace after a second.
    let id = begin(&core, &origin, "control.bin").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (b0, t0) = (bytes(&core, id).await, Instant::now());
    tokio::time::sleep(Duration::from_secs(2)).await;
    let unlimited = (bytes(&core, id).await - b0) as f64 / t0.elapsed().as_secs_f64();
    core.cancel(id).await.unwrap();
    assert!(unlimited > PACE as f64 * 0.5, "the control ran at {unlimited:.0} B/s");
    let target = unlimited * 0.9;

    let mut times = Vec::new();
    for round in 1..=rounds {
        core.set_global_limit(Some(LIMIT)).await.unwrap();
        let id = begin(&core, &origin, &format!("lift-{round}.bin")).await;
        // Long enough for the limiter to hold it, and for any budget a long
        // limited spell builds up.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let (b0, t0) = (bytes(&core, id).await, Instant::now());
        tokio::time::sleep(Duration::from_secs(1)).await;
        let held = (bytes(&core, id).await - b0) as f64 / t0.elapsed().as_secs_f64();
        assert!(held <= LIMIT as f64 * 1.5, "round {round}: not held before the lift ({held:.0} B/s)");
        core.set_global_limit(None).await.unwrap();
        let r = recovery(&core, id, target, Duration::from_secs(3)).await;
        core.cancel(id).await.unwrap();
        println!("round {round}: held {held:.0} B/s; >= 90 % of {unlimited:.0} B/s after {r:?}");
        times.push(r);
    }
    core.shutdown().await.unwrap();
    let slow: Vec<_> = times.iter().enumerate().filter(|(_, r)| r.is_none()).map(|(i, _)| i + 1).collect();
    assert!(slow.is_empty(), "rounds that did not reach 90 % within 3 s: {slow:?} of {rounds}");
}
