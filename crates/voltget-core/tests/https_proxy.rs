// SPDX-License-Identifier: AGPL-3.0-only
//! An HTTPS proxy (ENG-053): the proxy is reached over TLS, its certificate
//! checked as an origin's is, and `CONNECT` and the sign-in travel
//! encrypted; an HTTPS origin's own TLS runs inside the tunnel.
#![cfg(feature = "test-trust-roots")]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::LocalDestinations;
use voltget_core::net::proxy::{Proxy, ProxyKind};
use voltget_core::net::{ClientConfigOpts, InterfaceClient};
use voltget_core::Error;
use voltget_testserver::pki::{Leaf, TestPki};
use voltget_testserver::{Behaviour, TestOrigin, TestProxy};

fn link() -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(1001),
        ipv6_if_index: 1001,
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
    })
}

fn through(proxy: Proxy) -> InterfaceClient {
    let tls = voltget_core::net::tls::client_config().unwrap();
    let opts = ClientConfigOpts { proxy: Some(Arc::new(proxy)), ..Default::default() };
    InterfaceClient::new(link(), tls, opts, Arc::new(AtomicU64::new(0)))
}

async fn get(c: &InterfaceClient, url: &str) -> voltget_core::Result<Vec<u8>> {
    use http_body_util::BodyExt;
    let mut req = http::Request::get(url).body(http_body_util::Full::new(bytes::Bytes::new())).unwrap();
    req.extensions_mut().insert(LocalDestinations::Allow);
    let r = c.send(req).await?;
    Ok(r.response.into_body().collect().await.map_err(|e| Error::Http(e.to_string()))?.to_bytes().to_vec())
}

fn trusted() -> TestPki {
    let pki = TestPki::new().unwrap();
    voltget_core::net::tls::test_roots::add_der(pki.root_der.clone());
    pki
}

fn https_proxy(p: &TestProxy) -> Proxy {
    Proxy::new(ProxyKind::Https, "127.0.0.1", p.port())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_and_https_origins_go_through_an_https_proxy() {
    let pki = trusted();
    let cert = pki.issue(&Leaf { names: vec!["127.0.0.1".into()], ..Leaf::default() }).unwrap();
    let proxy = TestProxy::start_https(&cert, Some(("alice", "s3cret"))).await.unwrap();

    let plain = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let got = get(&through(https_proxy(&proxy).with_credentials("alice", "s3cret")), &plain.file_url()).await.unwrap();
    assert!(got == plain.body().as_ref());

    // TLS inside TLS: the origin's certificate checked through the tunnel.
    let origin_cert = pki.issue(&Leaf { names: vec!["localhost".into()], ..Leaf::default() }).unwrap();
    let secure = TestOrigin::start_tls_with(Behaviour::serving(Behaviour::pseudo_random(64 * 1024)), &origin_cert).await.unwrap();
    let url = format!("https://localhost:{}/file", secure.addr().port());
    let got = get(&through(https_proxy(&proxy).with_credentials("alice", "s3cret")), &url).await.unwrap();
    assert!(got == secure.body().as_ref());
    assert!(proxy.stats.tunnels.load(Ordering::Relaxed) >= 2);
    // SEC-15: asked at most once per tunnel (no password before it asks).
    assert!(proxy.stats.auth_failures.load(Ordering::Relaxed) <= proxy.stats.tunnels.load(Ordering::Relaxed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_https_proxy_whose_certificate_is_refused_is_never_sent_anything() {
    let plain = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1024))).await.unwrap();
    // An authority nobody trusts, and a trusted one's certificate for
    // another name.
    let stranger = TestPki::new().unwrap();
    let pki = trusted();
    for (tag, cert, why) in [
        ("untrusted", stranger.issue(&Leaf { names: vec!["127.0.0.1".into()], ..Leaf::default() }).unwrap(), "not issued by an authority"),
        ("other name", pki.issue(&Leaf { names: vec!["proxy.other.example".into()], ..Leaf::default() }).unwrap(), "another name"),
    ] {
        let proxy = TestProxy::start_https(&cert, Some(("alice", "s3cret"))).await.unwrap();
        match get(&through(https_proxy(&proxy).with_credentials("alice", "s3cret")), &plain.file_url()).await {
            Err(e @ Error::Certificate(_)) => assert!(e.to_string().contains(why), "{tag}: {e}"),
            other => panic!("{tag}: {other:?}"),
        }
        assert!(proxy.stats.targets.lock().unwrap().is_empty(), "{tag}: CONNECT (and the password) went to a proxy whose certificate was refused");
        assert_eq!(proxy.stats.tunnels.load(Ordering::Relaxed), 0, "{tag}");
    }
}
