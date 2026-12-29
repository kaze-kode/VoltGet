// SPDX-License-Identifier: AGPL-3.0-only
//! Automatic acceleration as the normal product behaviour, through the public
//! Core API only.
//!
//! The engine's own suites prove the controller, the ledger and multi-link
//! aggregation. These prove the product decision on top of them: a download
//! with default settings is adaptive, the connection setting is a ceiling and
//! never a target, every unmetered adapter joins without being asked, metered
//! adapters follow the user's policy, and an explicit earlier choice survives
//! the move to the new settings.
//!
//! Adapters are synthetic loopback sources (127.0.0.1, 127.0.0.2). The socket
//! binding is real — the origin records the source of every byte it sends —
//! but nothing here is a claim about physical networks.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use voltget_app_api::{
    Acceleration, CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadState,
    InterfaceSource, MeteredPolicy, VoltBoostState, VoltBoostTelemetry, VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
/// What one connection is worth on the 40 MiB origins the learning tests
/// download: half a MiB/s, so more connections keep paying, and at the first
/// level's verdict (eight connections, about 1.6 s in) the file has some 8 s
/// left, more than `probe_payback` (5 s): Volt Boost steps up and judges a
/// second level, which a finished download needs to be remembered. At 1 MiB/s
/// it had 3.4 s left since c7 (84ff39b, no step up without time to pay): one
/// level judged, nothing learned.
const LEARNING_BPS: u64 = MIB / 2;

fn adapter(id: u32, name: &str, ip: &str, metered: MeteredHint) -> NetInterface {
    NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: id,
        name: name.into(),
        description: "synthetic loopback adapter for acceleration tests".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec![ip.parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: metered,
    }
}

fn wired() -> NetInterface {
    adapter(911, "Ethernet", "127.0.0.1", MeteredHint::Unmetered)
}

fn second_wired() -> NetInterface {
    adapter(912, "Wi-Fi", "127.0.0.2", MeteredHint::Unmetered)
}

/// A phone's tether: Windows shows it as Ethernet, the data is the phone's.
fn tether() -> NetInterface {
    adapter(913, "Phone tether", "127.0.0.2", MeteredHint::LikelyMetered)
}

fn aliases_available() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
    adapters: Vec<NetInterface>,
}

impl Harness {
    async fn start(adapters: Vec<NetInterface>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-accel-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        tokio::fs::create_dir_all(dir.join("downloads")).await.unwrap();
        let core = Self::open(&dir, &adapters).await;
        Self { core, dir, adapters }
    }

    async fn open(dir: &std::path::Path, adapters: &[NetInterface]) -> VoltGetCore {
        // Production session settings: the controller's windows, the chunk
        // sizes and the limits are the ones a user gets. Only the reporting
        // cadence is faster, so the tests see more samples.
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(adapters.to_vec());
        cfg.progress_interval = Duration::from_millis(100);
        VoltGetCore::start(cfg).await.expect("core starts")
    }

    async fn reopen(&mut self) {
        self.core.shutdown().await.unwrap();
        self.core = Self::open(&self.dir, &self.adapters).await;
    }

    async fn add(&self, url: String) -> DownloadId {
        self.core.create_download(CreateDownloadRequest::new(url, "")).await.unwrap()
    }

    async fn wait_for(
        &self,
        id: DownloadId,
        within: Duration,
        what: &str,
        pred: impl Fn(&voltget_app_api::DownloadDetails) -> bool,
    ) -> voltget_app_api::DownloadDetails {
        let deadline = Instant::now() + within;
        loop {
            let d = self.core.get_download(id).await.expect("download exists");
            if pred(&d) {
                return d;
            }
            assert!(
                Instant::now() <= deadline,
                "{what}: not within {within:?}; state {:?}, {} bytes",
                d.summary.state,
                d.summary.downloaded_bytes
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn finish(&self, id: DownloadId, within: Duration) -> voltget_app_api::DownloadDetails {
        let d = self.wait_for(id, within, "finish", |d| d.summary.state.is_terminal()).await;
        assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
        d
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn exact(d: &voltget_app_api::DownloadDetails, origin: &TestOrigin) -> bool {
    std::fs::read(&d.summary.destination).map(|b| b == origin.body()).unwrap_or(false)
}

fn boost_events(
    events: &mut tokio::sync::broadcast::Receiver<CoreEvent>,
    id: DownloadId,
) -> Vec<VoltBoostTelemetry> {
    let mut out = Vec::new();
    while let Ok(ev) = events.try_recv() {
        if let CoreEvent::DownloadProgress(p) = ev {
            if p.id == id {
                out.extend(p.volt_boost);
            }
        }
    }
    out
}

fn per_connection(size: u64, bps: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.throttle_bps = Some(bps);
    b
}

fn served_by(origin: &TestOrigin, ip: &str) -> u64 {
    origin.stats().bytes_by_source().get(&ip.parse().unwrap()).copied().unwrap_or(0)
}

// ── defaults ────────────────────────────────────────────────────────────────

/// A fresh install accelerates without the user doing anything: automatic
/// acceleration, no connection ceiling beyond the engine's own, metered
/// networks asked about — and a download created with the defaults adapts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_download_with_default_settings_is_adaptively_accelerated() {
    let h = Harness::start(vec![wired()]).await;
    let s = h.core.settings().await;
    assert_eq!(s.acceleration, Acceleration::Automatic);
    assert_eq!(s.max_connections_per_download, None);
    assert_eq!(s.metered_networks, MeteredPolicy::Ask);

    // 1 MiB/s per connection: one connection is slow, more are faster.
    let origin = TestOrigin::start(per_connection(20 * MIB, MIB)).await.unwrap();
    let mut events = h.core.subscribe_events();
    let id = h.add(origin.file_url()).await;
    let d = h.finish(id, Duration::from_secs(60)).await;
    assert!(exact(&d, &origin));

    let seen = boost_events(&mut events, id);
    assert!(seen.iter().all(|b| b.mode == Acceleration::Automatic), "{seen:?}");
    let most = seen.iter().map(|b| b.active_connections).max().unwrap_or(0);
    assert!(most > 1, "default settings must accelerate, saw at most {most} connection(s)");
    assert!(origin.stats().peak_concurrency() > 1);
}

// ── the connection setting is a ceiling ─────────────────────────────────────

/// With the ceiling at 16 and an origin where every extra connection helps,
/// the download climbs from fewer than 16 and never exceeds 16 — counted at
/// the origin, not taken from the engine's own report.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ceiling_of_16_is_never_exceeded_and_is_not_where_it_starts() {
    let h = Harness::start(vec![wired()]).await;
    h.core.set_connection_ceiling(Some(16)).await.unwrap();

    // 512 KiB/s per connection: slow enough that, unbounded, the controller
    // would still be climbing past 16 (to 24, 36) long before the end.
    let origin = TestOrigin::start(per_connection(64 * MIB, MIB / 2)).await.unwrap();
    let mut events = h.core.subscribe_events();
    let id = h.add(origin.file_url()).await;
    let d = h.finish(id, Duration::from_secs(90)).await;
    assert!(exact(&d, &origin));

    // What the client caused: a connection it closed does not count until the
    // server happens to notice (see `peak_flowing`).
    let peak = origin.stats().peak_flowing();
    assert!(peak <= 16, "the origin saw {peak} concurrent responses under a ceiling of 16");
    let levels: Vec<usize> = boost_events(&mut events, id).iter().map(|b| b.active_connections).collect();
    assert!(levels.iter().all(|&n| n <= 16), "{levels:?}");
    assert!(levels.iter().any(|&n| n > 1 && n < 16), "the ceiling is not a starting point: {levels:?}");
    assert!(peak > 8, "an origin that rewards connections should be climbed towards the ceiling: {peak}");
}

/// The default ceiling is 64, and an origin that is saturated by ~8
/// connections and slows down past 12 does not get 64 — or anything near it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ceiling_of_64_does_not_force_64_when_fewer_are_faster() {
    let h = Harness::start(vec![wired()]).await;
    h.core.set_connection_ceiling(Some(64)).await.unwrap();

    // 2 MiB/s per connection, 16 MiB/s for the whole origin: eight connections
    // fill it. Past twelve, each extra one costs throughput.
    let mut b = per_connection(96 * MIB, 2 * MIB);
    b.origin_capacity_bps = Some(16 * MIB);
    b.contention = Some((12, 0.25));
    let origin = TestOrigin::start(b).await.unwrap();
    let mut events = h.core.subscribe_events();
    let id = h.add(origin.file_url()).await;
    let d = h.finish(id, Duration::from_secs(120)).await;
    assert!(exact(&d, &origin));

    let peak = origin.stats().peak_concurrency();
    assert!(peak <= 24, "a probe may try 16 (or 24), but 64 buys nothing here: peak {peak}");
    let levels: Vec<usize> = boost_events(&mut events, id).iter().map(|b| b.active_connections).collect();
    let mut sorted = levels.clone();
    sorted.sort_unstable();
    let median = sorted[sorted.len() / 2];
    assert!((4..=16).contains(&median), "should live around 8, lived at {median}: {levels:?}");
}

// ── small files ─────────────────────────────────────────────────────────────

/// A 300 KB file is fetched on one connection with one request after the
/// probe: extra TCP/TLS setup could not pay for itself, so none is attempted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_small_file_is_not_parallelised() {
    let h = Harness::start(vec![wired(), second_wired()]).await;
    let origin = TestOrigin::start(per_connection(300 * 1024, 4 * MIB)).await.unwrap();
    let mut events = h.core.subscribe_events();
    let started = Instant::now();
    let id = h.add(origin.file_url()).await;
    let d = h.finish(id, Duration::from_secs(30)).await;
    let took = started.elapsed();
    assert!(exact(&d, &origin));

    assert_eq!(origin.stats().peak_concurrency(), 1, "one connection for a small file");
    assert_eq!(origin.stats().distinct_sources(), 1, "and one adapter");
    let requests = origin.stats().total_requests.load(std::sync::atomic::Ordering::Relaxed);
    assert!(requests <= 2, "probe plus one fetch, saw {requests} requests");
    assert!(boost_events(&mut events, id).iter().all(|b| b.state != VoltBoostState::Active));
    // 300 KB at 4 MiB/s is ~75 ms of transfer; no ramp-up windows were waited.
    assert!(took < Duration::from_secs(3), "a small file took {took:?}");
}

// ── multi-WAN is automatic for unmetered adapters ───────────────────────────

/// Two unmetered adapters, nothing selected, nothing enabled: both carry
/// unique bytes of the one file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unmetered_adapters_join_without_being_enabled() {
    if !aliases_available() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    let h = Harness::start(vec![wired(), second_wired()]).await;
    let origin = TestOrigin::start(per_connection(24 * MIB, MIB)).await.unwrap();
    let id = h.add(origin.file_url()).await;
    let d = h.finish(id, Duration::from_secs(60)).await;
    assert!(exact(&d, &origin));

    let (a, b) = (served_by(&origin, "127.0.0.1"), served_by(&origin, "127.0.0.2"));
    assert!(a > 0 && b > 0, "both adapters must carry bytes: .1={a} .2={b}");
    assert!(!d.summary.metered_available);
}

// ── metered adapters follow the policy ──────────────────────────────────────

/// Ask (the default): the tether is left out, the download says so, and
/// allowing it brings the tether in at once — without refetching what was
/// already on disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ask_leaves_a_metered_adapter_out_until_the_user_allows_it() {
    if !aliases_available() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    let h = Harness::start(vec![wired(), tether()]).await;
    let size = 32 * MIB;
    let origin = TestOrigin::start(per_connection(size, MIB)).await.unwrap();
    let id = h.add(origin.file_url()).await;

    let d = h
        .wait_for(id, Duration::from_secs(20), "the download to ask", |d| {
            d.summary.metered_available && d.summary.downloaded_bytes > 2 * MIB
        })
        .await;
    assert_eq!(d.summary.state, DownloadState::Downloading);
    assert_eq!(served_by(&origin, "127.0.0.2"), 0, "nothing may go over the tether before the user agrees");

    h.core.set_download_metered(id, true).await.unwrap();
    let d = h.finish(id, Duration::from_secs(90)).await;
    assert!(exact(&d, &origin));
    assert!(!d.summary.metered_available, "answered, so no longer asking");
    assert!(served_by(&origin, "127.0.0.2") > 0, "the allowed tether joined the same download");
    // What the origin really sent, not what its responses promised: since
    // c12 each connection asks for its whole share at once, and a share a
    // joining link splits off was promised twice though it was sent once.
    let sent = origin.stats().body_bytes_sent.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        sent < size + size / 2,
        "the restart resumed rather than starting over: {sent} bytes sent for {size}"
    );
}

/// Ask, and the user says no: the tether stays out and the question is not
/// asked again for that download.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ask_answered_no_keeps_the_metered_adapter_out() {
    if !aliases_available() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    let h = Harness::start(vec![wired(), tether()]).await;
    let origin = TestOrigin::start(per_connection(12 * MIB, 2 * MIB)).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.policy.use_metered = Some(false);
    let id = h.core.create_download(req).await.unwrap();
    let d = h
        .wait_for(id, Duration::from_secs(60), "finish", |d| {
            assert!(!d.summary.metered_available, "declined: no question");
            d.summary.state.is_terminal()
        })
        .await;
    assert!(exact(&d, &origin));
    assert_eq!(served_by(&origin, "127.0.0.2"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn never_keeps_a_metered_adapter_out_and_does_not_ask() {
    if !aliases_available() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    let h = Harness::start(vec![wired(), tether()]).await;
    h.core.set_metered_networks(MeteredPolicy::Never).await.unwrap();
    let origin = TestOrigin::start(per_connection(12 * MIB, 2 * MIB)).await.unwrap();
    let id = h.add(origin.file_url()).await;
    let d = h
        .wait_for(id, Duration::from_secs(60), "finish", |d| {
            assert!(!d.summary.metered_available, "Never does not ask");
            d.summary.state.is_terminal()
        })
        .await;
    assert!(exact(&d, &origin));
    assert_eq!(served_by(&origin, "127.0.0.2"), 0, "Never means never for acceleration");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn always_lets_a_metered_adapter_join_like_any_other() {
    if !aliases_available() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    let h = Harness::start(vec![wired(), tether()]).await;
    h.core.set_metered_networks(MeteredPolicy::Always).await.unwrap();
    let origin = TestOrigin::start(per_connection(24 * MIB, MIB)).await.unwrap();
    let id = h.add(origin.file_url()).await;
    let d = h.finish(id, Duration::from_secs(60)).await;
    assert!(exact(&d, &origin));
    assert!(!d.summary.metered_available);
    assert!(served_by(&origin, "127.0.0.1") > 0 && served_by(&origin, "127.0.0.2") > 0);
}

/// When the tether is the only way out, the download uses it whatever the
/// policy: the policy is about spending data on *acceleration*.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metered_adapter_that_is_the_only_one_still_downloads_under_never() {
    if !aliases_available() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    let h = Harness::start(vec![tether()]).await;
    h.core.set_metered_networks(MeteredPolicy::Never).await.unwrap();
    let origin = TestOrigin::start(per_connection(2 * MIB, 4 * MIB)).await.unwrap();
    let id = h.add(origin.file_url()).await;
    let d = h.finish(id, Duration::from_secs(30)).await;
    assert!(exact(&d, &origin));
    assert!(served_by(&origin, "127.0.0.2") > 0);
    assert!(!d.summary.metered_available);
}

// ── a deliberate single connection stays one ────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_explicit_single_connection_stays_at_one_on_one_adapter() {
    if !aliases_available() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    let h = Harness::start(vec![wired(), second_wired()]).await;
    h.core.set_acceleration(Acceleration::SingleConnection).await.unwrap();
    // Everything that would tempt Auto: per-connection limits, two adapters.
    let origin = TestOrigin::start(per_connection(8 * MIB, 2 * MIB)).await.unwrap();
    let mut events = h.core.subscribe_events();
    let id = h.add(origin.file_url()).await;
    let d = h.finish(id, Duration::from_secs(60)).await;
    assert!(exact(&d, &origin));
    assert_eq!(origin.stats().peak_concurrency(), 1);
    assert_eq!(origin.stats().distinct_sources(), 1);
    let seen = boost_events(&mut events, id);
    assert!(!seen.is_empty());
    assert!(
        seen.iter().all(|b| b.mode == Acceleration::SingleConnection && b.state == VoltBoostState::SingleConnection),
        "{seen:?}"
    );
}

/// RC2 issue 10 (review): sockets are counted only where the engine counts
/// them. A single stream's progress carries no socket count, so it is "not
/// reported" (None, shown as "—"), never "0 sockets open" while one streams;
/// a segmented download's counts come from its clients.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn socket_counts_are_sent_only_where_the_engine_measured_them() {
    let h = Harness::start(vec![wired()]).await;
    let mut b = per_connection(2 * MIB, MIB);
    b.support_ranges = false;
    let single = TestOrigin::start(b).await.unwrap();
    let mut events = h.core.subscribe_events();
    let id = h.add(single.file_url()).await;
    let d = h.finish(id, Duration::from_secs(60)).await;
    assert!(exact(&d, &single));
    let seen = boost_events(&mut events, id);
    assert!(seen.iter().any(|b| b.active_connections >= 1), "{seen:?}");
    assert!(seen.iter().all(|b| b.transport.is_none()), "a single stream: {seen:?}");

    let segmented = TestOrigin::start(per_connection(8 * MIB, 2 * MIB)).await.unwrap();
    let mut events = h.core.subscribe_events();
    let id = h.add(segmented.file_url()).await;
    let d = h.finish(id, Duration::from_secs(60)).await;
    assert!(exact(&d, &segmented));
    let seen = boost_events(&mut events, id);
    assert!(seen.iter().any(|b| b.transport.is_some_and(|t| t.open > 0)), "segmented: {seen:?}");
}

// ── settings written by earlier builds ──────────────────────────────────────

/// Rewrite a store this build wrote into the shape contract 2 wrote: the
/// `volt_boost_default` / `volt_boost` fields holding `auto` / `off`, no
/// metered policy, and `exclude_metered` the only metered control.
fn downgrade_store_to_contract_2(state_dir: &std::path::Path, mode: &str, exclude_metered: bool) {
    let path = state_dir.join("voltget-jobs.json");
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    v["contract_version"] = 2.into();
    let s = v["settings"].as_object_mut().unwrap();
    s.remove("acceleration");
    s.remove("metered_networks");
    s.insert("volt_boost_default".into(), mode.into());
    s["default_interfaces"]["exclude_metered"] = exclude_metered.into();
    for job in v["jobs"].as_array_mut().unwrap() {
        let p = job["request"]["policy"].as_object_mut().unwrap();
        p.remove("acceleration");
        p.remove("use_metered");
        p.insert("volt_boost".into(), mode.into());
    }
    let text = serde_json::to_string(&v).unwrap();
    assert!(!text.contains("acceleration") && !text.contains("metered_networks"));
    std::fs::write(&path, text).unwrap();
}

/// Someone who had switched Volt Boost off chose one connection. After the
/// upgrade they still have one connection — globally and on the download
/// they had set — and someone who had excluded metered adapters has `Never`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_explicit_volt_boost_off_survives_the_upgrade_as_single_connection() {
    let mut h = Harness::start(vec![wired()]).await;
    let mut req = CreateDownloadRequest::new("http://127.0.0.1:9/f.bin".to_string(), "");
    req.start_immediately = false;
    let id = h.core.create_download(req).await.unwrap();
    h.core.shutdown().await.unwrap();
    downgrade_store_to_contract_2(&h.dir.join("state"), "off", true);

    h.core = Harness::open(&h.dir, &h.adapters).await;
    let s = h.core.settings().await;
    assert_eq!(s.acceleration, Acceleration::SingleConnection, "an explicit off is kept");
    assert_eq!(s.metered_networks, MeteredPolicy::Never, "exclude_metered becomes Never");
    assert!(h.core.get_download(id).await.is_some(), "the download list survives");

    // And the upgraded store is written back in the new shape and reads the same.
    h.core.set_connection_ceiling(Some(8)).await.unwrap();
    h.reopen().await;
    let s = h.core.settings().await;
    assert_eq!(s.acceleration, Acceleration::SingleConnection);
    assert_eq!(s.metered_networks, MeteredPolicy::Never);
    let text = std::fs::read_to_string(h.dir.join("state").join("voltget-jobs.json")).unwrap();
    assert!(text.contains("\"single_connection\"") && !text.contains("volt_boost_default"));
}

/// The common case: Volt Boost was on (the default). After the upgrade the
/// download is simply automatic, and metered adapters are asked about.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn volt_boost_auto_becomes_automatic_acceleration() {
    let mut h = Harness::start(vec![wired()]).await;
    h.core.shutdown().await.unwrap();
    downgrade_store_to_contract_2(&h.dir.join("state"), "auto", false);
    h.core = Harness::open(&h.dir, &h.adapters).await;
    let s = h.core.settings().await;
    assert_eq!(s.acceleration, Acceleration::Automatic);
    assert_eq!(s.metered_networks, MeteredPolicy::Ask);
}

/// The per-download choice made under contract 2 is kept too: a download the
/// user had set to "off" runs on one connection after the upgrade.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_downloads_own_volt_boost_off_survives_the_upgrade() {
    let mut h = Harness::start(vec![wired()]).await;
    let origin = TestOrigin::start(per_connection(8 * MIB, 2 * MIB)).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.start_immediately = false;
    let id = h.core.create_download(req).await.unwrap();
    h.core.shutdown().await.unwrap();
    // Global auto, this download off.
    let path = h.dir.join("state").join("voltget-jobs.json");
    downgrade_store_to_contract_2(&h.dir.join("state"), "auto", false);
    let text = std::fs::read_to_string(&path).unwrap().replace("\"volt_boost\":\"auto\"", "\"volt_boost\":\"off\"");
    std::fs::write(&path, text).unwrap();

    h.core = Harness::open(&h.dir, &h.adapters).await;
    assert_eq!(h.core.settings().await.acceleration, Acceleration::Automatic);
    h.core.start_download(id).await.unwrap();
    let d = h.finish(id, Duration::from_secs(60)).await;
    assert!(exact(&d, &origin));
    assert_eq!(origin.stats().peak_concurrency(), 1, "the download's own 'off' still means one connection");
}

/// **Volt Boost 2.0, 8.4.** A finished download remembers the useful level
/// for its origin and kind of link; the next one from there starts at it
/// instead of climbing again. The profile names no site, survives a restart,
/// and is forgotten on request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_learned_level_starts_the_next_download_and_can_be_forgotten() {
    // More connections keep paying ([`LEARNING_BPS`]).
    let mut b = Behaviour::serving(Behaviour::pseudo_random(40 * MIB as usize));
    b.throttle_bps = Some(LEARNING_BPS);
    let origin = TestOrigin::start(b).await.unwrap();
    let mut h = Harness::start(vec![wired()]).await;
    assert_eq!(h.core.volt_boost_memory().remembered, 0);

    let id = h.add(origin.file_url()).await;
    let d = h.finish(id, Duration::from_secs(120)).await;
    assert!(exact(&d, &origin));
    assert_eq!(h.core.volt_boost_memory().remembered, 1, "one origin over one kind of link");

    let profile = std::fs::read_to_string(h.dir.join("state").join("volt-boost-profile.json")).unwrap();
    let port = origin.addr().port().to_string();
    for leak in ["127.0.0.1", "localhost", "/file", "http", port.as_str()] {
        assert!(!profile.contains(leak), "the profile names the site ({leak}): {profile}");
    }

    // After a restart, the next download from that origin opens more than the
    // size-based four connections before its first level could have been
    // judged (a 2 s window).
    h.reopen().await;
    assert_eq!(h.core.volt_boost_memory().remembered, 1);
    let id = h.add(origin.file_url()).await;
    h.wait_for(id, Duration::from_secs(30), "downloading", |d| d.summary.state == DownloadState::Downloading).await;
    let started = Instant::now();
    h.wait_for(id, Duration::from_secs(30), "the learned start", |d| {
        d.volt_boost.as_ref().is_some_and(|b| b.active_connections > 4)
    })
    .await;
    assert!(started.elapsed() < Duration::from_millis(1200), "took {:?}: no learned start", started.elapsed());
    h.finish(id, Duration::from_secs(120)).await;

    h.core.forget_volt_boost_memory().await.unwrap();
    assert_eq!(h.core.volt_boost_memory().remembered, 0);
    h.reopen().await;
    assert_eq!(h.core.volt_boost_memory().remembered, 0, "forgetting is written, not just in memory");
}

/// **A refusal is remembered.** An origin that refuses more than three at
/// once (429) says how many it takes. The download that heard it once
/// records that, though it judged too few levels for a start hint, and the
/// next download from the origin starts under it and holds there instead of
/// asking again: each refusal parks the link for `Retry-After`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_origin_that_refused_is_not_asked_for_more_again() {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(24 * MIB as usize));
    b.throttle_bps = Some(2 * MIB);
    b.max_concurrent = Some(3);
    b.retry_after_secs = Some(1);
    let origin = TestOrigin::start(b).await.unwrap();
    let refused = || origin.stats().throttled_responses.load(std::sync::atomic::Ordering::Relaxed);
    let h = Harness::start(vec![wired()]).await;

    let first = h.add(origin.file_url()).await;
    assert!(exact(&h.finish(first, Duration::from_secs(120)).await, &origin));
    let before = refused();
    assert!(before > 0, "the scenario needs a refusal to learn from");
    assert_eq!(h.core.volt_boost_memory().remembered, 1);

    let second = h.add(origin.file_url()).await;
    assert!(exact(&h.finish(second, Duration::from_secs(120)).await, &origin));
    assert_eq!(refused() - before, 0, "the second download asked for more than the origin had said it takes");
}

/// **Learned only alone.** Downloads running together over one adapter
/// share its line, from different origins as from one, and each finds its
/// share of it: a level either judged would start the next download, alone,
/// too low. So what they learned is not kept; what one download alone
/// learns is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_that_ran_together_teach_nothing_and_one_alone_does() {
    // More connections keep paying ([`LEARNING_BPS`]).
    let origin = |_| async {
        let mut b = Behaviour::serving(Behaviour::pseudo_random(40 * MIB as usize));
        b.throttle_bps = Some(LEARNING_BPS);
        TestOrigin::start(b).await.unwrap()
    };
    let (one, two) = (origin(1).await, origin(2).await);
    let h = Harness::start(vec![wired()]).await;

    let a = h.add(one.file_url()).await;
    let b = h.add(two.file_url()).await;
    let (da, db) = (h.finish(a, Duration::from_secs(120)).await, h.finish(b, Duration::from_secs(120)).await);
    assert!(exact(&da, &one) && exact(&db, &two));
    assert_eq!(h.core.volt_boost_memory().remembered, 0, "two downloads at once taught nothing");

    let c = h.add(one.file_url()).await;
    let dc = h.finish(c, Duration::from_secs(120)).await;
    assert!(exact(&dc, &one));
    assert_eq!(h.core.volt_boost_memory().remembered, 1, "one alone did");
}

/// **Learned beside a download that shares nothing.** What stops a download
/// learning is what it shares: an origin, or a line. Two downloads from
/// different origins, each over its own adapter, share neither, and both
/// learn while the other runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_that_shared_no_origin_or_link_each_learn() {
    if !aliases_available() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    let origin = |_| async {
        let mut b = Behaviour::serving(Behaviour::pseudo_random(40 * MIB as usize));
        b.throttle_bps = Some(LEARNING_BPS);
        TestOrigin::start(b).await.unwrap()
    };
    let (one, two) = (origin(1).await, origin(2).await);
    let h = Harness::start(vec![wired(), second_wired()]).await;
    let on = |url: String, adapter: NetInterface| {
        let mut req = CreateDownloadRequest::new(url, "");
        req.policy.interfaces.allowed = vec![adapter.id.if_index];
        h.core.create_download(req)
    };

    let a = on(one.file_url(), wired()).await.unwrap();
    let b = on(two.file_url(), second_wired()).await.unwrap();
    let (da, db) = (h.finish(a, Duration::from_secs(120)).await, h.finish(b, Duration::from_secs(120)).await);
    assert!(exact(&da, &one) && exact(&db, &two));
    assert_eq!(served_by(&one, "127.0.0.2") + served_by(&two, "127.0.0.1"), 0, "each kept to its own adapter");
    assert_eq!(h.core.volt_boost_memory().remembered, 2, "each learned beside the other");
}

/// **Instant Resume.** A paused download keeps what Volt Boost learned, as a
/// finished one does, so its resume starts near the level it had reached
/// instead of climbing from the size-based start again. Before, a pause
/// ended without a summary and recorded nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_download_resumes_at_the_level_it_had_learned() {
    // One connection is worth 1 MiB/s, so more connections keep paying.
    let mut b = Behaviour::serving(Behaviour::pseudo_random(160 * MIB as usize));
    b.throttle_bps = Some(MIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start(vec![wired()]).await;
    assert_eq!(h.core.volt_boost_memory().remembered, 0, "nothing known about this origin");

    let id = h.add(origin.file_url()).await;
    // Past the size-based start, and long enough there to have judged it.
    h.wait_for(id, Duration::from_secs(30), "a climb", |d| {
        d.volt_boost.as_ref().is_some_and(|b| b.active_connections >= 16)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(30), "paused", |d| d.summary.state == DownloadState::Paused).await;
    assert_eq!(h.core.volt_boost_memory().remembered, 1, "the pause kept what the link learned");

    // The resume opens more than the size-based start before its first level
    // could have been judged.
    h.core.resume(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(30), "downloading", |d| d.summary.state == DownloadState::Downloading).await;
    let started = Instant::now();
    h.wait_for(id, Duration::from_secs(30), "the learned start", |d| {
        d.volt_boost.as_ref().is_some_and(|b| b.active_connections > 8)
    })
    .await;
    assert!(started.elapsed() < Duration::from_millis(1200), "took {:?}: the resume climbed again", started.elapsed());
    let d = h.finish(id, Duration::from_secs(120)).await;
    assert!(exact(&d, &origin), "the resumed file is exact");
}
