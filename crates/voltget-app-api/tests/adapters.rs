// SPDX-License-Identifier: AGPL-3.0-only
//! Multi-WAN through the Core: which adapters a download may use, and what
//! happens to a running download when that changes.
//!
//! Loopback aliases act as adapters (127.0.0.1, .2, .3), the Core reads a
//! live adapter list (`InterfaceSource::Dynamic`), and the origin records
//! which source address it served, and when. That record is the evidence:
//! "never received traffic" is checked on the server side, not inferred from
//! what the client believes it did.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CoreEvent, CreateDownloadRequest, DownloadErrorKind, DownloadId, DownloadState, DownloadSummary, InterfacePolicy,
    InterfaceSource, MediaKind, MediaQuality, MediaRequest, MeteredPolicy, RetryPolicy, RetryTiming, VoltGetCore,
};
use voltget_core::interfaces::{DefaultRoutes, InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, Route, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn adapter(index: u32, name: &str, ip: &str) -> NetInterface {
    NetInterface {
        id: InterfaceId::new(index),
        ipv6_if_index: index,
        name: name.into(),
        description: format!("synthetic adapter on {ip}"),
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

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
    list: Arc<RwLock<Vec<NetInterface>>>,
}

impl Harness {
    async fn start(adapters: Vec<NetInterface>) -> Self {
        let h = Self::start_with(adapters, RetryTiming { tick: Duration::from_millis(50), ..RetryTiming::default() }).await;
        h.core.set_retry_policy(RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
        h
    }

    /// Retries on, as the app has them by default, on `timing`.
    async fn start_with(adapters: Vec<NetInterface>, timing: RetryTiming) -> Self {
        Self::start_routed(adapters, timing, None).await
    }

    /// With the way out over the adapter `route` names, when given.
    async fn start_routed(adapters: Vec<NetInterface>, timing: RetryTiming, route: Option<Arc<AtomicU32>>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-adapters-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let list = Arc::new(RwLock::new(adapters));
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Dynamic(list.clone());
        cfg.progress_interval = Duration::from_millis(50);
        cfg.schedule_ticks = false;
        // The adapter check shares the retry ticker.
        cfg.retry_timing = timing;
        cfg.network_probe = Some(Arc::new(|| true));
        if let Some(route) = route {
            cfg.route_probe = Some(Arc::new(move || DefaultRoutes { v4: Some(route.load(Ordering::SeqCst)), v6: None }));
        }
        let core = VoltGetCore::start(cfg).await.unwrap();
        Self { core, dir, list }
    }

    fn set_adapters(&self, adapters: Vec<NetInterface>) {
        *self.list.write().unwrap() = adapters;
    }

    async fn add(&self, url: String, policy: InterfacePolicy) -> DownloadId {
        let mut req = CreateDownloadRequest::new(url, "");
        req.policy.interfaces = policy;
        self.core.create_download(req).await.unwrap()
    }

    async fn wait_bytes(&self, id: DownloadId, at_least: u64) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let s = self.core.get_download(id).await.unwrap().summary;
            if s.downloaded_bytes >= at_least {
                return;
            }
            assert!(!s.state.is_terminal(), "ended early: {:?} {:?}", s.state, s.error);
            assert!(Instant::now() < deadline, "stuck at {} bytes", s.downloaded_bytes);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn finish(&self, id: DownloadId) -> voltget_app_api::DownloadSummary {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let s = self.core.get_download(id).await.unwrap().summary;
            if s.state.is_terminal() {
                return s;
            }
            assert!(Instant::now() < deadline, "did not finish: {:?}", s.state);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Windows' interface numbers are not stable: an adapter re-plugged or
/// re-enabled may come back under another (O-NET-D3a). An exclusion follows
/// the adapter to its new number, and the adapter that takes its old number
/// over is not the one excluded once the excluded one is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_excluded_adapter_stays_excluded_under_a_new_interface_number() {
    let h = Harness::start(vec![adapter(5, "Ethernet", "127.0.0.1"), adapter(6, "Phone", "127.0.0.1")]).await;
    h.core.set_interface_policy(InterfacePolicy { excluded: vec![6], ..Default::default() }).await.unwrap();
    let mut req = CreateDownloadRequest::new("http://127.0.0.1:9/waits.bin", "");
    req.start_immediately = false;
    req.policy.interfaces = InterfacePolicy { pinned: Some(6), ..Default::default() };
    let pinned = h.core.create_download(req).await.unwrap();
    // A few ticks: the Core has seen which adapter each number is.
    tokio::time::sleep(Duration::from_millis(400)).await;
    // The phone is plugged in again: Windows numbers it 9 and gives 6 to
    // another adapter.
    h.set_adapters(vec![adapter(5, "Ethernet", "127.0.0.1"), adapter(9, "Phone", "127.0.0.1"), adapter(6, "Ethernet 2", "127.0.0.1")]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let excluded = h.core.settings().await.default_interfaces.excluded;
        if excluded == vec![9] {
            break;
        }
        assert!(Instant::now() < deadline, "the exclusion stayed on the old number: {excluded:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pin = h.core.get_download(pinned).await.unwrap();
    assert_eq!(pin.interface_policy.pinned, Some(9), "a download pinned to the phone stays pinned to it");
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn origin_behaviour(size: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.throttle_bps = Some(2_000_000);
    b
}

/// Bytes the origin served to `source` in responses that started after `t`.
fn served_from(origin: &TestOrigin, source: &str, after: Instant) -> u64 {
    let ip: IpAddr = source.parse().unwrap();
    origin
        .stats()
        .spans()
        .iter()
        .filter(|s| s.source == ip && s.first_byte.is_some_and(|f| f >= after))
        .map(|s| s.end - s.start)
        .sum()
}

/// Bytes still flowing to `source` after `t`, in any response.
fn flowing_after(origin: &TestOrigin, source: &str, t: Instant) -> u64 {
    let ip: IpAddr = source.parse().unwrap();
    origin
        .stats()
        .spans()
        .iter()
        .filter(|s| s.source == ip && s.last_byte.is_some_and(|l| l > t))
        .map(|s| s.end - s.start)
        .sum()
}

fn exact(s: &voltget_app_api::DownloadSummary, origin: &TestOrigin) -> bool {
    std::fs::read(&s.destination).map(|b| b == origin.body()).unwrap_or(false)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_adapter_that_disconnects_stops_and_one_that_reconnects_rejoins() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    let (a, b) = (adapter(911, "Ethernet", "127.0.0.1"), adapter(912, "Wi-Fi", "127.0.0.2"));
    // Each adapter on a line of its own. Without one, Ethernet alone climbed
    // to as many 2 MB/s connections as it liked and finished the ~22 MB left
    // about half a second after Wi-Fi came back: about what the way back takes
    // under load (the Core notices on its adapter tick, the session at its
    // next one), so Wi-Fi sometimes carried nothing. With the lines, what is
    // left takes seconds however many connections run.
    let mut behaviour = origin_behaviour(64 * MIB);
    behaviour.link_capacity_by_source = vec![("127.0.0.1".parse().unwrap(), 6_000_000), ("127.0.0.2".parse().unwrap(), 6_000_000)];
    let origin = TestOrigin::start(behaviour).await.unwrap();
    let h = Harness::start(vec![a.clone(), b.clone()]).await;
    let id = h.add(origin.file_url(), InterfacePolicy::default()).await;
    h.wait_bytes(id, 8 * MIB).await;

    // Wi-Fi drops.
    h.set_adapters(vec![a.clone()]);
    let gone = Instant::now();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let grace = gone + Duration::from_millis(500);
    assert_eq!(flowing_after(&origin, "127.0.0.2", grace), 0, "a disconnected adapter kept receiving");

    // Wi-Fi comes back and rejoins the same download.
    let left = 64 * MIB - h.core.get_download(id).await.unwrap().summary.downloaded_bytes;
    h.set_adapters(vec![a, b]);
    let back = Instant::now();
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert!(exact(&s, &origin));
    let carried = served_from(&origin, "127.0.0.2", back);
    assert!(carried > MIB, "the adapter did not rejoin: it carried {carried} bytes of the {left} left when it came back");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_address_after_a_reconnect_is_used_and_the_old_one_is_not() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    let a = adapter(911, "Ethernet", "127.0.0.1");
    let origin = TestOrigin::start(origin_behaviour(64 * MIB)).await.unwrap();
    let h = Harness::start(vec![a.clone(), adapter(912, "Wi-Fi", "127.0.0.2")]).await;
    let id = h.add(origin.file_url(), InterfacePolicy::default()).await;
    h.wait_bytes(id, 8 * MIB).await;

    // Same adapter, new DHCP lease.
    h.set_adapters(vec![a, adapter(912, "Wi-Fi", "127.0.0.3")]);
    let moved = Instant::now();
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert!(exact(&s, &origin));
    assert_eq!(flowing_after(&origin, "127.0.0.2", moved + Duration::from_millis(500)), 0, "the old address was still used");
    assert!(served_from(&origin, "127.0.0.3", moved) > MIB, "the new address was not used");
    // One adapter, one entry in the credit.
    let details = h.core.get_download(id).await.unwrap();
    let ids: Vec<u32> = details.per_interface.iter().map(|c| c.interface_id).collect();
    assert!(ids.iter().filter(|i| **i == 912).count() <= 1, "{ids:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_newly_available_adapter_joins_a_long_download() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    let a = adapter(911, "Ethernet", "127.0.0.1");
    let origin = TestOrigin::start(origin_behaviour(64 * MIB)).await.unwrap();
    let h = Harness::start(vec![a.clone()]).await;
    let id = h.add(origin.file_url(), InterfacePolicy::default()).await;
    h.wait_bytes(id, 8 * MIB).await;

    h.set_adapters(vec![a, adapter(913, "USB tether", "127.0.0.3")]);
    let arrived = Instant::now();
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert!(exact(&s, &origin));
    assert!(served_from(&origin, "127.0.0.3", arrived) > MIB, "the new adapter never joined");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn excluding_an_adapter_mid_download_takes_effect_and_it_never_carries_again() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    let origin = TestOrigin::start(origin_behaviour(64 * MIB)).await.unwrap();
    let h = Harness::start(vec![adapter(911, "Ethernet", "127.0.0.1"), adapter(912, "Wi-Fi", "127.0.0.2")]).await;
    let id = h.add(origin.file_url(), InterfacePolicy::default()).await;
    h.wait_bytes(id, 8 * MIB).await;

    h.core
        .set_download_interfaces(id, InterfacePolicy { excluded: vec![912], ..Default::default() })
        .await
        .unwrap();
    let excluded = Instant::now();
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert!(exact(&s, &origin));
    assert_eq!(flowing_after(&origin, "127.0.0.2", excluded + Duration::from_millis(500)), 0);

    // A global exclusion keeps it out of the next download from the start.
    h.core
        .set_interface_policy(InterfacePolicy { excluded: vec![912], ..Default::default() })
        .await
        .unwrap();
    let before = Instant::now();
    let id = h.add(origin.file_url(), InterfacePolicy::default()).await;
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(served_from(&origin, "127.0.0.2", before), 0, "a globally excluded adapter was used");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pinned_download_uses_its_adapter_only_and_fails_closed_without_it() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    let origin = TestOrigin::start(origin_behaviour(24 * MIB)).await.unwrap();
    let h = Harness::start(vec![adapter(911, "Ethernet", "127.0.0.1"), adapter(912, "Wi-Fi", "127.0.0.2")]).await;
    let pin = InterfacePolicy { pinned: Some(912), ..Default::default() };
    let started = Instant::now();
    let id = h.add(origin.file_url(), pin.clone()).await;
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(served_from(&origin, "127.0.0.1", started), 0, "a pinned download used another adapter");
    assert!(served_from(&origin, "127.0.0.2", started) > 0);

    // The pinned adapter is gone: the download says so, and nothing else is used.
    h.set_adapters(vec![adapter(911, "Ethernet", "127.0.0.1")]);
    let later = Instant::now();
    let id = h.add(origin.file_url(), pin).await;
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Failed);
    let e = s.error.unwrap();
    assert_eq!(e.kind, DownloadErrorKind::NoInterface);
    assert!(e.message.contains("pinned"), "{}", e.message);
    assert_eq!(served_from(&origin, "127.0.0.1", later), 0);

    // A pin is per download, and contradictory policies are refused.
    assert!(h.core.set_interface_policy(InterfacePolicy { pinned: Some(911), ..Default::default() }).await.is_err());
    assert!(h
        .core
        .set_download_interfaces(id, InterfacePolicy { pinned: Some(911), excluded: vec![911], ..Default::default() })
        .await
        .is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_inspector_reports_each_link() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    let origin = TestOrigin::start(origin_behaviour(64 * MIB)).await.unwrap();
    let h = Harness::start(vec![adapter(911, "Ethernet", "127.0.0.1"), adapter(912, "Wi-Fi", "127.0.0.2")]).await;
    let id = h.add(origin.file_url(), InterfacePolicy::default()).await;
    h.wait_bytes(id, 8 * MIB).await;
    h.core
        .set_download_interfaces(id, InterfacePolicy { excluded: vec![912], ..Default::default() })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let links = loop {
        let d = h.core.get_download(id).await.unwrap();
        let links = d.volt_boost.map(|b| b.interfaces).unwrap_or_default();
        if links.iter().any(|l| l.interface_id == 912 && l.state == "excluded") {
            break links;
        }
        assert!(Instant::now() < deadline, "the exclusion never showed: {links:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let eth = links.iter().find(|l| l.interface_id == 911).unwrap();
    assert_eq!(eth.local_ip.as_deref(), Some("127.0.0.1"));
    assert!(eth.bytes > 0 && eth.target_connections >= 1, "{eth:?}");
    let wifi = links.iter().find(|l| l.interface_id == 912).unwrap();
    assert!(wifi.bytes > 0, "its earlier contribution is kept: {wifi:?}");
    assert_eq!(wifi.target_connections, 0);
    h.finish(id).await;
}

// ── N-NET-09 / N-OS-06: adapters going and coming, again and again ───────

fn knob(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Each loopback alias on a line of its own, so a download lasts long
/// enough for the changes made under it.
fn lines(size: u64, bps: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.link_capacity_by_source = ["127.0.0.1", "127.0.0.2", "127.0.0.3"].iter().map(|ip| (ip.parse().unwrap(), bps)).collect();
    b
}

impl Harness {
    /// The download now. Every look checks that it never claims more than
    /// the file.
    async fn look(&self, id: DownloadId) -> DownloadSummary {
        let s = self.core.get_download(id).await.unwrap().summary;
        if let Some(total) = s.total_bytes {
            assert!(s.downloaded_bytes <= total, "counted {} of a {total}-byte file", s.downloaded_bytes);
        }
        s
    }

    async fn reach(&self, id: DownloadId, bytes: u64, within: Duration) -> Result<DownloadSummary, String> {
        let deadline = Instant::now() + within;
        loop {
            let s = self.look(id).await;
            if s.downloaded_bytes >= bytes {
                return Ok(s);
            }
            if s.state.is_terminal() {
                return Err(format!("ended {:?} at {} bytes: {:?}", s.state, s.downloaded_bytes, s.error.map(|e| (e.code, e.message))));
            }
            if Instant::now() > deadline {
                return Err(format!("stuck {:?} at {} bytes", s.state, s.downloaded_bytes));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// What a resume restores at least: the committed ranges of the manifest
    /// on disk while the download waits.
    fn restored(&self, id: DownloadId, destination: &str) -> Vec<(u64, u64)> {
        let staged = voltget_core::resume::ResumeStore::in_dir(voltget_app_api::staging::meta_dir(&self.dir.join("state"), id));
        let beside = voltget_core::resume::ResumeStore::for_destination(destination);
        [staged, beside]
            .iter()
            .find_map(|s| std::fs::read(s.manifest_path()).ok())
            .and_then(|b| serde_json::from_slice::<voltget_core::resume::ResumeManifest>(&b).ok())
            .map(|m| m.committed.iter().map(|r| (r.start, r.end)).collect())
            .unwrap_or_default()
    }
}

/// Bytes the origin sent again, after `after`, from ranges a resume restored.
/// The resume's one-byte identity probe (`bytes=0-0`) is not a refetch, nor
/// is a request the origin sent nothing for (its path died first).
/// Bytes of `restored` the origin sent again after `after`, but for the
/// 16 KiB before each boundary the download went on from, each once (B-28's
/// witness of the bytes kept there; a window asked twice fails here).
fn sent_again(origin: &TestOrigin, restored: &[(u64, u64)], after: Instant) -> u64 {
    let spans: Vec<(u64, u64)> = origin
        .stats()
        .spans()
        .iter()
        .filter(|s| s.requested.is_some_and(|t| t > after) && s.end > s.start && !(s.start == 0 && s.end <= 1))
        .map(|s| (s.start, s.end))
        .collect();
    let (spans, _) = voltget_testserver::without_resume_witnesses(&spans, restored, origin.body().len() as u64).unwrap_or_else(|e| panic!("{e}"));
    spans.iter().flat_map(|&(s, e)| restored.iter().map(move |&(a, b)| e.min(b).saturating_sub(s.max(a)))).sum()
}

fn first_byte_after(origin: &TestOrigin, source: &str, after: Instant) -> Option<Instant> {
    let ip: IpAddr = source.parse().unwrap();
    origin.stats().spans().iter().filter(|s| s.source == ip).filter_map(|s| s.first_byte).filter(|t| *t >= after).min()
}

fn last_byte(origin: &TestOrigin, source: &str) -> Option<Instant> {
    let ip: IpAddr = source.parse().unwrap();
    origin.stats().spans().iter().filter(|s| s.source == ip).filter_map(|s| s.last_byte).max()
}

/// One cycle on one download: the only adapter goes for `gap` and comes
/// back, then takes a new address, then a second adapter joins.
async fn removal_cycle(h: &Harness, gap: Duration) -> Result<String, String> {
    const SIZE: u64 = 40 * MIB;
    let eth = |ip: &str| adapter(911, "Ethernet", ip);
    h.set_adapters(vec![eth("127.0.0.1")]);
    let origin = TestOrigin::start(lines(SIZE, 4_000_000)).await.unwrap();
    let id = h.add(origin.file_url(), InterfacePolicy::default()).await;
    h.reach(id, 4 * MIB, Duration::from_secs(60)).await?;

    h.set_adapters(vec![]);
    let gone = Instant::now();
    tokio::time::sleep(gap).await;
    let away = h.look(id).await;
    if flowing_after(&origin, "127.0.0.1", gone + Duration::from_millis(500)) > 0 {
        return Err("bytes kept flowing with no adapter".into());
    }
    let restored = h.restored(id, &away.destination);
    let back = Instant::now();
    h.set_adapters(vec![eth("127.0.0.1")]);
    let deadline = back + Duration::from_secs(30);
    let resumed = loop {
        if let Some(t) = first_byte_after(&origin, "127.0.0.1", back) {
            break t - back;
        }
        if Instant::now() > deadline {
            let s = h.look(id).await;
            return Err(format!(
                "did not resume within 30 s of the adapter's return: {:?} (during the gap {:?} {:?})",
                s.state,
                away.state,
                s.error.map(|e| (e.code, e.message))
            ));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    h.reach(id, 14 * MIB, Duration::from_secs(60)).await?;
    h.set_adapters(vec![eth("127.0.0.2")]);
    let moved = Instant::now();
    h.reach(id, 20 * MIB, Duration::from_secs(60)).await?;
    h.set_adapters(vec![eth("127.0.0.2"), adapter(913, "USB tether", "127.0.0.3")]);
    let joined = Instant::now();
    let s = h.finish(id).await;
    let d = h.core.get_download(id).await.unwrap();
    if s.state != DownloadState::Completed {
        return Err(format!("ended {:?}: {:?}", s.state, s.error.map(|e| (e.code, e.message))));
    }
    if !exact(&s, &origin) {
        return Err("file not byte-exact".into());
    }
    let again = sent_again(&origin, &restored, back);
    let credited: u64 = d.per_interface.iter().map(|c| c.bytes).sum();
    let old_address = flowing_after(&origin, "127.0.0.1", moved + Duration::from_millis(500));
    let tether = served_from(&origin, "127.0.0.3", joined);
    let sent: u64 = origin.stats().spans().iter().map(|x| x.end - x.start).sum();
    let line = format!(
        "gap {gap:?}: state during gap {:?}, resumed {resumed:?} after return, restored {} B, re-sent from restored {again} B, \
         credited {credited} B, old address after move {old_address} B, joined adapter carried {tether} B, origin sent {sent} B for {SIZE}",
        away.state,
        restored.iter().map(|(a, b)| b - a).sum::<u64>()
    );
    if s.downloaded_bytes != SIZE || credited > SIZE || again > 0 || old_address > 0 || tether <= MIB {
        return Err(line);
    }
    Ok(line)
}

/// N-NET-09. `VOLTGET_NET_CYCLES` cycles (20), the only adapter away for
/// `VOLTGET_NET_GAP_MS` (2000) each time, retries as the app has them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-NET-09 loop: VOLTGET_NET_CYCLES, VOLTGET_NET_GAP_MS"]
async fn the_only_adapter_leaving_and_returning_again_and_again_resumes_exactly() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    let (cycles, gap) = (knob("VOLTGET_NET_CYCLES", 20), Duration::from_millis(knob("VOLTGET_NET_GAP_MS", 2000)));
    let h = Harness::start_with(vec![], RetryTiming { tick: Duration::from_millis(50), ..RetryTiming::default() }).await;
    let mut failed = 0;
    for n in 1..=cycles {
        let began = Instant::now();
        let r = removal_cycle(&h, gap).await;
        failed += r.is_err() as u32;
        println!("cycle {n}/{cycles} {:?} {}: {}", began.elapsed(), if r.is_ok() { "PASS" } else { "FAIL" }, r.unwrap_or_else(|e| e));
    }
    assert_eq!(failed, 0, "{failed} of {cycles} cycles failed");
}

/// N-NET-09: an only adapter away for longer than the first retry leaves
/// the download waiting for an adapter, and it goes on when the adapter
/// comes back (before the fix it was left Failed with `no_adapter`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_only_adapter_away_past_a_retry_still_resumes_when_it_returns() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    let eth = adapter(911, "Ethernet", "127.0.0.1");
    // The default backoff, scaled down: the first retry falls inside the gap.
    let timing = RetryTiming { base: Duration::from_millis(200), cap: Duration::from_millis(400), tick: Duration::from_millis(50) };
    let h = Harness::start_with(vec![eth.clone()], timing).await;
    let origin = TestOrigin::start(lines(24 * MIB, 4_000_000)).await.unwrap();
    let id = h.add(origin.file_url(), InterfacePolicy::default()).await;
    h.wait_bytes(id, 4 * MIB).await;
    h.set_adapters(vec![]);
    tokio::time::sleep(Duration::from_secs(2)).await;
    h.set_adapters(vec![eth]);
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error.map(|e| (e.code, e.message)));
    assert!(exact(&s, &origin));
}

/// N-OS-06, emulated: Wi-Fi drops as another adapter appears, then that one
/// turns metered under "never": each change reaches the running download
/// within the adapter poll (5 s), and an adapter out of it carries nothing
/// after. `VOLTGET_NET_CYCLES` runs (10), on the app's own 1 s beat.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-OS-06 loop: VOLTGET_NET_CYCLES"]
async fn a_network_profile_change_reaches_the_download_within_the_adapter_poll() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    const POLL: Duration = Duration::from_secs(5);
    let runs = knob("VOLTGET_NET_CYCLES", 10);
    let eth = adapter(911, "Ethernet", "127.0.0.1");
    let tether = |metered: bool| NetInterface {
        metered_hint: if metered { MeteredHint::LikelyMetered } else { MeteredHint::Unmetered },
        ..adapter(914, "Tether", "127.0.0.3")
    };
    let h = Harness::start_with(vec![], RetryTiming::default()).await;
    h.core.set_metered_networks(MeteredPolicy::Never).await.unwrap();
    let mut failed = 0;
    for n in 1..=runs {
        h.set_adapters(vec![eth.clone(), adapter(912, "Wi-Fi", "127.0.0.2")]);
        let origin = TestOrigin::start(lines(48 * MIB, 4_000_000)).await.unwrap();
        let id = h.add(origin.file_url(), InterfacePolicy::default()).await;
        h.wait_bytes(id, 6 * MIB).await;

        h.set_adapters(vec![eth.clone(), tether(false)]);
        let swapped = Instant::now();
        h.wait_bytes(id, 24 * MIB).await;
        h.set_adapters(vec![eth.clone(), tether(true)]);
        let metered = Instant::now();
        let s = h.finish(id).await;
        let wifi_stopped = last_byte(&origin, "127.0.0.2").map(|t| t.saturating_duration_since(swapped));
        let joined = first_byte_after(&origin, "127.0.0.3", swapped).map(|t| t - swapped);
        let metered_stopped = last_byte(&origin, "127.0.0.3").map(|t| t.saturating_duration_since(metered));
        let ok = s.state == DownloadState::Completed
            && exact(&s, &origin)
            && flowing_after(&origin, "127.0.0.2", swapped + POLL) == 0
            && flowing_after(&origin, "127.0.0.3", metered + POLL) == 0
            && joined.is_some_and(|j| j <= POLL);
        failed += !ok as u32;
        println!(
            "run {n}/{runs} {}: Wi-Fi last byte {wifi_stopped:?} after it went, new adapter first byte {joined:?} after it came, \
             last byte {metered_stopped:?} after it turned metered; {:?}",
            if ok { "PASS" } else { "FAIL" },
            s.state
        );
    }
    assert_eq!(failed, 0, "{failed} of {runs} runs failed");
}

// ── 81: the only adapter's address moves while its old path dies ───────────

/// How the old address's path dies.
#[derive(Clone, Copy, Debug)]
enum OldPath {
    /// Its flows reset, and every new request: what `os error 10065`
    /// ("unreachable host") ended Round 78's `c20g2b` B3 run with.
    Reset,
    /// Its flows and every new request go silent: no answer, no reset.
    Silent,
}

/// Round 78's network change: DHCP moved the PC to another network in the
/// middle of a download, its old address's route gone, and the headless run
/// failed (`every link failed — Ethernet: unreachable host`, 90 % done). The
/// app's way through it: the session ends when its only link is gone, the
/// bytes on disk are kept, and a retry starts again on the adapter's new
/// address. Held here: `news_after` the old path dies the adapter shows its
/// new address (`away`: with no adapter at all in between); the download
/// finishes on it, byte-exact, nothing is asked of the old address after
/// the move, and nothing committed before is fetched again.
async fn moved_while_the_old_path_dies(old: OldPath, news_after: Duration, away: bool) -> String {
    const SIZE: u64 = 24 * MIB;
    let eth = |ip: &str| adapter(911, "Ethernet", ip);
    // The app's backoff, scaled down as for N-NET-09.
    let timing = RetryTiming { base: Duration::from_millis(200), cap: Duration::from_millis(400), tick: Duration::from_millis(50) };
    let h = Harness::start_with(vec![eth("127.0.0.1")], timing).await;
    let mut b = lines(SIZE, 4_000_000);
    b.sources_die_open = true;
    let origin = TestOrigin::start(b).await.unwrap();
    let id = h.add(origin.file_url(), InterfacePolicy::default()).await;
    h.wait_bytes(id, 6 * MIB).await;
    let destination = h.look(id).await.destination;

    let gone: IpAddr = "127.0.0.1".parse().unwrap();
    origin.set(move |b| match old {
        OldPath::Reset => b.fail_sources = vec![gone],
        OldPath::Silent => b.hold_sources = vec![gone],
    });
    let died = Instant::now();
    if away {
        h.set_adapters(vec![]);
    }
    tokio::time::sleep(news_after).await;
    let kept = h.restored(id, &destination);
    h.set_adapters(vec![eth("127.0.0.2")]);
    let moved = Instant::now();
    let s = h.finish(id).await;
    let took = moved.elapsed();

    assert_eq!(s.state, DownloadState::Completed, "{old:?}: {:?}", s.error.map(|e| (e.code, e.message)));
    assert!(exact(&s, &origin), "{old:?}: not the origin's bytes");
    assert!(served_from(&origin, "127.0.0.2", moved) > MIB, "{old:?}: the new address did not carry the rest");
    let grace = moved + Duration::from_millis(500);
    let asked_old = origin.stats().requests().iter().filter(|r| r.source == gone && r.arrived > grace).count();
    assert_eq!(asked_old, 0, "{old:?}: the old address was asked {asked_old} times after the move");
    let again = sent_again(&origin, &kept, died);
    assert_eq!(again, 0, "{old:?}: {again} bytes committed before the change were fetched again");
    format!(
        "{old:?}, new address {news_after:?} after{}: {took:?} from the move to done, kept {} B, re-sent 0",
        if away { ", no adapter between" } else { "" },
        kept.iter().map(|(a, b)| b - a).sum::<u64>()
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_only_adapter_moving_as_its_old_path_resets_goes_on_from_the_new_address() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    println!("{}", moved_while_the_old_path_dies(OldPath::Reset, Duration::ZERO, false).await);
}

/// The old path dies first and the adapter keeps its old address for a
/// while (Windows notices the new lease later): every request fails, the
/// attempt ends, and retries wait it out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_only_adapter_s_dead_old_address_is_waited_out_until_the_new_one_shows() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    println!("{}", moved_while_the_old_path_dies(OldPath::Reset, Duration::from_millis(1500), false).await);
}

/// The old path goes silent instead: nothing resets, and the move alone
/// tells the download, well before any idle limit (20 s) would.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_only_adapter_moving_as_its_old_path_goes_silent_does_not_wait_for_a_timeout() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    let line = moved_while_the_old_path_dies(OldPath::Silent, Duration::ZERO, false).await;
    println!("{line}");
}

/// No adapter at all for two seconds, then the adapter back on its new
/// address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_only_adapter_gone_and_back_on_a_new_address_resumes_exactly() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    println!("{}", moved_while_the_old_path_dies(OldPath::Reset, Duration::from_secs(2), true).await);
}

// ── a VPN that connects while a stream runs (A-01) ─────────────────────────

const CARD: &str = "127.0.0.1";
const VPN: &str = "127.0.0.2";

/// A Core whose way out is the network card, and that route: the test moves
/// it to the VPN.
async fn on_the_card() -> (Harness, Arc<AtomicU32>) {
    let route = Arc::new(AtomicU32::new(5));
    let timing = RetryTiming { tick: Duration::from_millis(50), ..RetryTiming::default() };
    let h = Harness::start_routed(vec![adapter(5, "Ethernet", CARD)], timing, Some(route.clone())).await;
    // Two segments at once: a stream long enough to connect a VPN in.
    h.core.set_connection_ceiling(Some(2)).await.unwrap();
    (h, route)
}

/// The VPN connects: its adapter is there, and the way out goes over it.
fn connect_vpn(h: &Harness, route: &AtomicU32) -> Instant {
    let vpn = NetInterface { kind: InterfaceKind::Vpn, has_gateway: false, ..adapter(9, "WireGuard", VPN) };
    h.set_adapters(vec![adapter(5, "Ethernet", CARD), vpn]);
    route.store(9, Ordering::SeqCst);
    Instant::now()
}

/// Two MPEG-TS packets that say which segment they are.
fn ts_segment(n: u64) -> Vec<u8> {
    let mut v = Vec::with_capacity(2 * 188);
    for _ in 0..2 {
        v.push(0x47);
        v.extend_from_slice(&n.to_be_bytes());
        v.extend((9..188u64).map(|i| (n.wrapping_mul(31).wrapping_add(i)) as u8));
    }
    v
}

/// Segments `first .. first + count` of a stream, one second each.
fn playlist(first: u64, count: u64, end: bool) -> String {
    let mut p = format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
    for n in first..first + count {
        p.push_str(&format!("#EXTINF:1.0,\ns{n}.ts\n"));
    }
    if end {
        p.push_str("#EXT-X-ENDLIST\n");
    }
    p
}

const HLS: &str = "application/vnd.apple.mpegurl";

/// A stream with an end, `n` segments that each take 200 ms to answer.
async fn stream_origin(n: u64) -> TestOrigin {
    let mut b = Behaviour::serving(Vec::<u8>::new());
    b.routes = vec![Route::new("/v/index.m3u8", HLS, playlist(0, n, true))];
    b.routes.extend((0..n).map(|i| Route::new(format!("/v/s{i}.ts"), "video/mp2t", ts_segment(i)).delayed(Duration::from_millis(200))));
    TestOrigin::start(b).await.unwrap()
}

async fn add_stream(h: &Harness, url: String, interfaces: InterfacePolicy) -> DownloadId {
    let mut req = CreateDownloadRequest::new(url, "");
    req.media = Some(MediaRequest::new(MediaKind::Stream, MediaQuality::Best));
    req.policy.interfaces = interfaces;
    h.core.create_download(req).await.unwrap()
}

/// A stream opens a connection for every segment, on the adapter it was
/// started on: under a VPN that connected since, each one still left by the
/// network card, with nothing said. It goes on through the VPN, and what it
/// has is not fetched again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_goes_on_through_a_vpn_that_connects() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    const N: u64 = 40;
    let origin = stream_origin(N).await;
    let (h, route) = on_the_card().await;
    let id = add_stream(&h, origin.url("/v/index.m3u8"), InterfacePolicy::default()).await;
    h.wait_bytes(id, 6 * 2 * 188).await;
    let connected = connect_vpn(&h, &route);
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    let expected: Vec<u8> = (0..N).flat_map(ts_segment).collect();
    assert!(std::fs::read(&s.destination).unwrap() == expected, "every segment, in order");

    let requests = origin.stats().requests();
    let by = |ip: &str| -> IpAddr { ip.parse().unwrap() };
    let outside = requests.iter().filter(|r| r.source == by(CARD) && r.arrived > connected + Duration::from_secs(1)).count();
    assert_eq!(outside, 0, "requests outside the VPN a second after it connected");
    assert!(requests.iter().any(|r| r.source == by(VPN)), "nothing went through the VPN");
    // Answered well before the VPN: on disk by then.
    let kept: Vec<&str> = requests
        .iter()
        .filter(|r| r.path_and_query.ends_with(".ts") && r.answered + Duration::from_millis(300) < connected)
        .map(|r| r.path_and_query.as_str())
        .collect();
    assert!(!kept.is_empty(), "the stream had something before the VPN connected");
    for path in kept {
        assert_eq!(origin.stats().path_hits(path), 1, "{path} was there and fetched again");
    }
    h.core.shutdown().await.unwrap();
}

/// An adapter chosen for a download is where it stays, a VPN or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_pinned_to_the_card_stays_on_it_when_a_vpn_connects() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    const N: u64 = 20;
    let origin = stream_origin(N).await;
    let (h, route) = on_the_card().await;
    let id = add_stream(&h, origin.url("/v/index.m3u8"), InterfacePolicy { pinned: Some(5), ..Default::default() }).await;
    h.wait_bytes(id, 4 * 2 * 188).await;
    connect_vpn(&h, &route);
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    for i in 0..N {
        assert_eq!(origin.stats().path_hits(&format!("/v/s{i}.ts")), 1, "s{i} was fetched again: the stream was stopped");
    }
    assert_eq!(origin.stats().distinct_sources(), 1, "it left its adapter");
    h.core.shutdown().await.unwrap();
}

/// What a live recording misses is gone. A VPN that connects never cuts one:
/// it goes on over the adapter it was started on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_live_recording_is_not_cut_by_a_vpn_that_connects() {
    if !aliases() {
        eprintln!("skipping: needs loopback aliases");
        return;
    }
    // The first readings are the planners'; then the window slides by one.
    let mut readings = vec![playlist(0, 3, false); 3];
    readings.extend((1..=5).map(|first| playlist(first, 3, false)));
    readings.push(playlist(6, 3, true));
    let mut b = Behaviour::serving(Vec::<u8>::new());
    b.routes = vec![Route::sequence("/live/index.m3u8", HLS, readings.into_iter().map(Into::into).collect())];
    b.routes.extend((0..=8).map(|i| Route::new(format!("/live/s{i}.ts"), "video/mp2t", ts_segment(i))));
    let origin = TestOrigin::start(b).await.unwrap();
    let (h, route) = on_the_card().await;
    let id = add_stream(&h, origin.url("/live/index.m3u8"), InterfacePolicy::default()).await;
    h.wait_bytes(id, 2 * 188).await;
    let mut events = h.core.subscribe_events();
    let connected = connect_vpn(&h, &route);
    let s = h.finish(id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert!(connected.elapsed() > Duration::from_secs(1), "it had ended before the VPN mattered");
    let capture = s.capture.expect("a recording");
    assert_eq!((capture.resumes, capture.restarts), (0, 0), "the recording was cut: {capture:?}");
    while let Ok(event) = events.try_recv() {
        if let CoreEvent::DownloadStateChanged { id: of, state, .. } = event {
            assert!(of != id || !matches!(state, DownloadState::Queued | DownloadState::Paused), "the recording was stopped: {state:?}");
        }
    }
    h.core.shutdown().await.unwrap();
}
