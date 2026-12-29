// SPDX-License-Identifier: AGPL-3.0-only
//! Volt Boost's memory over a sequence of downloads from one origin (77),
//! through the public Core API: one profile, the app's own hint mapping and
//! recording, and a real origin per sequence.
//!
//! The engine's suites prove what a controller learns in one download; these
//! prove what the next download is told. n76a B2 (hexaqa) showed the gaps
//! c18 left: r1 ran 8 connections clean and recorded nothing (one level
//! judged), r2 climbed into the origin's cooldowns and recorded only "refused
//! before" at 32, so r3 would have started held where the cooldowns came. And
//! any refusal, an outage's included, held an open origin's next download.
//!
//! `learning_sequence_bench` (ignored) times r1..r4 per sequence and writes one
//! JSON line per run to `$LS_OUT`, so the same file built on c18 and c19 gives
//! an interleaved before/after.
//!
//! Adapters are synthetic loopback sources (127.0.0.1); nothing here is a claim
//! about physical networks.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
/// What one connection is worth: half a MiB/s, so at the first level's
/// verdict a 40 MiB file has time left to step up and judge a second level
/// (`tests/acceleration.rs`, `LEARNING_BPS`).
const PER_CONNECTION: u64 = MIB / 2;

fn wired() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(921),
        ipv6_if_index: 921,
        name: "Ethernet".into(),
        description: "synthetic loopback adapter for learning tests".into(),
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

/// `LS_LOG=<filter>` (e.g. `voltget_core=debug`) prints the engine's log, to
/// read a sequence's refusals as they were classified.
fn log() {
    if let Ok(f) = std::env::var("LS_LOG") {
        let _ = tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::new(f)).with_test_writer().try_init();
    }
}

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        log();
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("voltget-learning-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        tokio::fs::create_dir_all(dir.join("downloads")).await.unwrap();
        // Production session settings; only the reporting cadence is faster.
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![wired()]);
        cfg.progress_interval = Duration::from_millis(100);
        let core = VoltGetCore::start(cfg).await.expect("core starts");
        Self { core, dir }
    }

    async fn download(&self, url: String, within: Duration) -> (voltget_app_api::DownloadDetails, Duration, usize) {
        let started = Instant::now();
        let id: DownloadId = self.core.create_download(CreateDownloadRequest::new(url, "")).await.unwrap();
        let deadline = started + within;
        let mut peak = 0;
        loop {
            let d = self.core.get_download(id).await.expect("download exists");
            peak = peak.max(d.volt_boost.as_ref().map_or(0, |b| b.active_connections));
            if d.summary.state.is_terminal() {
                assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
                return (d, started.elapsed(), peak);
            }
            assert!(Instant::now() <= deadline, "not finished within {within:?}: {:?}", d.summary.state);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The profile's only record, as written.
    fn record(&self) -> serde_json::Value {
        let text = std::fs::read_to_string(self.dir.join("state").join("volt-boost-profile.json")).unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
        v["entries"].as_object().and_then(|e| e.values().next().cloned()).unwrap_or(serde_json::Value::Null)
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

fn refused(origin: &TestOrigin) -> u64 {
    origin.stats().throttled_responses.load(Ordering::Relaxed)
}

/// An origin whose connections are each worth `PER_CONNECTION`.
fn per_connection(size: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.throttle_bps = Some(PER_CONNECTION);
    b
}

/// An edge that takes twelve and answers more with a timed lockout naming its
/// wait: the hexaqa shape (a cooldown while serving, after a climb).
fn cooldown_origin(size: u64) -> Behaviour {
    let mut b = per_connection(size);
    b.max_concurrent = Some(12);
    b.busy_cooldown = true;
    b.retry_after_secs = Some(2);
    b
}

/// **A cooldown origin is held under what it refused once it has said so.**
/// r1 climbs from 8 past the twelve the origin takes and is answered with its
/// lockout. One lockout episode is one answer, and one answer is not learned
/// as unsafe (a passing 503 must not hold an open origin for a week), so r2
/// may ask again; by then the origin has answered twice, and r3 and r4 start
/// under it and never ask it again. Measured: r3/r4 10.74-10.76 s with no
/// refusal in 12 of 12 runs (`tourn/ls7`). A refused level is never known
/// good at any point.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cooldown_origin_is_held_under_what_it_refused_from_the_next_download() {
    let origin = TestOrigin::start(cooldown_origin(40 * MIB)).await.unwrap();
    let h = Harness::start().await;
    for run in 1..=2 {
        let (d, _, _) = h.download(origin.file_url(), Duration::from_secs(120)).await;
        assert!(exact(&d, &origin));
        let rec = h.record();
        assert!(rec["good"]["max"].as_u64().is_some_and(|m| m <= 12), "r{run}: a refused level is never known good: {rec}");
    }
    let before = refused(&origin);
    assert!(before > 0, "the scenario needs the origin's limit crossed");
    // Held under twelve from now on, by whichever answer the refusals were
    // read as: an unsafe level (a cooldown answering the step), the
    // connection ceiling a lone refusal sets, or the pace a refused burst
    // sets (the test server's lockout shows as each, by timing).
    let rec = h.record();
    let unsafe_below = rec["unsafe_level"]["n"].as_u64().is_some_and(|n| (9..=13).contains(&n));
    let ceiling_below = rec["refused_above"].as_u64().is_some_and(|r| r <= 12);
    let paced_below = rec["pace"]["burst"].as_u64().is_some_and(|b| b <= 12);
    assert!(unsafe_below || ceiling_below || paced_below, "{rec}");
    for run in 3..=4 {
        let (d, _, peak) = h.download(origin.file_url(), Duration::from_secs(120)).await;
        assert!(exact(&d, &origin));
        assert_eq!(refused(&origin) - before, 0, "r{run} asked for more than the origin had refused (peak {peak}): {}", h.record());
        assert!(peak <= 12, "r{run} peak {peak}");
    }
}

/// **An outage teaches nothing.** r1 meets an origin refusing everything
/// for a moment (503 with a wait, nothing served), then downloads clean.
/// Nothing unsafe is learned and the record is not "refused before": c18
/// recorded the download's refusal and held the next download at its level.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outage_never_holds_an_open_origin() {
    let origin = TestOrigin::start(per_connection(40 * MIB)).await.unwrap();
    origin.set(|b| {
        b.refuse_sources = vec![("127.0.0.1".parse().unwrap(), 503)];
        b.refuse_retry_after_secs = Some(1);
    });
    let h = Harness::start().await;
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    origin.set(|b| b.refuse_sources.clear());
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let d = h.core.get_download(id).await.unwrap();
        if d.summary.state.is_terminal() {
            assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
            assert!(exact(&d, &origin));
            break;
        }
        assert!(Instant::now() <= deadline, "r1 did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let rec = h.record();
    assert!(rec.is_object(), "r1 judged its levels and is remembered");
    assert_eq!(rec["throttled"], serde_json::Value::Bool(false), "an outage held the next download: {rec}");
    assert!(rec.get("unsafe_level").is_none(), "{rec}");
}

/// **One clean level is remembered** (n76a B2 r1: 8 connections clean in
/// 6.97 s, nothing recorded). A short download judges its start and has no
/// time to step: known good at 8, which starts nothing of its own (8 is
/// where the next download starts anyway) and caps nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clean_single_level_download_is_remembered_and_caps_nothing() {
    let origin = TestOrigin::start(per_connection(14 * MIB)).await.unwrap();
    let h = Harness::start().await;
    let (d, _, peak) = h.download(origin.file_url(), Duration::from_secs(120)).await;
    assert!(exact(&d, &origin));
    assert_eq!(h.core.volt_boost_memory().remembered, 1, "one clean level is an answer (peak {peak})");
    let rec = h.record();
    assert_eq!(rec["throttled"], serde_json::Value::Bool(false), "{rec}");
    assert!(rec["good"]["n"].as_u64().is_some(), "{rec}");
}

/// Times r1..r4 from a fresh profile on a cooldown origin and an open one,
/// one JSON line per run to `$LS_OUT` (or stdout). `LS_TRIALS` (default 2),
/// `LS_ARM` labels the build.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn learning_sequence_bench() {
    use std::io::Write as _;
    let trials: u32 = std::env::var("LS_TRIALS").ok().and_then(|v| v.parse().ok()).unwrap_or(2);
    let arm = std::env::var("LS_ARM").unwrap_or_else(|_| "unlabelled".into());
    let only = std::env::var("LS_ONLY").ok();
    let mut out: Box<dyn std::io::Write> = match std::env::var("LS_OUT") {
        Ok(p) => Box::new(std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap()),
        Err(_) => Box::new(std::io::stdout()),
    };
    for trial in 1..=trials {
        for (name, behaviour) in [("seq-cooldown", cooldown_origin(64 * MIB)), ("seq-open", per_connection(64 * MIB))] {
            if only.as_deref().is_some_and(|o| !o.split(',').any(|x| x == name)) {
                continue;
            }
            let origin = TestOrigin::start(behaviour).await.unwrap();
            let h = Harness::start().await;
            for run in 1..=4 {
                let (r0, q0) = (refused(&origin), origin.stats().total_requests.load(Ordering::Relaxed));
                let (d, wall, peak) = h.download(origin.file_url(), Duration::from_secs(300)).await;
                let rec = h.record();
                writeln!(
                    out,
                    r#"{{"arm":{arm:?},"scenario":{name:?},"trial":{trial},"run":{run},"wall_s":{:.3},"exact":{},"refused":{},"requests":{},"peak":{peak},"record_throttled":{},"record_connections":{},"record":{}}}"#,
                    wall.as_secs_f64(),
                    exact(&d, &origin),
                    refused(&origin) - r0,
                    origin.stats().total_requests.load(Ordering::Relaxed) - q0,
                    rec["throttled"].as_bool().unwrap_or(false),
                    rec["connections"].as_u64().unwrap_or(0),
                    rec,
                )
                .unwrap();
                out.flush().unwrap();
            }
        }
    }
}
