// SPDX-License-Identifier: AGPL-3.0-only
//! RC2 issue 12 benchmark, local origin only (`--ignored`, release build).
//!
//! The user opens Add Download at t = 0, waits `dwell` with the dialog open,
//! then clicks Download Now. Three ways VoltGet can spend that time:
//!
//! * `rc2`: RC2 as shipped before issue 12 (probe and the 4 MiB start
//!   prefetch, which RC2 ran without asking; here with the setting on, as
//!   that is what allows it now);
//! * `off`: the setting off, the new default: the probe only;
//! * `pre`: the setting on and the dialog's full pre-download.
//!
//! Reported per run, separately, as the brief asks: bytes served before
//! Download Now, bytes of the file kept, bytes served twice or thrown away,
//! time to the first byte of the file, Download Now -> done, and dialog open
//! -> done. Every file is compared with the origin byte for byte.
//!
//! Environment: `I12_BENCH_DIR` puts the data folder and destination on
//! another volume (an HDD, say); `I12_BENCH_REPS` (default 3).

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: usize = 1024 * 1024;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(936),
        ipv6_if_index: 936,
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

fn scratch(tag: &str) -> PathBuf {
    let base = std::env::var("I12_BENCH_DIR").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join(format!("voltget-i12-bench-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    dir
}

#[derive(Clone, Copy)]
struct Case {
    name: &'static str,
    size: usize,
    /// The origin's whole capacity, bytes per second.
    capacity: u64,
    ranges: bool,
    /// Time to the first byte of each response: a far server.
    ttfb: Duration,
}

struct Run {
    mode: &'static str,
    dwell_ms: u64,
    before_start: u64,
    kept_at_start: u64,
    served_total: u64,
    duplicate: u64,
    first_byte_ms: Option<u64>,
    start_to_done_ms: u64,
    open_to_done_ms: u64,
}

async fn one(case: Case, mode: &'static str, dwell: Duration, rep: usize) -> Run {
    let dir = scratch(&format!("{}-{mode}-{}-{rep}", case.name, dwell.as_millis()));
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    let core = VoltGetCore::start(cfg).await.unwrap();
    if mode != "off" {
        core.set_predownload(true).await.unwrap();
    }
    let mut b = Behaviour::serving(Behaviour::pseudo_random(case.size));
    b.origin_capacity_bps = Some(case.capacity);
    b.support_ranges = case.ranges;
    b.advertise_accept_ranges = case.ranges;
    b.response_delay = Some(case.ttfb);
    let origin = TestOrigin::start(b).await.unwrap();
    let url = origin.file_url();
    let served = || origin.stats().body_bytes_sent.load(Ordering::Relaxed);

    // t = 0: the dialog opens with the link.
    let opened = Instant::now();
    let info = core.probe_url(&url).await.unwrap();
    let mut pre = None;
    if mode == "pre" {
        let mut req = CreateDownloadRequest::new(url.clone(), "");
        req.size_hint = info.size;
        pre = core.begin_predownload(req).await.ok();
    }
    // Time to the first byte of the file kept (pre-download) during the dwell.
    let mut first_byte: Option<Duration> = None;
    while opened.elapsed() < dwell {
        if first_byte.is_none() {
            let got = match pre {
                Some(id) => core.predownload_status(id).await.map(|s| s.downloaded_bytes).unwrap_or(0),
                None => core.prefetched_bytes(),
            };
            if got > 0 {
                first_byte = Some(opened.elapsed());
            }
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let before_start = served().saturating_sub(1);
    let kept_at_start = match pre {
        Some(id) => core.predownload_status(id).await.map(|s| s.downloaded_bytes).unwrap_or(0),
        None => core.prefetched_bytes(),
    };

    // Download Now.
    let start = Instant::now();
    let req = CreateDownloadRequest::new(url.clone(), "");
    let id = match pre {
        Some(id) => core.commit_predownload(id, req).await.unwrap(),
        None => core.create_download(req).await.unwrap(),
    };
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if first_byte.is_none() && s.downloaded_bytes > 0 {
            first_byte = Some(opened.elapsed());
        }
        match s.state {
            DownloadState::Completed => {
                assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref(), "{} {mode}: byte for byte", case.name);
                break;
            }
            DownloadState::Failed => panic!("{} {mode}: {:?}", case.name, s.error),
            _ => {}
        }
        assert!(start.elapsed() < Duration::from_secs(120));
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let done = Instant::now();
    let served_total = served();
    core.shutdown().await.ok();
    voltget_testserver::scratch::remove_dir(&dir);
    Run {
        mode,
        dwell_ms: dwell.as_millis() as u64,
        before_start,
        kept_at_start,
        served_total,
        duplicate: served_total.saturating_sub(case.size as u64 + 1),
        first_byte_ms: first_byte.map(|d| d.as_millis() as u64),
        start_to_done_ms: (done - start).as_millis() as u64,
        open_to_done_ms: (done - opened).as_millis() as u64,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark: run with --ignored --nocapture in release"]
async fn i12_bench() {
    let reps: usize = std::env::var("I12_BENCH_REPS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let cases = [
        Case { name: "small-4MiB", size: 4 * MIB, capacity: 32 * MIB as u64, ranges: true, ttfb: Duration::from_millis(150) },
        Case { name: "large-128MiB", size: 128 * MIB, capacity: 32 * MIB as u64, ranges: true, ttfb: Duration::from_millis(150) },
        Case { name: "norange-32MiB", size: 32 * MIB, capacity: 16 * MIB as u64, ranges: false, ttfb: Duration::from_millis(150) },
    ];
    println!("case,mode,dwell_ms,rep,before_start,kept_at_start,served_total,duplicate,first_byte_ms,start_to_done_ms,open_to_done_ms");
    for case in cases {
        for dwell in [Duration::from_millis(500), Duration::from_secs(2), Duration::from_secs(5)] {
            for rep in 0..reps {
                // Modes alternate in order per repetition, so drift hits all alike.
                let order: [&'static str; 3] = match rep % 3 {
                    0 => ["rc2", "off", "pre"],
                    1 => ["pre", "rc2", "off"],
                    _ => ["off", "pre", "rc2"],
                };
                for mode in order {
                    let r = one(case, mode, dwell, rep).await;
                    println!(
                        "{},{},{},{},{},{},{},{},{},{},{}",
                        case.name, r.mode, r.dwell_ms, rep, r.before_start, r.kept_at_start, r.served_total, r.duplicate,
                        r.first_byte_ms.map(|v| v.to_string()).unwrap_or_default(), r.start_to_done_ms, r.open_to_done_ms
                    );
                }
            }
        }
    }
}
