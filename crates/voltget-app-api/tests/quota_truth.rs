// SPDX-License-Identifier: AGPL-3.0-only
//! What a data quota counts, beside what crossed the link (104): the
//! quota's number against [`voltget_testserver::wire::WireLink`]'s, which
//! sees every byte that arrived, kept or not, before or after a close.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, DownloadSummary, InterfaceSource, QuotaInput, QuotaPeriod, QuotaScope, RetryTiming,
    VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::wire::{WireLink, WireSpec};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
const ETHERNET: &str = "127.0.0.1";
const WIFI: &str = "127.0.0.2";

fn adapter(index: u32, name: &str, ip: &str) -> NetInterface {
    NetInterface {
        id: InterfaceId::new(index),
        ipv6_if_index: index,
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

struct Bed {
    dir: PathBuf,
    core: VoltGetCore,
    origin: TestOrigin,
    link: WireLink,
}

impl Drop for Bed {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn quota(scope: QuotaScope) -> QuotaInput {
    QuotaInput { scope, period: QuotaPeriod::Monthly(1), limit_bytes: 4096 * MIB, enabled: true, action: Default::default(), warn_percent: None }
}

impl Bed {
    /// A Core behind a measured link, quotas counted once a second as in the
    /// product, over everything and over each adapter.
    async fn new(b: Behaviour, spec: WireSpec, adapters: Vec<NetInterface>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("voltget-truth-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let origin = TestOrigin::start(b).await.unwrap();
        let link = WireLink::start(origin.addr(), spec).await.unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(adapters.clone());
        cfg.schedule_ticks = false;
        cfg.retry_timing = RetryTiming { base: Duration::from_millis(100), cap: Duration::from_millis(400), tick: Duration::from_secs(1) };
        let core = VoltGetCore::start(cfg).await.unwrap();
        // Through the link as a proxy: so the product can tell how far away
        // the origin is.
        let port = link.addr().port();
        core.set_proxy(Some(serde_json::from_value(serde_json::json!({ "kind": "socks5", "host": "127.0.0.1", "port": port })).unwrap())).await.unwrap();
        core.add_quota(quota(QuotaScope::All)).await.unwrap();
        for a in &adapters {
            core.add_quota(quota(QuotaScope::Adapter(a.name.clone()))).await.unwrap();
        }
        Self { dir, core, origin, link }
    }

    async fn add(&self, path: &str) -> DownloadId {
        let url = self.origin.url(path);
        self.core.create_download(CreateDownloadRequest::new(url, "")).await.unwrap()
    }

    async fn until(&self, id: DownloadId, what: &str, pred: impl Fn(&DownloadSummary) -> bool) -> DownloadSummary {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let s = self.core.get_download(id).await.unwrap().summary;
            if pred(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "never {what}: {:?} {} bytes {:?}", s.state, s.downloaded_bytes, s.error);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The quotas' counts once everything is in and counted: over
    /// everything, then each adapter's; and what crossed likewise.
    async fn counts(&self, clients: &[&str]) -> (Vec<u64>, Vec<u64>) {
        self.link.settled(Duration::from_millis(400)).await;
        tokio::time::sleep(Duration::from_millis(2300)).await;
        let used = self.core.quotas().await.iter().map(|q| q.used_bytes).collect();
        let mut crossed = vec![self.link.crossed()];
        crossed.extend(clients.iter().map(|c| self.link.crossed_to(c.parse::<IpAddr>().unwrap())));
        (used, crossed)
    }
}

fn served(len: u64) -> Behaviour {
    Behaviour::serving(Behaviour::pseudo_random(len as usize))
}

fn line() -> WireSpec {
    WireSpec { rtt: Duration::from_millis(30), bps: 6 * MIB, window: 1024 * 1024, queue: Duration::from_millis(60) }
}

fn ethernet() -> Vec<NetInterface> {
    vec![adapter(1041, "Ethernet", ETHERNET)]
}

#[derive(Debug, Clone, Copy)]
enum Story {
    Plain,
    PausedAndResumed,
    /// Paused early and resumed at once on a fast line: the second run has
    /// moved more than the first within a second.
    Overtaken,
    Removed,
    ManySmall,
    Together,
    TwoNetworks,
}

/// Runs a story; the quotas' counts and what crossed, both as
/// [`Bed::counts`] gives them.
async fn tell(story: Story) -> (Vec<u64>, Vec<u64>) {
    use Story::*;
    let done = |s: &DownloadSummary| s.state == DownloadState::Completed;
    let fast = WireSpec { bps: 40 * MIB, queue: Duration::from_millis(30), ..line() };
    let (len, spec, adapters) = match story {
        Overtaken => (48 * MIB, fast, ethernet()),
        ManySmall => (300 * 1024, fast, ethernet()),
        Together => (6 * MIB, line(), ethernet()),
        TwoNetworks => (24 * MIB, line(), vec![adapter(1041, "Ethernet", ETHERNET), adapter(1042, "Wi-Fi", WIFI)]),
        _ => (16 * MIB, line(), ethernet()),
    };
    let clients: &[&str] = if matches!(story, TwoNetworks) { &[ETHERNET, WIFI] } else { &[ETHERNET] };
    let bed = Bed::new(served(len), spec, adapters).await;
    match story {
        Plain | TwoNetworks => {
            let id = bed.add("/file").await;
            bed.until(id, "finish", done).await;
        }
        PausedAndResumed | Overtaken | Removed => {
            let id = bed.add("/file").await;
            let first = if matches!(story, Overtaken) { 2 * MIB } else { 5 * MIB };
            bed.until(id, "get going", |s| s.downloaded_bytes >= first).await;
            if matches!(story, Removed) {
                bed.core.cancel(id).await.unwrap();
            } else {
                bed.core.pause(id).await.unwrap();
                bed.until(id, "pause", |s| s.state == DownloadState::Paused).await;
                bed.core.resume(id).await.unwrap();
                bed.until(id, "finish", done).await;
            }
        }
        ManySmall => {
            for i in 0..12 {
                let id = bed.add(&format!("/file?{i}")).await;
                bed.until(id, "finish", done).await;
            }
        }
        Together => {
            let mut ids = Vec::new();
            for i in 0..4 {
                ids.push(bed.add(&format!("/file?{i}")).await);
            }
            for id in ids {
                bed.until(id, "finish", done).await;
            }
        }
    }
    let c = bed.counts(clients).await;
    bed.core.shutdown().await.unwrap();
    c
}

/// One simulated line at a time: side by side they starve each other, and
/// a round trip is then measured with the wait for a processor in it.
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Every quota's count is what crossed, over everything and over each
/// adapter: never less by more than 5 %, the estimate may add up to 15 %
/// (each plus a little for small stories).
async fn holds(story: Story) {
    let _one = ONE.lock().await;
    let (used, crossed) = tell(story).await;
    println!("{story:?}: counted {used:?}, crossed {crossed:?}");
    for (u, c) in used.iter().zip(&crossed) {
        assert!(u + c * 5 / 100 + 64 * 1024 >= *c, "{story:?}: counted {used:?}, less than crossed: {crossed:?}");
        assert!(*u <= c * 115 / 100 + 64 * 1024, "{story:?}: counted {used:?}, more than crossed: {crossed:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quota_counts_what_crossed() {
    holds(Story::Plain).await;
}

/// Before 104 about 13 % was missing: what the pause left on its way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quota_counts_what_a_pause_left_on_its_way() {
    holds(Story::PausedAndResumed).await;
}

/// Before 104 about 28 % was missing: the second run had overtaken the
/// first's count before the next look at it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quota_counts_both_runs_of_a_download_resumed_at_once() {
    holds(Story::Overtaken).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quota_counts_a_download_that_was_removed() {
    holds(Story::Removed).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quota_counts_many_small_downloads() {
    holds(Story::ManySmall).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quota_counts_downloads_side_by_side() {
    holds(Story::Together).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_adapters_quota_counts_what_its_adapter_carried() {
    if std::net::TcpListener::bind((WIFI, 0)).is_err() {
        eprintln!("skipped: this machine has no second loopback address");
        return;
    }
    holds(Story::TwoNetworks).await;
}

/// The last second before the app closes, and what its connections still
/// had when they closed, is in the count the next start finds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_the_app_keeps_the_last_count() {
    let _one = ONE.lock().await;
    let bed = Bed::new(served(64 * MIB), line(), ethernet()).await;
    let id = bed.add("/file").await;
    bed.until(id, "get going", |s| s.downloaded_bytes >= 8 * MIB).await;
    bed.core.shutdown().await.unwrap();
    let crossed = bed.link.settled(Duration::from_millis(400)).await;
    let mut cfg = CoreConfig::new(bed.dir.join("state"), bed.dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    let again = VoltGetCore::start(cfg).await.unwrap();
    let used = again.quotas().await[0].clone();
    again.shutdown().await.unwrap();
    println!("closing: counted {} ({} estimated), crossed {crossed}", used.used_bytes, used.estimated_bytes);
    assert!(used.estimated_bytes > 0 && used.estimated_bytes < used.used_bytes, "{used:?}");
    assert!(used.used_bytes + crossed * 5 / 100 >= crossed && used.used_bytes <= crossed * 115 / 100, "counted {}, crossed {crossed}", used.used_bytes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement: prints a table"]
async fn the_table() {
    let trials: usize = std::env::var("TRAFFIC_TRIALS").ok().and_then(|s| s.parse().ok()).unwrap_or(3);
    println!("{:<20} {:>10} {:>10} {:>8}   per adapter (counted / crossed)", "story", "crossed", "counted", "error");
    use Story::*;
    for story in [Plain, PausedAndResumed, Overtaken, Removed, ManySmall, Together, TwoNetworks] {
        for _ in 0..trials {
            let (used, crossed) = tell(story).await;
            let err = |u: u64, c: u64| (u as f64 / c as f64 - 1.0) * 100.0;
            let each: Vec<String> = used.iter().zip(&crossed).skip(1).map(|(u, c)| format!("{u} / {c} ({:+.1}%)", err(*u, *c))).collect();
            println!("{:<20} {:>10} {:>10} {:>+7.2}%   {}", format!("{story:?}"), crossed[0], used[0], err(used[0], crossed[0]), each.join("  "));
        }
    }
}
