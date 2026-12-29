// SPDX-License-Identifier: AGPL-3.0-only
//! ENG-027: a download speed limit by time of day. The clock and time zone
//! are given (Berlin, with its daylight saving); the limit reaches a running
//! HTTP download at the boundary.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use chrono_tz::Europe::Berlin;
use voltget_app_api::speed_schedule::{AltSpeed, SpeedMode, SpeedWindow};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-limit-schedule-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Dir(d)
}

fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
    let local = NaiveDateTime::new(NaiveDate::from_ymd_opt(y, mo, d).unwrap(), NaiveTime::from_hms_opt(h, mi, 0).unwrap());
    Berlin.from_local_datetime(&local).earliest().unwrap().timestamp()
}

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(968),
        ipv6_if_index: 968,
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

/// Weekdays 09:00–17:00 at `bps`.
fn office_hours(bps: Option<u64>) -> AltSpeed {
    AltSpeed { mode: SpeedMode::Scheduled, download_bps: bps, upload_bps: None, windows: vec![SpeedWindow { days: [true, true, true, true, true, false, false], from: 9 * 60, to: 17 * 60 }], override_until: None }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_scheduled_limit_applies_inside_its_windows_and_the_global_one_outside() {
    let dir = scratch("windows");
    let core = start(&dir.0).await;
    core.set_global_limit(Some(5_000_000)).await.unwrap();
    // Monday 2026-10-19.
    core.set_limit_schedule_at(office_hours(Some(200_000)), at(2026, 10, 19, 8, 59), &Berlin).await.unwrap();
    assert_eq!(core.http_download_limit(), Some(5_000_000), "before the window: the global limit");
    let s = core.limit_schedule_at(at(2026, 10, 19, 8, 59), &Berlin).await;
    assert_eq!((s.active, s.next_change_unix), (false, Some(at(2026, 10, 19, 9, 0))));

    core.apply_schedule_at(at(2026, 10, 19, 9, 0), &Berlin).await;
    assert_eq!(core.http_download_limit(), Some(200_000), "at 09:00 the scheduled one");
    core.apply_schedule_at(at(2026, 10, 19, 16, 59), &Berlin).await;
    assert_eq!(core.http_download_limit(), Some(200_000));
    core.apply_schedule_at(at(2026, 10, 19, 17, 0), &Berlin).await;
    assert_eq!(core.http_download_limit(), Some(5_000_000), "at 17:00 the global one again");
    // Saturday: no window.
    core.apply_schedule_at(at(2026, 10, 24, 10, 0), &Berlin).await;
    assert_eq!(core.http_download_limit(), Some(5_000_000));

    // "No limit" at night, past midnight: 22:00 to 06:00 every day.
    let night = AltSpeed { mode: SpeedMode::Scheduled, download_bps: None, upload_bps: None, windows: vec![SpeedWindow { days: [true; 7], from: 22 * 60, to: 6 * 60 }], override_until: None };
    core.set_limit_schedule_at(night, at(2026, 10, 24, 21, 0), &Berlin).await.unwrap();
    assert_eq!(core.http_download_limit(), Some(5_000_000));
    core.apply_schedule_at(at(2026, 10, 24, 23, 30), &Berlin).await;
    assert_eq!(core.http_download_limit(), None, "unlimited overnight");
    // Across the change back from summer time (2026-10-25 03:00 → 02:00).
    core.apply_schedule_at(at(2026, 10, 25, 5, 59), &Berlin).await;
    assert_eq!(core.http_download_limit(), None);
    core.apply_schedule_at(at(2026, 10, 25, 6, 0), &Berlin).await;
    assert_eq!(core.http_download_limit(), Some(5_000_000));

    // By hand, while scheduled: held until the next boundary, then the
    // schedule carries on.
    core.switch_limit_schedule_at(true, at(2026, 10, 25, 12, 0), &Berlin).await.unwrap();
    assert_eq!(core.http_download_limit(), None, "switched on by hand");
    core.apply_schedule_at(at(2026, 10, 25, 21, 59), &Berlin).await;
    assert_eq!(core.http_download_limit(), None, "still held");
    core.apply_schedule_at(at(2026, 10, 26, 6, 0), &Berlin).await;
    assert_eq!(core.http_download_limit(), Some(5_000_000), "the schedule carries on after its boundary");

    // A limit the limiter cannot keep is refused, and the schedule stays.
    assert!(core.set_limit_schedule_at(office_hours(Some(1)), at(2026, 10, 26, 10, 0), &Berlin).await.is_err());
    let bad = AltSpeed { windows: vec![SpeedWindow { days: [false; 7], from: 0, to: 60 }], ..office_hours(Some(200_000)) };
    assert!(core.set_limit_schedule_at(bad, at(2026, 10, 26, 10, 0), &Berlin).await.is_err());
    assert_eq!(core.limit_schedule_at(at(2026, 10, 26, 10, 0), &Berlin).await.settings.download_bps, None);

    // Kept across a restart, and decided again from the new time.
    core.set_limit_schedule_at(office_hours(Some(300_000)), at(2026, 10, 26, 10, 0), &Berlin).await.unwrap();
    assert_eq!(core.http_download_limit(), Some(300_000));
    core.shutdown().await.unwrap();
    let core = start(&dir.0).await;
    assert_eq!(core.limit_schedule_at(at(2026, 10, 26, 10, 0), &Berlin).await.settings, office_hours(Some(300_000)));
    core.apply_schedule_at(at(2026, 10, 26, 10, 0), &Berlin).await;
    assert_eq!(core.http_download_limit(), Some(300_000));
    core.shutdown().await.unwrap();
}

/// The boundary reaches a download already running: held to the scheduled
/// limit inside the window, at full speed the moment it ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_download_keeps_to_the_limit_until_the_boundary_then_runs_free() {
    let dir = scratch("wire");
    let body = Behaviour::pseudo_random(8 * 1024 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let core = start(&dir.0).await;
    core.set_limit_schedule_at(office_hours(Some(256 * 1024)), at(2026, 10, 19, 9, 30), &Berlin).await.unwrap();
    assert_eq!(core.http_download_limit(), Some(256 * 1024));

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("scheduled.bin".into());
    let id = core.create_download(req).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let held = core.get_download(id).await.unwrap().summary;
    assert_eq!(held.state, DownloadState::Downloading, "{held:?}");
    // 3 s at 256 KiB/s, with the limiter's burst: well under 2 MiB of 8.
    assert!(held.downloaded_bytes < 2 * 1024 * 1024, "held to the scheduled limit: {} bytes", held.downloaded_bytes);

    // 17:00: the window ends; no global limit is set.
    let freed = Instant::now();
    core.apply_schedule_at(at(2026, 10, 19, 17, 0), &Berlin).await;
    assert_eq!(core.http_download_limit(), None);
    while core.get_download(id).await.unwrap().summary.state != DownloadState::Completed {
        assert!(freed.elapsed() < Duration::from_secs(10), "never finished after the limit was lifted");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The rest, about 7 MiB, at loopback speed rather than 256 KiB/s (28 s).
    assert!(freed.elapsed() < Duration::from_secs(10), "{:?}", freed.elapsed());
    let d = core.get_download(id).await.unwrap().summary;
    assert_eq!(std::fs::read(&d.destination).unwrap(), body.as_ref());
    core.shutdown().await.unwrap();
}

/// Bytes a download has after `wait`, and the rate over that time.
async fn rate_over(core: &VoltGetCore, id: voltget_app_api::DownloadId, wait: Duration) -> f64 {
    let b0 = core.get_download(id).await.unwrap().summary.downloaded_bytes;
    let t0 = Instant::now();
    tokio::time::sleep(wait).await;
    let b1 = core.get_download(id).await.unwrap().summary.downloaded_bytes;
    (b1 - b0) as f64 / t0.elapsed().as_secs_f64()
}

/// The other way (ENG-027): a download running at full speed at 08:59 is
/// held to the scheduled limit once 09:00 is applied, with nothing restarted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_download_slows_to_the_scheduled_limit_at_the_boundary() {
    const CAP: u64 = 256 * 1024;
    let dir = scratch("into");
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024 * 1024));
    b.throttle_bps = Some(4_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    core.set_acceleration(voltget_app_api::Acceleration::SingleConnection).await.unwrap();
    core.set_limit_schedule_at(office_hours(Some(CAP)), at(2026, 10, 19, 8, 59), &Berlin).await.unwrap();
    assert_eq!(core.http_download_limit(), None, "08:59: no limit");

    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("into-window.bin".into());
    let id = core.create_download(req).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let free = rate_over(&core, id, Duration::from_secs(2)).await;
    assert!(free > 2_000_000.0, "before 09:00 at the origin's pace: {free:.0} B/s");

    core.apply_schedule_at(at(2026, 10, 19, 9, 0), &Berlin).await;
    assert_eq!(core.http_download_limit(), Some(CAP));
    // The limiter's burst spent, the rate is the cap.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let held = rate_over(&core, id, Duration::from_secs(3)).await;
    println!("08:59 {free:.0} B/s; after 09:00 {held:.0} B/s (cap {CAP})");
    assert!(held <= CAP as f64 * 1.25, "held to the scheduled limit: {held:.0} B/s");
    assert!(held >= CAP as f64 * 0.5, "still running at the limit: {held:.0} B/s");
    let s = core.get_download(id).await.unwrap().summary;
    assert_eq!(s.state, DownloadState::Downloading, "{s:?}");
    core.cancel(id).await.unwrap();
    core.shutdown().await.unwrap();
}

/// ENG-027.2: the tick knows the next boundary, so it wakes at it rather
/// than up to 15 s after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tick_is_told_the_next_boundary() {
    let dir = scratch("boundary");
    let core = start(&dir.0).await;
    core.set_limit_schedule_at(office_hours(Some(200_000)), at(2026, 10, 19, 8, 59), &Berlin).await.unwrap();
    let now = at(2026, 10, 19, 8, 59) + 30;
    let b = core.schedule_boundaries_at(now, &Berlin).await;
    assert!(b.contains(&at(2026, 10, 19, 9, 0)), "the window's start: {b:?}");
    let delay = voltget_app_api::schedule::tick_delay(now as u64 * 1000, b);
    assert_eq!(delay, Duration::from_millis(30_020).min(Duration::from_secs(voltget_app_api::schedule::TICK_SECS)));
    // Inside the window, its end.
    let b = core.schedule_boundaries_at(at(2026, 10, 19, 16, 59) + 50, &Berlin).await;
    assert!(b.contains(&at(2026, 10, 19, 17, 0)), "the window's end: {b:?}");
    assert_eq!(voltget_app_api::schedule::tick_delay((at(2026, 10, 19, 16, 59) + 50) as u64 * 1000, b), Duration::from_millis(10_020));
    core.shutdown().await.unwrap();
}

/// ENG-027.2 on the real clock and the PC's time zone, with the Core's own
/// tick: a window starting at the next minute is applied within a second of
/// it (it was up to 15 s late). Waits for that minute, so it runs on request:
/// `cargo test -p voltget-app-api --test limit_schedule -- --ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real clock: waits up to a minute"]
async fn on_the_real_clock_a_window_start_is_applied_as_it_passes() {
    use chrono::Timelike;
    let dir = scratch("realclock");
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.network_probe = Some(Arc::new(|| true));
    cfg.schedule_ticks = true;
    // The case that was late: started (its tick then sleeps 15 s, no window
    // known) 8 to 12 s before a minute, and the window starting at that
    // minute saved right after. Without a wake the tick slept past it.
    while !(48..=52).contains(&chrono::Local::now().second()) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let core = VoltGetCore::start(cfg).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let now = chrono::Local::now();
    let from = ((now.hour() * 60 + now.minute() + 1) % 1440) as u16;
    let boundary = (now.timestamp() / 60 + 1) * 60;
    let window = AltSpeed { mode: SpeedMode::Scheduled, download_bps: Some(1_048_576), upload_bps: None, windows: vec![SpeedWindow { days: [true; 7], from, to: (from + 5) % 1440 }], override_until: None };
    core.set_limit_schedule(window).await.unwrap();
    assert_eq!(core.http_download_limit(), None, "before the window");
    let applied = loop {
        if core.http_download_limit() == Some(1_048_576) {
            break std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        }
        assert!(chrono::Local::now().timestamp() < boundary + 20, "not applied 20 s after the boundary");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let late_ms = applied - boundary * 1000;
    println!("ENG-027.2 real clock: boundary {boundary}, applied {late_ms} ms after it");
    assert!((0..=1_000).contains(&late_ms), "applied {late_ms} ms after the boundary");
    core.shutdown().await.unwrap();
}
