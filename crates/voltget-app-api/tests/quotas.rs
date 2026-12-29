// SPDX-License-Identifier: AGPL-3.0-only
//! Data quotas through the public Core API: what a used-up quota holds back,
//! that nothing it holds is failed, what it lets through, and that its count
//! survives a restart. Period arithmetic (DST, time zones, resets) is proven
//! in `quota.rs`'s unit tests; here periods are monthly so none ends mid-test.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{
    CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadState, DownloadSummary, InterfaceSource, MeteredPolicy,
    QuotaAction, QuotaInput, QuotaPeriod, QuotaScope, RetryTiming, VoltGetCore, WaitReason,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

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

fn alias_bindable(ip: &str) -> bool {
    std::net::TcpListener::bind(format!("{ip}:0")).is_ok()
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("voltget-quota-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn start_with(dir: &Path, adapters: Vec<NetInterface>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(adapters);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    // Quotas are counted on the retry ticker.
    cfg.retry_timing = RetryTiming { base: Duration::from_millis(100), cap: Duration::from_millis(400), tick: Duration::from_millis(50) };
    let online = Arc::new(AtomicBool::new(true));
    cfg.network_probe = Some(Arc::new(move || online.load(Ordering::Relaxed)));
    VoltGetCore::start(cfg).await.unwrap()
}

async fn start(dir: &Path) -> VoltGetCore {
    start_with(dir, vec![adapter(981, "Ethernet", "127.0.0.1")]).await
}

async fn until(core: &VoltGetCore, id: DownloadId, what: &str, pred: impl Fn(&DownloadSummary) -> bool) -> DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if pred(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {:?} {:?} {} bytes {:?}", s.state, s.waiting, s.downloaded_bytes, s.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn monthly(scope: QuotaScope, limit: u64) -> QuotaInput {
    QuotaInput { scope, period: QuotaPeriod::Monthly(1), limit_bytes: limit, enabled: true, action: Default::default(), warn_percent: None }
}

/// An origin whose whole bandwidth is `bps`, however many connections share
/// it: more connections cannot outrun the quota tick.
fn slow(len: usize, bps: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len));
    b.origin_capacity_bps = Some(bps);
    b
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_used_up_quota_holds_downloads_back_and_fails_none_of_them() {
    let dir = scratch("global");
    let origin = TestOrigin::start(slow(6 * MIB as usize, MIB)).await.unwrap();
    let core = start(&dir.0).await;
    let quota = core.add_quota(monthly(QuotaScope::All, 2 * MIB)).await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();

    let s = until(&core, id, "wait for the quota", |s| s.waiting == Some(WaitReason::Quota)).await;
    assert_eq!(s.state, DownloadState::Queued, "a used-up quota is a wait, not a failure");
    assert!(s.error.is_none());
    assert!(s.waiting_until_unix_ms.is_some(), "the row says when the quota resets");
    let used = core.quotas().await.into_iter().find(|q| q.quota.id == quota).unwrap();
    assert!(used.exhausted);
    // Enforced within a tick: at 1 MiB/s, at most about a second past the limit.
    let over = used.used_bytes.saturating_sub(2 * MIB);
    eprintln!("overshoot: {over} bytes past a {} byte quota", 2 * MIB);
    assert!(over <= 2 * MIB, "overshoot {over}");

    // Another download is held back before it asks the origin anything.
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    let other = core.create_download(CreateDownloadRequest::new(origin.url("/file?second"), "")).await.unwrap();
    until(&core, other, "wait for the quota too", |s| s.waiting == Some(WaitReason::Quota)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), asked, "nothing held back reached the origin");

    // The user allows more for this month: both go on, and finish intact.
    core.allow_quota_overrun(quota).await.unwrap();
    let a = until(&core, id, "finish", |s| s.state == DownloadState::Completed).await;
    let b = until(&core, other, "finish", |s| s.state == DownloadState::Completed).await;
    for s in [a, b] {
        assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(origin.body().as_ref()));
    }
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_used_up_quota_is_still_used_up_after_a_restart() {
    let dir = scratch("restart");
    let origin = TestOrigin::start(slow(4 * MIB as usize, 2 * MIB)).await.unwrap();
    let id = {
        let core = start(&dir.0).await;
        core.add_quota(monthly(QuotaScope::All, MIB)).await.unwrap();
        let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
        until(&core, id, "wait for the quota", |s| s.waiting == Some(WaitReason::Quota)).await;
        core.shutdown().await.unwrap();
        id
    };
    let core = start(&dir.0).await;
    let used = core.quotas().await[0].clone();
    assert!(used.exhausted && used.used_bytes >= MIB, "the count came back: {used:?}");
    // Still wanted after the restart, it is held back again rather than
    // started.
    let s = until(&core, id, "wait for the quota again", |s| s.waiting == Some(WaitReason::Quota)).await;
    assert_eq!(s.state, DownloadState::Queued);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_quota_holds_only_its_own_queue() {
    let dir = scratch("queue");
    let origin = TestOrigin::start(slow(3 * MIB as usize, 4 * MIB)).await.unwrap();
    let core = start(&dir.0).await;
    let night = core.create_queue("Night", 2).await.unwrap();
    core.add_quota(monthly(QuotaScope::Queue(night), MIB)).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.url("/file?night"), "");
    req.queue = Some(night);
    let in_night = core.create_download(req).await.unwrap();
    until(&core, in_night, "wait for its queue's quota", |s| s.waiting == Some(WaitReason::Quota)).await;
    let in_main = core.create_download(CreateDownloadRequest::new(origin.url("/file?main"), "")).await.unwrap();
    let s = until(&core, in_main, "finish", |s| s.state.is_terminal()).await;
    assert_eq!(s.state, DownloadState::Completed, "the main queue is not the night queue: {:?}", s.error);
    assert_eq!(core.get_download(in_night).await.unwrap().summary.waiting, Some(WaitReason::Quota));
    core.shutdown().await.unwrap();
}

/// A metered adapter's quota takes only that adapter away: the download
/// carries on over the other one and finishes, and a download that may use
/// only the used-up adapter waits rather than fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_adapter_quota_takes_only_that_adapter_away() {
    if !alias_bindable("127.0.0.2") {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    let dir = scratch("adapter");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * MIB as usize));
    // Each adapter a link of its own capacity, so both carry a share.
    b.link_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), 2 * MIB), ("127.0.0.2".parse().unwrap(), 2 * MIB)];
    let origin = TestOrigin::start(b).await.unwrap();
    let (eth, cell) = (adapter(982, "Ethernet", "127.0.0.1"), adapter(983, "Cellular", "127.0.0.2"));
    let core = start_with(&dir.0, vec![eth, cell]).await;
    core.add_quota(monthly(QuotaScope::Adapter("cellular".into()), MIB)).await.unwrap();

    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = until(&core, id, "finish", |s| s.state.is_terminal()).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(origin.body().as_ref()));
    let q = core.quotas().await[0].clone();
    assert!(q.exhausted, "Cellular carried its share until the quota: {q:?}");
    // What Cellular carried stopped near the quota; Ethernet carried the rest.
    let d = core.get_download(id).await.unwrap();
    let by = |n: &str| d.per_interface.iter().filter(|c| c.interface_name == n).map(|c| c.bytes).sum::<u64>();
    eprintln!("Ethernet {} bytes, Cellular {} bytes", by("Ethernet"), by("Cellular"));
    assert!(by("Cellular") <= 3 * MIB, "Cellular went on after its quota: {}", by("Cellular"));
    assert!(by("Ethernet") >= 4 * MIB);

    // Pinned to Cellular alone: it waits for the quota, it does not fail.
    let mut req = CreateDownloadRequest::new(origin.url("/file?pinned"), "");
    req.policy.interfaces.pinned = Some(983);
    let pinned = core.create_download(req).await.unwrap();
    let s = until(&core, pinned, "wait for Cellular's quota", |s| s.waiting == Some(WaitReason::Quota)).await;
    assert_eq!(s.state, DownloadState::Queued);
    assert!(s.error.is_none());
    core.shutdown().await.unwrap();
}

/// The metered-networks quota counts what every metered adapter carries and,
/// used up, takes every metered adapter away; the download carries on over
/// the unmetered one and fails nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metered_networks_quota_takes_every_metered_adapter_away() {
    if !alias_bindable("127.0.0.2") {
        eprintln!("skipped: 127.0.0.2 is not bindable on this host");
        return;
    }
    let dir = scratch("metered");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * MIB as usize));
    b.link_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), 2 * MIB), ("127.0.0.2".parse().unwrap(), 2 * MIB)];
    let origin = TestOrigin::start(b).await.unwrap();
    let eth = adapter(984, "Ethernet", "127.0.0.1");
    let mut hotspot = adapter(985, "Phone Hotspot", "127.0.0.2");
    hotspot.metered_hint = MeteredHint::LikelyMetered;
    let core = start_with(&dir.0, vec![eth, hotspot]).await;
    // Metered adapters may join downloads; the quota is what limits them.
    core.set_metered_networks(MeteredPolicy::Always).await.unwrap();
    core.add_quota(monthly(QuotaScope::Metered, MIB)).await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = until(&core, id, "finish", |s| s.state.is_terminal()).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(origin.body().as_ref()));
    let q = core.quotas().await[0].clone();
    assert!(q.exhausted, "{q:?}");
    let d = core.get_download(id).await.unwrap();
    let by = |n: &str| d.per_interface.iter().filter(|c| c.interface_name == n).map(|c| c.bytes).sum::<u64>();
    eprintln!("Ethernet {} bytes, hotspot {} bytes", by("Ethernet"), by("Phone Hotspot"));
    assert!(by("Phone Hotspot") <= 3 * MIB, "the hotspot went on after the quota: {}", by("Phone Hotspot"));
    assert!(by("Ethernet") >= 4 * MIB);
    core.shutdown().await.unwrap();
}

/// A quota that only warns holds nothing back and says so once when its
/// share is passed and once when its limit is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quota_that_only_warns_holds_nothing_and_says_so() {
    let dir = scratch("warn");
    let origin = TestOrigin::start(slow(6 * MIB as usize, 4 * MIB)).await.unwrap();
    let core = start(&dir.0).await;
    let mut events = core.subscribe_events();
    let input = QuotaInput { action: QuotaAction::Warn, warn_percent: Some(50), ..monthly(QuotaScope::All, 2 * MIB) };
    core.add_quota(input).await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = until(&core, id, "finish", |s| s.state.is_terminal()).await;
    assert_eq!(s.state, DownloadState::Completed, "a warning quota never holds: {:?}", s.error);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut warned = Vec::new();
    while let Ok(ev) = events.try_recv() {
        if let CoreEvent::QuotaWarning(w) = ev {
            warned.push(w.reached_limit);
        }
    }
    assert_eq!(warned, [false, true], "the share, then the limit, each once");
    let q = core.quotas().await[0].clone();
    assert!(q.warning && !q.exhausted, "{q:?}");
    core.shutdown().await.unwrap();
}

/// All the origin sent: the bodies, and each answer's head (never more than
/// 512 bytes here), which a quota counts as well (104).
fn sent(origin: &TestOrigin) -> u64 {
    origin.stats().body_bytes_sent.load(Ordering::Relaxed) + 512 * origin.stats().requests().len() as u64
}

/// The time a server thinks before it answers is not time in which bytes
/// were under way. Until 104 what a cut response still had coming was
/// estimated as the link's rate over the whole wait for its head: on a busy
/// machine (2026-12-12) a 4 MiB file counted 4,586,086 bytes of 4,300,800
/// sent. With a server that thinks for 250 ms it was so every time: 35.7 MB
/// of 33.8.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_thinks_is_not_counted_as_traffic() {
    let dir = scratch("thinks");
    let mut b = slow(32 * MIB as usize, 16 * MIB);
    b.response_delay = Some(Duration::from_millis(250));
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    core.add_quota(monthly(QuotaScope::All, 1024 * MIB)).await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = until(&core, id, "finish", |s| s.state.is_terminal()).await;
    assert_eq!(s.state, DownloadState::Completed);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (used, sent) = (core.quotas().await[0].used_bytes, sent(&origin));
    eprintln!("counted {used} of {sent} sent for a {} byte file", 32 * MIB);
    assert!(used >= 32 * MIB && used <= sent, "counted {used}, more than the {sent} sent");
    core.shutdown().await.unwrap();
}

/// What a quota counts is the traffic: the whole file for one download, and
/// not much more (what was fetched twice after a cut and the responses'
/// heads are in it; TCP/IP's own headers are not).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quota_counts_network_traffic() {
    let dir = scratch("traffic");
    let origin = TestOrigin::start(slow(4 * MIB as usize, 8 * MIB)).await.unwrap();
    let core = start(&dir.0).await;
    core.add_quota(monthly(QuotaScope::All, 1024 * MIB)).await.unwrap();
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = until(&core, id, "finish", |s| s.state.is_terminal()).await;
    assert_eq!(s.state, DownloadState::Completed);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let used = core.quotas().await[0].used_bytes;
    eprintln!("counted {used} for a {} byte file", 4 * MIB);
    assert!(used >= 4 * MIB, "counted {used}, less than the file");
    // Cuts on a busy machine send a part twice, so the bound is what the
    // origin sent, which the count can never pass; the 5 % is for a run
    // without any.
    let sent = sent(&origin);
    assert!(used <= sent.max(4 * MIB + 4 * MIB / 20), "counted {used}, more than the {sent} sent");
    let d = core.get_download(id).await.unwrap();
    assert!(d.per_interface.iter().all(|c| c.received_bytes >= c.bytes), "{:?}", d.per_interface);
    core.shutdown().await.unwrap();
}
