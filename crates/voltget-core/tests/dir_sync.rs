// SPDX-License-Identifier: AGPL-3.0-only
//! A download's renames are made durable (ENG-060): the folder is flushed
//! after the resume manifest takes its name and after the finished file
//! takes its own, so a power cut just after "done" cannot bring back the old
//! names. One test in its own binary: the flush count is the process's.
//!
//! What a flush costs is printed. Whether a hard reset keeps the names is
//! the VM campaign's to prove; this proves the flushes are made.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(1060),
        ipv6_if_index: 1060,
        name: "OnlyLink".into(),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })]
}

#[tokio::test]
async fn a_download_flushes_its_folder_after_its_renames() {
    let dir = std::env::temp_dir().join(format!("voltget-dir-sync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // What one flush costs here.
    let mut costs: Vec<Duration> = (0..200)
        .map(|i| {
            std::fs::write(dir.join(format!("t{i}")), b"x").unwrap();
            let t = Instant::now();
            voltget_core::disk::sync_dir(&dir);
            t.elapsed()
        })
        .collect();
    costs.sort();
    println!("folder flush: p50 {:?}, p95 {:?}, max {:?} (200 runs)", costs[100], costs[190], costs[199]);

    let mut b = Behaviour::serving(Behaviour::pseudo_random(8 * 1024 * 1024));
    // Long enough for a periodic checkpoint as well.
    b.throttle_bps = Some(3_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let dest: PathBuf = dir.join("file.bin");
    let before = voltget_core::disk::dir_syncs();
    let req = DownloadRequest::new(origin.file_url(), &dest).unwrap();
    let cfg = SessionConfig { telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(500), ..SessionConfig::default() };
    let s = DownloadSession::prepare(req, cfg, link()).await.unwrap().run(|_| {}).await.unwrap();
    let flushes = voltget_core::disk::dir_syncs() - before;
    println!("flushes during the download: {flushes}, durable checkpoints {}", s.checkpoints.durable);
    assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref(), "exact file");
    // One for each manifest that took its name, one for the publish.
    assert!(flushes >= 2, "{flushes} flushes");
    assert!(flushes > s.checkpoints.durable, "the publish is flushed besides the checkpoints");
    let _ = std::fs::remove_dir_all(&dir);
}
