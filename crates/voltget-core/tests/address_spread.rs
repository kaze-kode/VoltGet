// SPDX-License-Identifier: AGPL-3.0-only
//! Address spreading end to end (c20 engine on c19, branch int/c19-c20-slint).
//!
//! One host answered by three loopback addresses on one port, each its own
//! origin (`test_dns`, names under `voltget.test`), as a server farm behind
//! one name:
//!
//! * The same file under the same strong `ETag`, or the same `Last-Modified`
//!   alone, on every address: the download's connections spread over them,
//!   and the file is exact.
//! * Another file under another `ETag` on the addresses but the probe's (a
//!   farm whose machines disagree): no part of it is taken, the host is
//!   pinned to the probe's address, and the file is exactly the probe's.
//! * A weak `ETag` and no `Last-Modified`: nothing holds the file's identity
//!   across addresses, so nothing spreads (c19's single address).
//!
//! Round 78 measured spreading on its own fixture (`h2_fixture` v9b, on
//! `perf/c20-spread-ctl`); these are the integration's correctness checks.
#![cfg(feature = "test-dns-faults")]

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::client::test_dns;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: usize = 1024 * 1024;

fn adapter(id: u32) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: 1,
        name: format!("Link{id}"),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: Vec::new(),
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

struct Out(PathBuf);
impl Out {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("voltget-spread-{tag}-{}.bin", std::process::id()));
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

/// Six connections, streams (the straggler rule's thief-rate half only
/// applies in stream mode), so there are connections to spread.
fn six() -> SessionConfig {
    SessionConfig {
        continuous_streams: true,
        pin_connections: Some(6),
        telemetry_interval: Duration::from_millis(50),
        checkpoint_interval: Duration::from_millis(100),
        ..SessionConfig::default()
    }
}

/// Three origins on 127.0.0.1-3, one port, `host` answered with all three
/// in that order. The first is the one the probe reaches.
async fn farm(host: &str, first: Behaviour, rest: impl Fn() -> Behaviour) -> (Vec<TestOrigin>, String) {
    let a = TestOrigin::start_on("127.0.0.1:0".parse().unwrap(), first).await.unwrap();
    let port = a.addr().port();
    let mut origins = vec![a];
    for n in 2..=3u8 {
        origins.push(TestOrigin::start_on(SocketAddr::from(([127, 0, 0, n], port)), rest()).await.unwrap());
    }
    let ips: Vec<IpAddr> = origins.iter().map(|o| o.addr().ip()).collect();
    test_dns::answer_for(host, ips, Duration::from_secs(120));
    (origins, format!("http://{host}:{port}/file"))
}

/// The origins that served any byte range of the file (not the 1-byte probe).
fn served(origins: &[TestOrigin]) -> BTreeSet<IpAddr> {
    origins
        .iter()
        .filter(|o| o.stats().spans().iter().any(|s| s.end.saturating_sub(s.start) > 1))
        .map(|o| o.addr().ip())
        .collect()
}

async fn download(url: String, out: &Out, iface: u32) -> voltget_core::Result<PathBuf> {
    let req = DownloadRequest::new(url, &out.0).unwrap();
    let summary = DownloadSession::prepare(req, six(), vec![adapter(iface)]).await?.run(|_| {}).await?;
    Ok(summary.destination)
}

fn throttled(body: Bytes) -> Behaviour {
    let mut b = Behaviour::serving(body);
    b.throttle_bps = Some(2_000_000);
    b
}

#[tokio::test]
async fn a_file_held_by_its_strong_etag_spreads_over_the_hosts_addresses_and_stays_exact() {
    let body = Behaviour::pseudo_random(16 * MIB);
    let (origins, url) = farm("etag.spread.voltget.test", throttled(body.clone()), || throttled(body.clone())).await;
    let out = Out::new("etag");
    let file = download(url, &out, 9801).await.expect("the download");
    assert!(std::fs::read(&file).unwrap() == body.as_ref(), "not the origin's bytes");
    let s = served(&origins);
    assert!(s.len() >= 2, "the connections stayed on one address: {s:?}");
}

#[tokio::test]
async fn a_file_held_by_its_last_modified_alone_spreads_and_stays_exact() {
    let body = Behaviour::pseudo_random(16 * MIB);
    let lm_only = || {
        let mut b = throttled(body.clone());
        b.etag = None;
        b
    };
    let (origins, url) = farm("lm.spread.voltget.test", lm_only(), lm_only).await;
    let out = Out::new("lm");
    let file = download(url, &out, 9802).await.expect("the download");
    assert!(std::fs::read(&file).unwrap() == body.as_ref(), "not the origin's bytes");
    let s = served(&origins);
    assert!(s.len() >= 2, "the connections stayed on one address: {s:?}");
}

#[tokio::test]
async fn a_farm_whose_other_machines_name_another_file_is_never_mixed_in() {
    let body = Behaviour::pseudo_random(16 * MIB);
    let other = Bytes::from(body.iter().map(|b| b ^ 0x5a).collect::<Vec<u8>>());
    let elsewhere = || {
        let mut b = throttled(other.clone());
        b.etag = Some("\"v2-other-machine\"".into());
        b
    };
    let (origins, url) = farm("farm.spread.voltget.test", throttled(body.clone()), elsewhere).await;
    let out = Out::new("farm");
    let file = download(url, &out, 9803).await.expect("the probe's address alone can carry the file");
    assert!(std::fs::read(&file).unwrap() == body.as_ref(), "bytes from another machine's file were taken");
    // The other machines were asked (the spread reached them) and turned
    // away; only the probe's address delivered parts that were kept.
    let anchor: IpAddr = "127.0.0.1".parse().unwrap();
    assert!(served(&origins).contains(&anchor));
}

#[tokio::test]
async fn a_weak_etag_without_last_modified_never_spreads() {
    let body = Behaviour::pseudo_random(16 * MIB);
    let weak = || {
        let mut b = throttled(body.clone());
        b.etag = Some("W/\"v1\"".into());
        b.last_modified = None;
        b
    };
    let (origins, url) = farm("weak.spread.voltget.test", weak(), weak).await;
    let out = Out::new("weak");
    let file = download(url, &out, 9804).await.expect("the download");
    assert!(std::fs::read(&file).unwrap() == body.as_ref(), "not the origin's bytes");
    let s = served(&origins);
    assert_eq!(s.len(), 1, "nothing holds the file's identity across addresses, yet it spread: {s:?}");
}
