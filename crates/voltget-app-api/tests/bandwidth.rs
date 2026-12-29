// SPDX-License-Identifier: AGPL-3.0-only
//! The global speed limit, end to end through the Core API: the setting the
//! status bar and Options write is what paces real bytes — one download,
//! several sharing it, through a proxy, and after a restart.
//!
//! Timing windows are generous on the fast side (a token bucket starts with a
//! short burst) and strict on the slow side only where "unlimited" would be
//! obviously faster: an unthrottled loopback origin serves these sizes in a
//! small fraction of a second.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadState, DownloadSummary, InterfaceSource, ProxyInput, ProxyKind, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin, TestProxy, TestProxyKind};

const MIB: u64 = 1024 * 1024;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(933),
        ipv6_if_index: 933,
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

fn dir() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-bandwidth-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    d
}

async fn core(d: &std::path::Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(d.join("state"), d.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.schedule_ticks = false;
    VoltGetCore::start(cfg).await.unwrap()
}

async fn add(core: &VoltGetCore, url: String, name: &str) -> DownloadId {
    let mut req = CreateDownloadRequest::new(url, "");
    req.file_name = Some(name.into());
    core.create_download(req).await.unwrap()
}

async fn finish(core: &VoltGetCore, id: DownloadId) -> DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed {
            return s;
        }
        assert!(!matches!(s.state, DownloadState::Failed | DownloadState::Cancelled), "{:?}", s.error);
        assert!(Instant::now() < deadline, "never finished: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Counts the time this whole process did not run. A limit is never made up
/// for: a process stopped for two seconds ends two seconds later, as it
/// should, and the window below is about the limiter (103: stopped 1, 2 and
/// 3 s on purpose, 3 MiB at 1 MiB/s took 3.8, 4.8 and 5.8 s). A thread of its
/// own that only sleeps: late by a tenth of a second or more, nothing here
/// had the processor. What the limiter or the Core holds up does not delay
/// it, and counts in full.
struct Lost {
    ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Lost {
    fn watch() -> Self {
        let l = Self { ms: Default::default(), stop: Default::default() };
        let (ms, stop) = (l.ms.clone(), l.stop.clone());
        std::thread::spawn(move || {
            let mut last = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
                let late = last.elapsed().saturating_sub(Duration::from_millis(10));
                if late >= Duration::from_millis(100) {
                    ms.fetch_add(late.as_millis() as u64, Ordering::Relaxed);
                }
                last = Instant::now();
            }
        });
        l
    }

    /// Seconds since `start`, less what was lost.
    fn secs_since(&self, start: Instant) -> f64 {
        let (all, lost) = (start.elapsed().as_secs_f64(), self.ms.load(Ordering::Relaxed) as f64 / 1000.0);
        println!("{all:.2} s, of which the process did not run for {lost:.2} s");
        all - lost
    }
}

impl Drop for Lost {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Where a run's time went, for one that comes out over its window: the
/// origin's first and last byte, against the moment it was seen complete.
fn say(tag: &str, origin: &TestOrigin, start: Instant, secs: f64) {
    let spans = origin.stats().spans();
    let at = |t: Option<Instant>| t.map(|t| t.saturating_duration_since(start).as_millis());
    let (first, last) = (at(spans.iter().filter_map(|s| s.first_byte).min()), at(spans.iter().filter_map(|s| s.last_byte).max()));
    println!("{tag}: complete after {:.0} ms, the origin's first byte at {first:?} ms, its last at {last:?} ms, {} requests", secs * 1000.0, spans.len());
}

fn served(size: u64) -> Behaviour {
    Behaviour::serving(Behaviour::pseudo_random(size as usize))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_global_limit_paces_one_download() {
    let d = dir();
    let origin = TestOrigin::start(served(3 * MIB)).await.unwrap();
    let core = core(&d).await;
    core.set_global_limit(Some(MIB)).await.unwrap();
    let (start, lost) = (Instant::now(), Lost::watch());
    let id = add(&core, origin.file_url(), "one.bin").await;
    let s = finish(&core, id).await;
    let secs = lost.secs_since(start);
    say("one download", &origin, start, secs);
    assert!((1.8..=5.0).contains(&secs), "3 MiB at 1 MiB/s took {secs:.2} s");
    assert_eq!(std::fs::read(&s.destination).unwrap(), origin.body().as_ref());
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_downloads_share_one_global_limit() {
    let d = dir();
    let origin = TestOrigin::start(served(3 * MIB)).await.unwrap();
    let core = core(&d).await;
    core.set_global_limit(Some(2 * MIB)).await.unwrap();
    let start = Instant::now();
    let a = add(&core, format!("{}?a", origin.file_url()), "a.bin").await;
    let b = add(&core, format!("{}?b", origin.file_url()), "b.bin").await;
    let (sa, sb) = tokio::join!(finish(&core, a), finish(&core, b));
    let secs = start.elapsed().as_secs_f64();
    // 6 MiB through one 2 MiB/s limit: shared, not 2 MiB/s each.
    assert!((2.3..=5.5).contains(&secs), "two downloads under a shared 2 MiB/s took {secs:.2} s");
    assert_eq!(std::fs::read(&sa.destination).unwrap(), origin.body().as_ref());
    assert_eq!(std::fs::read(&sb.destination).unwrap(), origin.body().as_ref());
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_global_limit_paces_a_download_through_a_proxy() {
    let d = dir();
    let origin = TestOrigin::start(served(3 * MIB)).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    let core = core(&d).await;
    core.set_proxy(Some(ProxyInput { kind: ProxyKind::Http, host: "127.0.0.1".into(), port: proxy.addr.port(), username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    core.set_global_limit(Some(MIB)).await.unwrap();
    let (start, lost) = (Instant::now(), Lost::watch());
    let id = add(&core, origin.file_url(), "proxied.bin").await;
    let s = finish(&core, id).await;
    let secs = lost.secs_since(start);
    say("through a proxy", &origin, start, secs);
    assert!((1.8..=5.0).contains(&secs), "3 MiB through a proxy at 1 MiB/s took {secs:.2} s");
    assert!(proxy.stats.tunnels.load(Ordering::Relaxed) >= 1, "the download did not go through the proxy");
    assert_eq!(std::fs::read(&s.destination).unwrap(), origin.body().as_ref());
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_restart_the_limit_still_paces_not_only_reads_back() {
    let d = dir();
    let origin = TestOrigin::start(served(3 * MIB)).await.unwrap();
    let first = core(&d).await;
    first.set_global_limit(Some(MIB)).await.unwrap();
    first.shutdown().await.unwrap();

    let again = core(&d).await;
    assert_eq!(again.snapshot().await.settings.global_limit_bps, Some(MIB));
    let (start, lost) = (Instant::now(), Lost::watch());
    let id = add(&again, origin.file_url(), "after-restart.bin").await;
    finish(&again, id).await;
    let secs = lost.secs_since(start);
    say("after a restart", &origin, start, secs);
    assert!((1.8..=5.0).contains(&secs), "after a restart, 3 MiB at 1 MiB/s took {secs:.2} s");

    // And removing it lifts it.
    again.set_global_limit(None).await.unwrap();
    let start = Instant::now();
    let id = add(&again, format!("{}?free", origin.file_url()), "free.bin").await;
    finish(&again, id).await;
    assert!(start.elapsed() < Duration::from_millis(1500), "unlimited took {:?}", start.elapsed());
    again.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&d);
}

/// A download's own limit, set in the moment it is being started: the run was
/// made from the request as it was before, and nobody told it. It showed the
/// limit and ran at full speed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_limit_set_while_a_download_starts_is_kept() {
    let d = dir();
    let origin = TestOrigin::start(served(4 * MIB)).await.unwrap();
    let core = std::sync::Arc::new(core(&d).await);
    let mut events = core.subscribe_events();
    for round in 0..40 {
        let (c, url) = (core.clone(), origin.url("/f.bin"));
        let adding = tokio::spawn(async move { add(&c, url, &format!("{round}.bin")).await });
        let id = loop {
            if let CoreEvent::DownloadCreated(s) = events.recv().await.unwrap() {
                break s.id;
            }
        };
        // At another moment of the start each time.
        tokio::time::sleep(Duration::from_micros(400 * round)).await;
        core.set_download_limit(id, Some(256 * 1024)).await.unwrap();
        assert_eq!(adding.await.unwrap(), id);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let s = core.get_download(id).await.unwrap().summary;
        assert_ne!(s.state, DownloadState::Completed, "round {round}: 4 MiB at 256 KiB/s were whole at once");
        core.remove(id, true).await.unwrap();
    }
    core.shutdown().await.unwrap();
}
