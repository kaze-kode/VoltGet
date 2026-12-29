// SPDX-License-Identifier: AGPL-3.0-only
//! A DNS outage on a download over two links (ENG-023): the system resolver
//! fails for the origin's name; one link has DNS servers of its own, the
//! other none. The link whose own servers answer carries the download, the
//! file is exact, and the log says, for that adapter, that its own servers
//! answered.
//!
//! Needs the loopback alias 127.0.0.2 for the second link; without it the
//! test fails and says so (nothing could be measured).
#![cfg(feature = "test-dns-faults")]

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tracing_subscriber::prelude::*;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::client::test_dns;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

/// One log event: its message and its other fields.
type Event = (String, Vec<(String, String)>);

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<Event>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct V<'a>(&'a mut String, &'a mut Vec<(String, String)>);
        impl tracing::field::Visit for V<'_> {
            fn record_debug(&mut self, f: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if f.name() == "message" {
                    *self.0 = format!("{value:?}");
                } else {
                    self.1.push((f.name().to_string(), format!("{value:?}").trim_matches('"').to_string()));
                }
            }
        }
        let (mut m, mut f) = (String::new(), Vec::new());
        event.record(&mut V(&mut m, &mut f));
        self.0.lock().unwrap().push((m, f));
    }
}

fn log() -> &'static Capture {
    static LOG: OnceLock<Capture> = OnceLock::new();
    LOG.get_or_init(|| {
        let c = Capture::default();
        let only = tracing_subscriber::filter::Targets::new().with_target("voltget_core::net", tracing::Level::DEBUG);
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(c.clone().with_filter(only))).unwrap();
        c
    })
}

fn link(if_index: u32, ip: &str) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(if_index),
        ipv6_if_index: if_index,
        name: format!("Link{if_index}"),
        description: "synthetic test adapter".into(),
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

struct Out(PathBuf);
impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// A DNS server that answers every A question with `addr` (and every other
/// question with no records).
async fn responder(addr: Ipv4Addr) -> SocketAddr {
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let at = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((len, from)) = sock.recv_from(&mut buf).await {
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
                r.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4]);
                r.extend_from_slice(&addr.octets());
            }
            let _ = sock.send_to(&r, from).await;
        }
    });
    at
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_link_whose_own_dns_answers_carries_the_download_and_says_so() {
    assert!(std::net::TcpListener::bind("127.0.0.2:0").is_ok(), "needs the loopback alias 127.0.0.2 for the second link");
    log();
    let host = "twolinks.voltget.test";
    let mut b = Behaviour::serving(Behaviour::pseudo_random(2 * 1024 * 1024));
    b.throttle_bps = Some(8_000_000);
    let origin = TestOrigin::start_on("0.0.0.0:0".parse().unwrap(), b).await.unwrap();
    let port = origin.addr().port();
    test_dns::fail_for(host, Duration::from_secs(120));
    // Link 1062 (127.0.0.2) has a server of its own; link 1061 has none.
    test_dns::serve_adapter_from(1062, vec![responder(Ipv4Addr::LOCALHOST).await]);
    let out = Out(std::env::temp_dir().join(format!("voltget-dns2-{}.bin", std::process::id())));
    let req = DownloadRequest::new(format!("http://{host}:{port}/file"), &out.0).unwrap();
    let cfg = SessionConfig { telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
    let summary = DownloadSession::prepare(req, cfg, vec![link(1061, "127.0.0.1"), link(1062, "127.0.0.2")])
        .await
        .expect("prepared through the link whose own DNS answers")
        .run(|_| {})
        .await
        .expect("downloaded");
    assert!(std::fs::read(&summary.destination).unwrap() == origin.body().as_ref(), "exact file");
    let by_link: Vec<(u32, u64)> = summary.per_interface_bytes.iter().map(|(id, b)| (id.if_index, *b)).collect();
    println!("bytes per link: {by_link:?}");
    assert!(by_link.iter().any(|(i, b)| *i == 1062 && *b > 0), "the link with its own DNS carried bytes: {by_link:?}");
    let said: Vec<_> = log()
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, f)| m.contains("the adapter's own DNS servers answered") && f.iter().any(|(k, v)| k == "host" && v == host))
        .cloned()
        .collect();
    assert!(said.iter().any(|(_, f)| f.iter().any(|(k, v)| k == "adapter" && v == "Link1062")), "no per-adapter line: {said:?}");
}
