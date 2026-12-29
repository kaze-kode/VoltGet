// SPDX-License-Identifier: AGPL-3.0-only
//! The alternative torrent speed at the Core (Torrent program S12 row 2):
//! by hand and on a schedule, read back from libtorrent itself; boundaries,
//! a switch by hand holding until the next one, a restart deciding again from
//! the new time; HTTP downloads keep their usual limit. The clock and time
//! zone are given (Berlin, with its daylight saving).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use chrono_tz::Europe::Berlin;
use voltget_app_api::speed_schedule::{AltSpeed, SpeedMode, SpeedWindow};
use voltget_app_api::{CoreConfig, CreateTorrentRequest, CreationState, InterfaceSource, VoltGetCore};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(tag: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-taltspeed-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Dir(d)
}

fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
    let local = NaiveDateTime::new(NaiveDate::from_ymd_opt(y, mo, d).unwrap(), NaiveTime::from_hms_opt(h, mi, 0).unwrap());
    Berlin.from_local_datetime(&local).earliest().unwrap().timestamp()
}

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(Vec::new());
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.torrent.dht = false;
    cfg.torrent.local_discovery = false;
    cfg.torrent.disable_trackers = true;
    cfg.torrent.local_test_swarm = true;
    cfg.torrent.initial_peers = Vec::<SocketAddr>::new();
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    VoltGetCore::start(cfg).await.unwrap()
}

/// Something shared, so the engine runs (after a restart it seeds again).
async fn engine_running(core: &VoltGetCore, dir: &Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    let out = dir.join("one.torrent");
    if !out.exists() {
        let src = dir.join("downloads").join("one.bin");
        std::fs::write(&src, vec![7u8; 100_000]).unwrap();
        let id = core
            .create_torrent(CreateTorrentRequest {
                source: src.to_string_lossy().into_owned(),
                output: out.to_string_lossy().into_owned(),
                start_seeding: true,
                ..Default::default()
            })
            .await
            .unwrap();
        while core.torrent_creation(id).await.unwrap().state == CreationState::Hashing {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    while core.torrent_session_rates().await.is_empty() || !core.list_downloads().await.iter().any(|d| d.torrent.as_ref().is_some_and(|t| t.phase == voltget_app_api::TorrentPhase::Seeding)) {
        assert!(Instant::now() < deadline, "the engine never started, or the shared torrent never seeded");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// What libtorrent's standard session holds.
async fn rates(core: &VoltGetCore) -> (Option<i64>, Option<i64>) {
    core.torrent_session_rates().await[0]
}

const NINE_TO_FIVE: SpeedWindow = SpeedWindow { days: [true; 7], from: 9 * 60, to: 17 * 60 };

fn alt(mode: SpeedMode, windows: Vec<SpeedWindow>) -> AltSpeed {
    AltSpeed { mode, download_bps: Some(200_000), upload_bps: Some(50_000), windows, override_until: None }
}

/// AS-01: by hand: the alternative limits are libtorrent's while on, the
/// usual ones (here only an upload limit) when off; HTTP's limit is never
/// touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn by_hand_the_alternative_limits_are_what_libtorrent_holds() {
    let dir = scratch("hand");
    let core = start(&dir.0).await;
    core.set_global_upload_limit(Some(1_000_000)).await.unwrap();
    engine_running(&core, &dir.0).await;
    let now = at(2026, 10, 7, 12, 0);
    assert_eq!(rates(&core).await, (None, Some(1_000_000)), "the usual limits");
    core.set_torrent_alt_speed_at(alt(SpeedMode::Alternative, Vec::new()), now, &Berlin).await.unwrap();
    assert_eq!(rates(&core).await, (Some(200_000), Some(50_000)), "the alternative ones");
    assert!(core.torrent_alt_speed_at(now, &Berlin).await.active);
    let http_before = core.settings().await.global_limit_bps;
    core.switch_torrent_alt_speed_at(false, now, &Berlin).await.unwrap();
    assert_eq!(rates(&core).await, (None, Some(1_000_000)), "back to the usual");
    assert_eq!(core.torrent_alt_speed_at(now, &Berlin).await.settings.mode, SpeedMode::Normal);
    assert_eq!(core.settings().await.global_limit_bps, http_before, "HTTP's limit is not the alternative speed's");
    // New alternative limits while on apply at once.
    core.switch_torrent_alt_speed_at(true, now, &Berlin).await.unwrap();
    let mut faster = alt(SpeedMode::Alternative, Vec::new());
    faster.download_bps = Some(400_000);
    core.set_torrent_alt_speed_at(faster, now, &Berlin).await.unwrap();
    assert_eq!(rates(&core).await, (Some(400_000), Some(50_000)));
    assert!(core.set_torrent_alt_speed_at(alt(SpeedMode::Scheduled, vec![SpeedWindow { days: [false; 7], from: 0, to: 60 }]), now, &Berlin).await.is_err(), "no days");
    core.shutdown().await.unwrap();
}

/// AS-02: on a schedule, 09:00-17:00: on from the first minute, off at the
/// last; a switch by hand holds until the next boundary, then the schedule
/// carries on; after a restart it is decided again from the new time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_a_schedule_boundaries_a_switch_by_hand_and_a_restart() {
    let dir = scratch("schedule");
    let core = start(&dir.0).await;
    engine_running(&core, &dir.0).await;
    let normal = (None, None);
    let alternative = (Some(200_000), Some(50_000));
    core.set_torrent_alt_speed_at(alt(SpeedMode::Scheduled, vec![NINE_TO_FIVE]), at(2026, 10, 7, 8, 59), &Berlin).await.unwrap();
    assert_eq!(rates(&core).await, normal, "08:59");
    let s = core.torrent_alt_speed_at(at(2026, 10, 7, 8, 59), &Berlin).await;
    assert_eq!((s.active, s.next_change_unix), (false, Some(at(2026, 10, 7, 9, 0))));
    core.apply_schedule_at(at(2026, 10, 7, 9, 0), &Berlin).await;
    assert_eq!(rates(&core).await, alternative, "09:00");
    core.apply_schedule_at(at(2026, 10, 7, 16, 59), &Berlin).await;
    assert_eq!(rates(&core).await, alternative, "16:59");
    core.apply_schedule_at(at(2026, 10, 7, 17, 0), &Berlin).await;
    assert_eq!(rates(&core).await, normal, "17:00");
    // Off by hand at 10:30 the next day: until 17:00, then the schedule.
    core.apply_schedule_at(at(2026, 10, 8, 10, 0), &Berlin).await;
    assert_eq!(rates(&core).await, alternative);
    core.switch_torrent_alt_speed_at(false, at(2026, 10, 8, 10, 30), &Berlin).await.unwrap();
    assert_eq!(rates(&core).await, normal, "off by hand");
    core.apply_schedule_at(at(2026, 10, 8, 16, 59), &Berlin).await;
    assert_eq!(rates(&core).await, normal, "still off by hand at 16:59");
    core.apply_schedule_at(at(2026, 10, 8, 17, 0), &Berlin).await;
    core.apply_schedule_at(at(2026, 10, 9, 9, 0), &Berlin).await;
    assert_eq!(rates(&core).await, alternative, "the next window applies as usual");
    core.shutdown().await.unwrap();

    // A restart: kept, and decided from the new time (here outside).
    let core = start(&dir.0).await;
    engine_running(&core, &dir.0).await;
    assert_eq!(core.torrent_alt_speed_at(at(2026, 10, 9, 20, 0), &Berlin).await.settings.windows, vec![NINE_TO_FIVE], "kept");
    core.apply_schedule_at(at(2026, 10, 9, 20, 0), &Berlin).await;
    assert_eq!(rates(&core).await, normal);
    core.apply_schedule_at(at(2026, 10, 10, 9, 30), &Berlin).await;
    assert_eq!(rates(&core).await, alternative, "the PC woke inside a window");
    core.shutdown().await.unwrap();
}
