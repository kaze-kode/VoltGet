// SPDX-License-Identifier: AGPL-3.0-only
//! The MediaFire resolver, through the real engine, against an origin shaped
//! like MediaFire (`voltget_testserver::BoundLinks`): a file page at
//! `/file/<key>` whose download button carries a link issued to the asking
//! address, and direct links refused to every other address with a redirect
//! to a repair page. What a real one did, measured: Ethernet's link, 206; the
//! same link over Wi-Fi, 302 to `download_repair.php`; the page fetched over
//! Wi-Fi, a link of Wi-Fi's own, serving it the same bytes.
//!
//! Only the provider's part is MediaFire's (finding the page, reading its
//! button). Everything else is the engine's, and is tested there without
//! naming any provider (`voltget-core/tests/source_refresh.rs`).

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use voltget_app_api::resolvers::MediaFireResolver;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, BoundLinks, TestOrigin};

const MIB: u64 = 1024 * 1024;
const A: &str = "127.0.0.1";
const B: &str = "127.0.0.2";
const KEY: &str = "q9mediafirekey";

fn iface(if_index: u32, name: &str, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: name.to_string(),
        description: "synthetic test adapter".to_string(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec![ip.parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn quick() -> SessionConfig {
    let mut c = SessionConfig {
        boost: BoostMode::Auto,
        telemetry_interval: Duration::from_millis(100),
        checkpoint_interval: Duration::from_millis(200),
        link_rejoin_after: Duration::from_secs(600),
        ..SessionConfig::default()
    };
    c.controller.observation_window = Duration::from_millis(900);
    c.controller.settle = Duration::from_millis(300);
    c.chunk_policy.min_chunk = 256 * 1024;
    c.chunk_policy.max_chunk = 8 * MIB;
    c.chunk_policy.target_chunk_duration = Duration::from_millis(500);
    c.permits = ConnectionPermits::new(c.limits);
    c
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

async fn mediafire_shaped(size: u64) -> Arc<TestOrigin> {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(size as usize));
    b.link_capacity_by_source = vec![(ip(A), 3 * MIB), (ip(B), 3 * MIB)];
    // MediaFire sends no validator.
    b.etag = None;
    b.last_modified = None;
    b.bound_links = Some(BoundLinks::new(KEY));
    Arc::new(TestOrigin::start(b).await.unwrap())
}

/// As the browser hands it over: the direct link issued to A, with the
/// resolver `resolvers::select` would choose for it.
fn saved(o: &TestOrigin, out: &TempFile) -> DownloadRequest {
    let link = o.behaviour_snapshot().bound_links.unwrap().link_for(&format!("http://{}", o.addr()), ip(A));
    let mut req = DownloadRequest::new(link, &out.0).unwrap();
    req.resolver = Some(Arc::new(MediaFireResolver::for_test(&o.url(&format!("/file/{KEY}")), KEY)));
    req
}

/// Wi-Fi, turned away with Ethernet's link, reads the file's page through
/// Wi-Fi, takes the download button's link, and joins once it is proven to
/// serve the same bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wifi_turned_away_reads_the_page_for_its_own_link_and_joins() {
    if std::net::TcpListener::bind("127.0.0.2:0").is_err() {
        return;
    }
    let o = mediafire_shaped(32 * MIB).await;
    let out = TempFile(std::env::temp_dir().join(format!("voltget-mf-join-{}.bin", std::process::id())));
    let links = vec![iface(2101, "Ethernet", A), iface(2102, "Wi-Fi", B)];
    let session = DownloadSession::prepare(saved(&o, &out), quick(), links).await.unwrap();
    let summary = session.run(|_| {}).await.unwrap();

    assert_eq!(std::fs::read(&out.0).unwrap(), o.body().as_ref());
    let wifi = summary.per_interface_bytes.get(&InterfaceId::new(2102)).copied().unwrap_or(0);
    assert!(wifi > 2 * MIB, "Wi-Fi carried its share: {:?}", summary.per_interface_bytes);
    assert_eq!(o.stats().pages_for(ip(B)), 1, "the page was read once, through Wi-Fi");
    assert_eq!(o.stats().pages_for(ip(A)), 0, "Ethernet's link never needed refreshing");
}

/// The case that started it: paused, and by the time Resume is pressed the
/// saved link has expired. A fresh one from the page, the bytes on disk
/// proven to be the file's, and only the rest fetched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resume_whose_saved_link_expired_gets_a_fresh_one_and_keeps_its_bytes() {
    let o = mediafire_shaped(24 * MIB).await;
    let out = TempFile(std::env::temp_dir().join(format!("voltget-mf-resume-{}.bin", std::process::id())));
    let req = saved(&o, &out);
    {
        let session = DownloadSession::prepare(req.clone(), quick(), vec![iface(2201, "Ethernet", A)]).await.unwrap();
        let done = Arc::new(AtomicU64::new(0));
        let seen = done.clone();
        let run = tokio::spawn(async move { session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)).await });
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while done.load(Ordering::Relaxed) < 8 * MIB {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        run.abort();
        let _ = run.await;
    }
    o.set(|b| b.bound_links.as_mut().unwrap().expire(ip(A)));

    let before = o.stats().body_bytes_sent.load(Ordering::Relaxed);
    let session = DownloadSession::prepare(req, quick(), vec![iface(2201, "Ethernet", A)]).await.unwrap();
    let restored = session.restored_bytes();
    assert!(restored >= 6 * MIB, "kept what it had: {restored}");
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), o.body().as_ref());
    let sent = o.stats().body_bytes_sent.load(Ordering::Relaxed) - before;
    assert!(sent < 24 * MIB - restored + 3 * MIB, "only the rest: {sent} sent, {restored} kept");
    assert_eq!(o.stats().pages_for(ip(A)), 1, "one page read for the fresh link");
}
