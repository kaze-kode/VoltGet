// SPDX-License-Identifier: AGPL-3.0-only
//! What a per-download speed limit costs on the wire (MP3 Phase N, N-OS-03).
//!
//! The release storm (200 pause/resume pairs of a download held to 96 KiB/s)
//! had the origin send 1,017 MiB beyond a 48 MiB file. This measures the two
//! parts apart: bytes sent while the limit holds steady, and bytes sent per
//! pause and resume.
//!
//! Measured (2026-10-07, 398f9aa, debug): steady, the origin writes 106-118
//! KiB/s for 96 KiB/s counted. A pause takes hold in about 0.2 s (0.8 s the
//! first time). Per pause and resume one second apart the origin writes 4.7
//! MiB beyond what is kept, but the client reads only 0.03 MiB of it (the
//! quota's count): the rest is the origin's writes left in socket buffers
//! when the pause closes the connections. VoltGet does not pull data it
//! then throws away; what crossed the wire is bounded by its receive windows.
//! Since 104 the quota counts those buffers too, as they did arrive: 2.1 MiB
//! of the 4.1 the origin writes per pair (2026-12-14, loopback).

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(961),
        ipv6_if_index: 961,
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement: cargo test -p voltget-app-api --test rate_limit_wire -- --ignored --nocapture"]
async fn what_a_speed_limit_costs_on_the_wire() {
    let dir = std::env::temp_dir().join(format!("voltget-limit-wire-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.network_probe = Some(std::sync::Arc::new(|| true));
    let core = VoltGetCore::start(cfg).await.unwrap();
    // A quota counts what the client read from the network, kept or not.
    core.add_quota(voltget_app_api::QuotaInput {
        scope: voltget_app_api::QuotaScope::All,
        period: voltget_app_api::QuotaPeriod::Monthly(1),
        limit_bytes: 1 << 50,
        enabled: true,
        action: Default::default(),
        warn_percent: None,
    })
    .await
    .unwrap();

    // The storm's scenario: 48 MiB, each response paced to 1 MiB/s.
    let mut b = Behaviour::serving(Behaviour::pseudo_random(48 * MIB as usize));
    b.throttle_bps = Some(MIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let sent = || origin.stats().body_bytes_sent.load(Ordering::Relaxed);

    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), dir.join("downloads").to_string_lossy())).await.unwrap();
    core.set_download_limit(id, Some(96 * 1024)).await.unwrap();
    // Settle, then three steady stretches: buffers filling once show as an
    // excess that shrinks; a limit the wire does not keep, as one that stays.
    tokio::time::sleep(Duration::from_secs(5)).await;
    for w in 1..=3 {
        let (s0, c0, t0) = (sent(), counted(&core, id).await, Instant::now());
        tokio::time::sleep(Duration::from_secs(20)).await;
        let (s1, c1, dt) = (sent(), counted(&core, id).await, t0.elapsed().as_secs_f64());
        println!(
            "steady {w}: sent {:.0} KiB/s, counted {:.0} KiB/s over {dt:.1} s",
            (s1 - s0) as f64 / 1024.0 / dt,
            (c1 - c0) as f64 / 1024.0 / dt
        );
    }

    // Pause and resume: how long until each takes hold, and what each pair
    // sends beyond what is kept.
    let pairs = 10;
    let (s2, c2, r2) = (sent(), counted(&core, id).await, core.quotas().await[0].used_bytes);
    let mut waits = Vec::new();
    for _ in 0..pairs {
        let t = Instant::now();
        core.pause(id).await.unwrap();
        while core.get_download(id).await.unwrap().summary.state != DownloadState::Paused {
            assert!(t.elapsed() < Duration::from_secs(60), "never paused");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        waits.push(t.elapsed().as_millis());
        tokio::time::sleep(Duration::from_secs(1)).await;
        core.resume(id).await.unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let (s3, c3, r3) = (sent(), counted(&core, id).await, core.quotas().await[0].used_bytes);
    println!("pause took hold after {waits:?} ms");
    println!(
        "the quota counted {:.2} MiB in those pairs ({:.2} MiB a pair beyond what was kept)",
        (r3 - r2) as f64 / MIB as f64,
        ((r3 - r2) as f64 - (c3 - c2) as f64) / MIB as f64 / pairs as f64
    );
    println!(
        "{pairs} pause/resume pairs: sent {:.2} MiB, counted {:.2} MiB: {:.2} MiB a pair beyond what was kept",
        (s3 - s2) as f64 / MIB as f64,
        (c3 - c2) as f64 / MIB as f64,
        ((s3 - s2) as f64 - (c3 - c2) as f64) / MIB as f64 / pairs as f64
    );
    let s = core.get_download(id).await.unwrap().summary;
    assert!(!matches!(s.state, DownloadState::Failed | DownloadState::Cancelled), "{:?}", s.error);
    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

async fn counted(core: &VoltGetCore, id: voltget_app_api::DownloadId) -> u64 {
    core.get_download(id).await.unwrap().summary.downloaded_bytes
}
