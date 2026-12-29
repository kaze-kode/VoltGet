// SPDX-License-Identifier: AGPL-3.0-only
//! Does one process's handle count grow with every download (c16, report 72)?
//! The native GUI went from 412 to 781 idle handles over the 14 downloads of
//! sitting n70a (and 406 to 694 over a 3-download smoke). This runs
//! downloads one after another in one process, against one local origin, and
//! prints the process's handle count once each has finished and the process
//! has been idle a moment: a count that climbs by about the same step every
//! download is a leak in the engine; one that levels off is a cache.
//! A diagnostic, ignored by the suite: `cargo test -p voltget-core --test
//! handle_soak -- --ignored --nocapture`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(1004),
        ipv6_if_index: 1004,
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

struct Out(PathBuf);

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(windows)]
fn handles() -> u32 {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut n = 0u32;
    // SAFETY: the pseudo-handle of the current process and a valid out pointer.
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) };
    n
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn handles_after_sequential_downloads() {
    const DOWNLOADS: usize = 20;
    let body = Behaviour::pseudo_random(16 << 20);
    let mut b = Behaviour::serving(body.clone());
    b.throttle_bps = Some(64_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let base = handles();
    println!("handles before any download: {base}");
    let mut after = Vec::with_capacity(DOWNLOADS);
    for i in 0..DOWNLOADS {
        let out = Out(std::env::temp_dir().join(format!("vg-handle-soak-{}-{i}.bin", std::process::id())));
        let session = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), SessionConfig::default(), link())
            .await
            .unwrap();
        session.run(|_| {}).await.unwrap();
        assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "download {i}");
        drop(out);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let n = handles();
        println!("after download {:2}: {n} handles ({:+} since the start)", i + 1, n as i64 - base as i64);
        after.push(n);
    }
    tokio::time::sleep(Duration::from_secs(10)).await;
    let end = handles();
    println!("10 s after the last: {end} handles ({:+} since the start)", end as i64 - base as i64);
    // The step per download over the second half, where caches have filled.
    let half = DOWNLOADS / 2;
    let step = (after[DOWNLOADS - 1] as f64 - after[half - 1] as f64) / (DOWNLOADS - half) as f64;
    println!("growth per download over downloads {}..{DOWNLOADS}: {step:.1} handles", half + 1);
}
