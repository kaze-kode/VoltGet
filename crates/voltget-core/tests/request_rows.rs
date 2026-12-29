// SPDX-License-Identifier: AGPL-3.0-only
//! RC2 issue 10: the per-request (lease) rows a window asks for while it
//! shows them (`SessionHandle::set_request_rows`).
//!
//! A real segmented download from a local origin whose bandwidth is shared
//! (so it runs a few seconds however many connections Volt Boost opens):
//! no snapshot carries rows before they are asked for or once they are not;
//! while asked for, each segment is a row (at most 256), on the download's
//! network, inside the file, with the protocol once a response came, and
//! nothing in them names the origin. The file is byte-exact. About 6 s.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::telemetry::{ProgressSnapshot, MAX_REQUEST_ROWS};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;

fn link() -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(901),
        ipv6_if_index: 901,
        name: "LinkA".to_string(),
        description: "synthetic test adapter on 127.0.0.1".to_string(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_rows_appear_only_while_asked_and_name_no_origin() {
    let size = 24 * MIB;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.origin_capacity_bps = Some(4 * MIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let url = origin.file_url();

    let out = TempFile(std::env::temp_dir().join(format!("voltget-rows-{}.bin", std::process::id())));
    let mut cfg = SessionConfig { boost: BoostMode::Auto, telemetry_interval: Duration::from_millis(100), ..SessionConfig::default() };
    cfg.permits = ConnectionPermits::new(cfg.limits);
    let session = DownloadSession::prepare(DownloadRequest::new(url.clone(), &out.0).unwrap(), cfg, vec![link()]).await.unwrap();
    let handle = session.handle();
    assert!(!handle.request_rows(), "off by default");

    // 0: never asked; 1: asked (set just before the flag); 2: no longer
    // asked (set three ticks after the flag is cleared).
    let phase = Arc::new(AtomicU8::new(0));
    let seen: Arc<Mutex<Vec<(u8, ProgressSnapshot)>>> = Arc::default();
    let (sink, at) = (seen.clone(), phase.clone());
    let run = session.run(move |snap| sink.lock().unwrap().push((at.load(Ordering::SeqCst), snap)));
    let poke = async {
        tokio::time::sleep(Duration::from_millis(800)).await;
        phase.store(1, Ordering::SeqCst);
        handle.set_request_rows(true);
        tokio::time::sleep(Duration::from_millis(2000)).await;
        handle.set_request_rows(false);
        tokio::time::sleep(Duration::from_millis(300)).await;
        phase.store(2, Ordering::SeqCst);
    };
    let (result, ()) = tokio::join!(run, poke);
    result.expect("the download completes");
    assert!(std::fs::read(&out.0).unwrap() == origin.body().as_ref(), "byte-exact");

    let seen = std::mem::take(&mut *seen.lock().unwrap());
    let count = |p: u8| seen.iter().filter(|(x, _)| *x == p).count();
    println!("snapshots: {} before, {} asked, {} after", count(0), count(1), count(2));
    assert!(count(0) > 0 && count(2) > 0, "the download ran before and after the rows were asked for");
    for (p, s) in &seen {
        if *p != 1 {
            assert!(s.requests.is_empty(), "phase {p}: rows nobody asked for: {}", s.requests.len());
        }
    }
    let asked: Vec<&ProgressSnapshot> = seen.iter().filter(|(p, s)| *p == 1 && !s.requests.is_empty()).map(|(_, s)| s).collect();
    assert!(!asked.is_empty(), "rows while asked for");
    for s in &asked {
        assert!(s.requests.len() <= MAX_REQUEST_ROWS);
        assert_eq!(s.requests.len(), s.boost.active_segments.min(MAX_REQUEST_ROWS), "one row a segment");
        for r in &s.requests {
            assert_eq!(r.interface_id, 901);
            assert!(r.range_start < r.range_end && r.range_end <= size, "{r:?}");
            assert!(r.received_bytes <= r.range_end - r.range_start, "{r:?}");
        }
        let json = serde_json::to_string(&s.requests).unwrap();
        let path = url.split("://").nth(1).and_then(|x| x.split_once('/')).map(|(_, p)| p).unwrap_or_default();
        assert!(!json.contains("127.0.0.1") && !json.contains("localhost") && (path.is_empty() || !json.contains(path)) && !json.contains("://"), "{json}");
    }
    assert!(asked.iter().flat_map(|s| &s.requests).any(|r| r.http == Some("http/1.1")), "the protocol of a response that came while asked for");
}
