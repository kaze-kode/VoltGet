// SPDX-License-Identifier: AGPL-3.0-only
//! How a download's connections resolve its origin (ENG-023, ENG-050).
//!
//! * The system resolver's answer is kept for its TTL: a download that opens
//!   several connections asks once per origin, not once per connection.
//! * While the system resolver fails, a link asks its own adapter's DNS
//!   servers, over a socket bound to the adapter, and the download goes on;
//!   with no servers of its own it fails as before.
//!
//! Names under `voltget.test` never reach a real resolver: the system's
//! answers and outages, and each adapter's servers, are the test's
//! (`test-dns-faults`). The adapter's server is a small DNS responder here.
#![cfg(feature = "test-dns-faults")]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::client::test_dns;
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, DownloadSummary, SessionConfig};
use voltget_core::Error;
use voltget_testserver::{Behaviour, TestOrigin};

fn link(if_index: u32) -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: format!("Link{if_index}"),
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

fn out(tag: &str) -> Out {
    Out(std::env::temp_dir().join(format!("voltget-dns-{tag}-{}.bin", std::process::id())))
}

/// `origin`'s file under the name `host`.
fn named(origin: &TestOrigin, host: &str) -> String {
    origin.file_url().replace("127.0.0.1", host)
}

async fn download(url: String, out: &Out, if_index: u32) -> voltget_core::Result<DownloadSummary> {
    let req = DownloadRequest::new(url, &out.0).unwrap();
    let cfg = SessionConfig { telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
    DownloadSession::prepare(req, cfg, link(if_index)).await?.run(|_| {}).await
}

/// A DNS server on this machine that answers every A question with `addr`
/// and every other question with no records. Counts the questions.
async fn responder(addr: Ipv4Addr) -> (SocketAddr, Arc<AtomicU64>) {
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let at = sock.local_addr().unwrap();
    let asked = Arc::new(AtomicU64::new(0));
    let n = asked.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((len, from)) = sock.recv_from(&mut buf).await {
            n.fetch_add(1, Ordering::Relaxed);
            let q = &buf[..len];
            if len < 17 {
                continue;
            }
            let qtype = u16::from_be_bytes([q[len - 4], q[len - 3]]);
            let mut r = Vec::new();
            r.extend_from_slice(&q[..2]);
            r.extend_from_slice(&0x8180u16.to_be_bytes());
            r.extend_from_slice(&1u16.to_be_bytes());
            r.extend_from_slice(&u16::from(qtype == 1).to_be_bytes());
            r.extend_from_slice(&[0, 0, 0, 0]);
            r.extend_from_slice(&q[12..]);
            if qtype == 1 {
                // The question's name by pointer, A, IN, TTL 30, four bytes.
                r.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4]);
                r.extend_from_slice(&addr.octets());
            }
            let _ = sock.send_to(&r, from).await;
        }
    });
    (at, asked)
}

#[tokio::test]
async fn the_system_resolver_is_asked_once_per_origin_within_its_ttl() {
    let host = "cache.voltget.test";
    test_dns::answer_for(host, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)], Duration::from_secs(30));
    // Each connection held to 1 MB/s, so the download opens several.
    let mut b = Behaviour::serving(Behaviour::pseudo_random(12 * 1024 * 1024));
    b.throttle_bps = Some(1_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let o = out("cache");
    let s = download(named(&origin, host), &o, 1050).await.expect("completes");
    assert!(std::fs::read(&o.0).unwrap() == origin.body().as_ref(), "exact file");
    let asked = test_dns::system_asked(host);
    println!("connections opened {}, system resolver asked {asked} time(s)", s.boost.connections_opened);
    assert!(s.boost.connections_opened >= 3, "the download opened {} connections", s.boost.connections_opened);
    assert_eq!(asked, 1, "one lookup for the origin, not one per connection");
}

#[tokio::test]
async fn an_answer_is_not_kept_past_its_ttl_and_one_without_a_ttl_not_at_all() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let short = "short.voltget.test";
    test_dns::answer_for(short, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)], Duration::from_millis(600));
    let o = out("short");
    download(named(&origin, short), &o, 1051).await.expect("completes");
    let first = test_dns::system_asked(short);
    tokio::time::sleep(Duration::from_millis(900)).await;
    let o2 = out("short-2");
    download(named(&origin, short), &o2, 1051).await.expect("completes");
    assert_eq!(test_dns::system_asked(short), first + 1, "asked again once its TTL ran out");

    let zero = "zero.voltget.test";
    test_dns::answer_for(zero, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)], Duration::ZERO);
    let o3 = out("zero");
    download(named(&origin, zero), &o3, 1051).await.expect("completes");
    let after = test_dns::system_asked(zero);
    let o4 = out("zero-2");
    download(named(&origin, zero), &o4, 1051).await.expect("completes");
    assert!(test_dns::system_asked(zero) > after, "a TTL of zero is never kept");
}

#[tokio::test]
async fn while_the_system_resolver_fails_the_adapters_own_servers_answer() {
    let host = "fallback.voltget.test";
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    let (server, asked) = responder(Ipv4Addr::LOCALHOST).await;
    test_dns::fail_for(host, Duration::from_secs(120));
    test_dns::serve_adapter_from(1052, vec![server]);
    let o = out("fallback");
    let s = download(named(&origin, host), &o, 1052).await.expect("the adapter's own DNS resolves it");
    assert!(std::fs::read(&o.0).unwrap() == origin.body().as_ref(), "exact file");
    assert!(asked.load(Ordering::Relaxed) >= 2, "asked for A and AAAA");
    assert_eq!(s.total_bytes, 256 * 1024);
}

#[tokio::test]
async fn without_servers_of_its_own_a_dns_outage_fails_the_download_as_before() {
    let host = "outage.voltget.test";
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1024))).await.unwrap();
    test_dns::fail_for(host, Duration::from_secs(120));
    let o = out("outage");
    let e = download(named(&origin, host), &o, 1053).await.expect_err("nothing can resolve it");
    assert!(matches!(&e, Error::Dns { .. } | Error::EveryLinkFailed { .. }), "{e:?}");
    assert!(!o.0.exists());
}

#[tokio::test]
async fn a_server_that_does_not_answer_is_an_outage() {
    // The server's time runs out and the download fails as before. (An
    // answer from anyone but the server asked, to another id or question,
    // is refused in `net::dns::wire`'s tests.)
    let host = "silent.voltget.test";
    let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server = silent.local_addr().unwrap();
    test_dns::fail_for(host, Duration::from_secs(120));
    test_dns::serve_adapter_from(1054, vec![server]);
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1024))).await.unwrap();
    let o = out("spoof");
    let e = download(named(&origin, host), &o, 1054).await.expect_err("no answer from the server asked");
    assert!(matches!(&e, Error::Dns { .. } | Error::EveryLinkFailed { .. }), "{e:?}");
    drop(silent);
}

#[tokio::test]
async fn what_a_kept_answer_saves() {
    // The machine's own resolver, for a name it answers without the network.
    // Printed, not judged: the time depends on the machine.
    let mut asked = Vec::new();
    let mut kept = Vec::new();
    for _ in 0..50 {
        voltget_core::net::dns::forget("localhost");
        let t = std::time::Instant::now();
        let _ = voltget_core::net::dns::resolve_for_test("localhost", 80).await.unwrap();
        asked.push(t.elapsed());
        let t = std::time::Instant::now();
        let _ = voltget_core::net::dns::resolve_for_test("localhost", 80).await.unwrap();
        kept.push(t.elapsed());
    }
    asked.sort();
    kept.sort();
    println!("system lookup p50 {:?} p95 {:?}; kept answer p50 {:?} p95 {:?} (50 runs)", asked[25], asked[47], kept[25], kept[47]);
}
