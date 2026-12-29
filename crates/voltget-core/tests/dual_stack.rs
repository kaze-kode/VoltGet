// SPDX-License-Identifier: AGPL-3.0-only
//! IPv6 and dual-stack downloads end to end (ENG-048).
//!
//! * An adapter with only IPv6, to an origin listening only on IPv6: exact,
//!   every connection from its IPv6 address.
//! * A name whose first address cannot be reached over IPv6, then 127.0.0.1:
//!   the download's first byte comes within a second, and the file is exact.
//!   On this machine an unroutable IPv6 address fails at once (no route); a
//!   silent drop (no answer at all) is the race's own unit tests'
//!   (`net::eyeballs`, paused time), since loopback cannot drop a SYN without
//!   changing the machine's firewall.
//!
//! Names under `voltget.test` are the test's own (`test-dns-faults`).
#![cfg(feature = "test-dns-faults")]

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::client::test_dns;
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter(id: u32, v4: &[&str], v6: &[&str]) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: 1,
        name: format!("Link{id}"),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: v4.iter().map(|a| a.parse().unwrap()).collect(),
        ipv6: v6.iter().map(|a| a.parse().unwrap()).collect(),
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

struct Out(PathBuf);
impl Out {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("voltget-dualstack-{tag}-{}.bin", std::process::id()));
        let _ = std::fs::remove_file(&p);
        Self(p)
    }
}
impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn single() -> SessionConfig {
    SessionConfig { boost: BoostMode::SingleConnection, telemetry_interval: Duration::from_millis(20), ..SessionConfig::default() }
}

#[tokio::test]
async fn an_ipv6_only_adapter_downloads_from_an_ipv6_only_origin_exact() {
    let body = Behaviour::pseudo_random(512 * 1024);
    let origin = TestOrigin::start_on("[::1]:0".parse().unwrap(), Behaviour::serving(body.clone())).await.unwrap();
    assert!(origin.file_url().starts_with("http://[::1]:"), "{}", origin.file_url());
    let out = Out::new("v6only");
    let link = adapter(9701, &[], &["::1"]);
    let summary = DownloadSession::prepare(DownloadRequest::new(origin.file_url(), &out.0).unwrap(), single(), vec![link])
        .await
        .unwrap()
        .run(|_| {})
        .await
        .unwrap();
    assert!(std::fs::read(&summary.destination).unwrap() == body.as_ref(), "not the origin's bytes");
    let sources = origin.stats().sources();
    assert_eq!(sources.keys().copied().collect::<Vec<IpAddr>>(), vec!["::1".parse::<IpAddr>().unwrap()], "{sources:?}");
    assert_eq!(summary.boost.connections_opened, 1, "one connection: the probe's, kept for the body");
}

#[tokio::test]
async fn an_unreachable_ipv6_address_first_costs_the_first_byte_under_a_second() {
    let body = Behaviour::pseudo_random(256 * 1024);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let host = "blackhole.voltget.test";
    test_dns::answer_for(host, vec!["2001:db8::dead".parse().unwrap(), "127.0.0.1".parse().unwrap()], Duration::from_secs(60));
    let url = format!("http://{host}:{}/file", origin.addr().port());
    let out = Out::new("blackhole");
    let link = adapter(9702, &["127.0.0.1"], &["::1"]);
    let began = Instant::now();
    let first = Arc::new(AtomicU64::new(0));
    let seen = first.clone();
    let summary = DownloadSession::prepare(DownloadRequest::new(url, &out.0).unwrap(), single(), vec![link])
        .await
        .unwrap()
        .run(move |p| {
            if p.committed_bytes > 0 {
                let _ = seen.compare_exchange(0, began.elapsed().as_millis() as u64 + 1, Ordering::Relaxed, Ordering::Relaxed);
            }
        })
        .await
        .unwrap();
    assert!(std::fs::read(&summary.destination).unwrap() == body.as_ref(), "not the origin's bytes");
    let first_ms = first.load(Ordering::Relaxed);
    let first_ms = if first_ms == 0 { began.elapsed().as_millis() as u64 } else { first_ms - 1 };
    println!("first byte after {first_ms} ms; asked the resolver {} times", test_dns::system_asked(host));
    assert!(first_ms < 1000, "the first byte came after {first_ms} ms");
    assert_eq!(origin.stats().sources().keys().copied().collect::<Vec<IpAddr>>(), vec!["127.0.0.1".parse::<IpAddr>().unwrap()]);
}
