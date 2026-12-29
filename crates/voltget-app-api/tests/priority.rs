// SPDX-License-Identifier: AGPL-3.0-only
//! Priority and the shared bandwidth policy, end to end through the Core API
//! with real HTTP transfers on loopback.
//!
//! Shares are measured as committed bytes over a window of seconds, so the
//! tolerances are wider than the policy's own virtual-time tests
//! (`voltget_core::limiter::policy`), which pin the arithmetic exactly. What
//! these prove is that the Core wires every download — every connection,
//! every link, through a proxy — into that policy as one job.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use voltget_app_api::queues::QueueId;
use voltget_app_api::{
    Acceleration, CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, Priority, ProxyInput, ProxyKind,
    VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin, TestProxy, TestProxyKind};

const MIB: u64 = 1024 * 1024;
const MIBF: f64 = 1024.0 * 1024.0;

fn adapter(id: u32, name: &str, ip: &str) -> NetInterface {
    NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: id,
        name: name.into(),
        description: "synthetic loopback adapter".into(),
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

fn two_links_available() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    async fn start(links: usize) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("voltget-priority-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        Self { core: Self::open(&dir, links).await, dir }
    }

    async fn open(dir: &std::path::Path, links: usize) -> VoltGetCore {
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        let mut adapters = vec![adapter(941, "Ethernet", "127.0.0.1")];
        if links > 1 {
            adapters.push(adapter(942, "Wi-Fi", "127.0.0.2"));
        }
        cfg.interfaces = InterfaceSource::Fixed(adapters);
        cfg.schedule_ticks = false;
        cfg.progress_interval = Duration::from_millis(50);
        VoltGetCore::start(cfg).await.unwrap()
    }

    async fn add(&self, url: String, priority: Priority) -> DownloadId {
        let mut req = CreateDownloadRequest::new(url, "");
        req.priority = priority;
        self.core.create_download(req).await.unwrap()
    }

    async fn done(&self, id: DownloadId) -> u64 {
        self.core.get_download(id).await.unwrap().summary.downloaded_bytes
    }

    async fn state(&self, id: DownloadId) -> DownloadState {
        self.core.get_download(id).await.unwrap().summary.state
    }

    async fn wait(&self, id: DownloadId, want: DownloadState) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.state(id).await != want {
            assert!(Instant::now() < deadline, "{id} never became {want:?}: {:?}", self.state(id).await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Bytes per second each download committed over `secs`.
    async fn rates(&self, ids: &[DownloadId], secs: f64) -> Vec<f64> {
        let mut before = Vec::new();
        for id in ids {
            before.push(self.done(*id).await);
        }
        let t0 = Instant::now();
        tokio::time::sleep(Duration::from_secs_f64(secs)).await;
        let elapsed = t0.elapsed().as_secs_f64();
        let mut out = Vec::new();
        for (id, b) in ids.iter().zip(before) {
            out.push((self.done(*id).await - b) as f64 / elapsed);
        }
        out
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn big() -> Behaviour {
    Behaviour::serving(Behaviour::pseudo_random(96 * MIB as usize))
}

fn mib(r: &[f64]) -> Vec<String> {
    r.iter().map(|b| format!("{:.2}", b / MIBF)).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn higher_priority_starts_first_in_a_queue() {
    let h = Harness::start(1).await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(256 * 1024));
    b.throttle_bps = Some(MIB);
    let origin = TestOrigin::start(b).await.unwrap();
    h.core.set_queue_max_active(QueueId::MAIN, 1).await.unwrap();
    h.core.stop_queue(QueueId::MAIN).await.unwrap();
    let low = h.add(origin.url("/low"), Priority::Low).await;
    let normal = h.add(origin.url("/normal"), Priority::Normal).await;
    let high = h.add(origin.url("/high"), Priority::High).await;
    let normal2 = h.add(origin.url("/normal2"), Priority::Normal).await;
    let mut events = h.core.subscribe_events();
    h.core.start_queue(QueueId::MAIN).await.unwrap();
    let mut order = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    while order.len() < 4 {
        assert!(Instant::now() < deadline, "only {order:?} started");
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Ok(CoreEvent::DownloadStateChanged { id, state: DownloadState::Probing, .. })) if !order.contains(&id) => order.push(id),
            _ => {}
        }
    }
    // High first; Normal in queue order; Low last.
    assert_eq!(order, vec![high, normal, normal2, low]);
}

/// A, B, D, I, J: shares under one global cap, and how they move when a
/// job pauses, resumes or is cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_global_cap_is_shared_by_priority_and_rebalances_at_once() {
    let h = Harness::start(1).await;
    let origin = TestOrigin::start(big()).await.unwrap();
    h.core.set_global_limit(Some(7 * MIB / 4)).await.unwrap();
    let high = h.add(origin.url("/h"), Priority::High).await;
    let normal = h.add(origin.url("/n"), Priority::Normal).await;
    let low = h.add(origin.url("/l"), Priority::Low).await;
    for id in [high, normal, low] {
        h.wait(id, DownloadState::Downloading).await;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = h.rates(&[high, normal, low], 5.0).await;
    // 1.75 MiB/s as 4:2:1 is 1.0, 0.5 and 0.25.
    assert!(r[0] > r[1] && r[1] > r[2], "High > Normal > Low: {:?}", mib(&r));
    assert!((2.5..=6.0).contains(&(r[0] / r[2])), "High:Low near 4: {:?}", mib(&r));
    assert!(r[2] > 0.12 * MIBF, "Low makes real progress: {:?}", mib(&r));
    assert!(r.iter().sum::<f64>() < 1.75 * MIBF * 1.15, "the cap holds: {:?}", mib(&r));

    // I: High paused — Normal and Low take its share, 2:1.
    h.core.pause(high).await.unwrap();
    h.wait(high, DownloadState::Paused).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let r = h.rates(&[normal, low], 4.0).await;
    assert!(r[0] + r[1] > 1.75 * MIBF * 0.8, "the freed share is used: {:?}", mib(&r));
    assert!((1.4..=3.0).contains(&(r[0] / r[1])), "{:?}", mib(&r));

    // Resumed: straight back to the largest share, no restart of the others.
    h.core.resume(high).await.unwrap();
    h.wait(high, DownloadState::Downloading).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = h.rates(&[high, normal, low], 4.0).await;
    assert!(r[0] > r[1] && r[1] > r[2], "{:?}", mib(&r));

    // D, J: High cancelled — the others expand into the whole cap.
    h.core.cancel(high).await.unwrap();
    h.wait(high, DownloadState::Cancelled).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let r = h.rates(&[normal, low], 4.0).await;
    assert!(r[0] + r[1] > 1.75 * MIBF * 0.8, "{:?}", mib(&r));

    // Cancel All under contention leaves nothing charging.
    let ids = h.core.cancel_all_candidates().await;
    assert_eq!(h.core.cancel_all(&ids).await.unwrap(), 2);
}

/// G, H: a download on sixteen connections over two links against one on a
/// single connection, same priority: same share.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn more_connections_and_more_links_do_not_buy_a_bigger_share() {
    if !two_links_available() {
        eprintln!("skipped: 127.0.0.2 is not bindable here");
        return;
    }
    let h = Harness::start(2).await;
    let wide = TestOrigin::start(big()).await.unwrap();
    let narrow = TestOrigin::start(big()).await.unwrap();
    h.core.set_global_limit(Some(2 * MIB)).await.unwrap();
    let a = h.add(wide.file_url(), Priority::Normal).await;
    let mut single = CreateDownloadRequest::new(narrow.file_url(), "");
    single.policy.acceleration = Some(Acceleration::SingleConnection);
    let b = h.core.create_download(single).await.unwrap();
    h.wait(a, DownloadState::Downloading).await;
    h.wait(b, DownloadState::Downloading).await;
    tokio::time::sleep(Duration::from_millis(2000)).await;
    let r = h.rates(&[a, b], 5.0).await;
    assert!((0.65..=1.5).contains(&(r[0] / r[1])), "job-level fairness: {:?}", mib(&r));
    let conns = h.core.get_download(a).await.unwrap().volt_boost.map(|v| v.active_connections).unwrap_or(0);
    h.core.pause_all().await.unwrap();
    // The origin records a response when it ends, and a request can outlast
    // this test's window under the cap: count once every response is over.
    let mut sources = wide.stats().bytes_by_source();
    for _ in 0..50 {
        if sources.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        sources = wide.stats().bytes_by_source();
    }
    eprintln!("wide job: {conns} connections, bytes by source {sources:?}");
    assert!(sources.len() == 2, "the wide job really used both links: {sources:?}");
}

/// E, 13: a priority change while downloading applies without restarting,
/// and the files still come out exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changing_priority_mid_download_moves_the_share_without_a_restart() {
    let h = Harness::start(1).await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(24 * MIB as usize))).await.unwrap();
    h.core.set_global_limit(Some(2 * MIB)).await.unwrap();
    let a = h.add(origin.url("/a"), Priority::Normal).await;
    let b = h.add(origin.url("/b"), Priority::Normal).await;
    h.wait(a, DownloadState::Downloading).await;
    h.wait(b, DownloadState::Downloading).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = h.rates(&[a, b], 3.0).await;
    assert!((0.7..=1.4).contains(&(r[0] / r[1])), "equal first: {:?}", mib(&r));

    let mut events = h.core.subscribe_events();
    h.core.set_download_priority(a, Priority::High).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = h.rates(&[a, b], 3.0).await;
    assert!((1.4..=3.2).contains(&(r[0] / r[1])), "High:Normal near 2 now: {:?}", mib(&r));
    // No restart: no state change for either download, only progress.
    while let Ok(ev) = events.try_recv() {
        if let CoreEvent::DownloadStateChanged { id, state, .. } = ev {
            assert!(id != a && id != b, "{id} changed state to {state:?}: the change restarted it");
        }
    }
    assert_eq!(h.core.get_download(a).await.unwrap().summary.priority, Priority::High);

    // Exact to the byte once the cap is lifted.
    h.core.set_global_limit(None).await.unwrap();
    for id in [a, b] {
        h.wait(id, DownloadState::Completed).await;
        let s = h.core.get_download(id).await.unwrap().summary;
        assert_eq!(std::fs::read(&s.destination).unwrap(), origin.body().as_ref());
    }
}

/// 24: priority through a configured proxy — and never around it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn priority_and_the_global_cap_hold_through_a_proxy() {
    let h = Harness::start(1).await;
    let origin = TestOrigin::start(big()).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    h.core
        .set_proxy(Some(ProxyInput { kind: ProxyKind::Http, host: "127.0.0.1".into(), port: proxy.addr.port(), username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    h.core.set_global_limit(Some(3 * MIB / 2)).await.unwrap();
    let high = h.add(origin.url("/h"), Priority::High).await;
    let low = h.add(origin.url("/l"), Priority::Low).await;
    h.wait(high, DownloadState::Downloading).await;
    h.wait(low, DownloadState::Downloading).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = h.rates(&[high, low], 5.0).await;
    assert!((2.5..=6.0).contains(&(r[0] / r[1])), "High:Low near 4 through the proxy: {:?}", mib(&r));
    assert!(r[0] + r[1] < 1.5 * MIBF * 1.15, "the cap holds: {:?}", mib(&r));
    assert!(proxy.stats.tunnels.load(Ordering::Relaxed) >= 2, "both went through the proxy");
    // Every byte the origin sent went to the proxy, never direct.
    let sources = origin.stats().sources();
    assert_eq!(sources.len(), 1, "{sources:?}");
    h.core.pause_all().await.unwrap();
}

/// K, 17: a queue's own limit and the global limit, together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_limit_holds_inside_the_global_limit() {
    let h = Harness::start(1).await;
    let origin = TestOrigin::start(big()).await.unwrap();
    let slow_q = h.core.create_queue("Slow", 4).await.unwrap();
    h.core.set_queue_limit(slow_q, Some(MIB / 2)).await.unwrap();
    h.core.set_global_limit(Some(2 * MIB)).await.unwrap();
    let req = |path: &str, p: Priority| {
        let mut r = CreateDownloadRequest::new(origin.url(path), "");
        r.queue = Some(slow_q);
        r.priority = p;
        r
    };
    let q1 = h.core.create_download(req("/q1", Priority::High)).await.unwrap();
    let q2 = h.core.create_download(req("/q2", Priority::Low)).await.unwrap();
    let main = h.add(origin.url("/m"), Priority::Normal).await;
    for id in [q1, q2, main] {
        h.wait(id, DownloadState::Downloading).await;
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = h.rates(&[q1, q2, main], 5.0).await;
    assert!(r[0] + r[1] < 0.5 * MIBF * 1.2, "the queue's 0.5 MiB/s holds: {:?}", mib(&r));
    assert!(r[0] > r[1], "priority inside the queue: {:?}", mib(&r));
    assert!(r[2] > 1.2 * MIBF, "the main-queue download gets the rest of the global cap: {:?}", mib(&r));
    assert!(r.iter().sum::<f64>() < 2.0 * MIBF * 1.15, "{:?}", mib(&r));
    h.core.pause_all().await.unwrap();
}

/// L: a download's own limit is a hard ceiling whatever its priority.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_downloads_own_limit_is_authoritative_even_at_high_priority() {
    let h = Harness::start(1).await;
    let origin = TestOrigin::start(big()).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.url("/h"), "");
    req.priority = Priority::High;
    req.policy.limit_bps = Some(MIB / 4);
    let high = h.core.create_download(req).await.unwrap();
    let low = h.add(origin.url("/l"), Priority::Low).await;
    h.core.set_global_limit(Some(2 * MIB)).await.unwrap();
    h.wait(high, DownloadState::Downloading).await;
    h.wait(low, DownloadState::Downloading).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = h.rates(&[high, low], 5.0).await;
    assert!(r[0] < 0.25 * MIBF * 1.2, "High is held at its own 0.25 MiB/s: {:?}", mib(&r));
    assert!(r[1] > 1.4 * MIBF, "Low uses what High cannot: {:?}", mib(&r));
    h.core.pause_all().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn priority_and_both_limits_survive_a_restart() {
    let h = Harness::start(1).await;
    let origin = TestOrigin::start(big()).await.unwrap();
    let mut later = CreateDownloadRequest::new(origin.file_url(), "");
    later.start_immediately = false;
    let id = h.core.create_download(later).await.unwrap();
    assert_eq!(h.core.get_download(id).await.unwrap().summary.priority, Priority::Normal, "Normal by default");
    h.core.set_download_priority(id, Priority::Low).await.unwrap();
    h.core.set_global_limit(Some(3 * MIB)).await.unwrap();
    h.core.set_global_upload_limit(Some(MIB)).await.unwrap();
    h.core.shutdown().await.unwrap();

    let again = Harness::open(&h.dir, 1).await;
    assert_eq!(again.get_download(id).await.unwrap().summary.priority, Priority::Low);
    let s = again.snapshot().await.settings;
    assert_eq!((s.global_limit_bps, s.global_upload_limit_bps), (Some(3 * MIB), Some(MIB)));
    assert!(again.set_global_upload_limit(Some(1)).await.is_err(), "the same bounds as the download limit");
    again.shutdown().await.unwrap();
}

/// A download's own limit is part of what the Core reports for it, and
/// changing it tells every window to re-read, as changing its priority does:
/// otherwise the row and Properties would keep showing the old limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_downloads_own_limit_is_reported_announced_and_kept() {
    let h = Harness::start(1).await;
    let origin = TestOrigin::start(big()).await.unwrap();
    let mut later = CreateDownloadRequest::new(origin.file_url(), "");
    later.start_immediately = false;
    let id = h.core.create_download(later).await.unwrap();
    assert_eq!(h.core.get_download(id).await.unwrap().summary.limit_bps, None, "unlimited by default");

    let mut events = h.core.subscribe_events();
    h.core.set_download_limit(id, Some(MIB)).await.unwrap();
    let announced = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(voltget_app_api::CoreEvent::ConfigurationChanged) = events.recv().await {
                return;
            }
        }
    })
    .await;
    assert!(announced.is_ok(), "set_download_limit must announce the change");
    assert_eq!(h.core.get_download(id).await.unwrap().summary.limit_bps, Some(MIB));
    assert_eq!(h.core.list_downloads().await[0].limit_bps, Some(MIB), "the list reports it too");
    h.core.shutdown().await.unwrap();

    let again = Harness::open(&h.dir, 1).await;
    assert_eq!(again.get_download(id).await.unwrap().summary.limit_bps, Some(MIB), "kept across a restart");
    again.set_download_limit(id, None).await.unwrap();
    assert_eq!(again.get_download(id).await.unwrap().summary.limit_bps, None);
    again.shutdown().await.unwrap();
}
