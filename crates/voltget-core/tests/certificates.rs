// SPDX-License-Identifier: AGPL-3.0-only
//! Certificate checks (ENG-051): webpki and Windows together. A refused
//! certificate fails at once with its reason and is never retried; Windows
//! finds a missing intermediate (AIA) and checks revocation; revocation it
//! cannot establish in time never stalls the handshake.
//!
//! Each test has a certificate authority of its own (`voltget_testserver::pki`),
//! trusted for this process only, and a plain HTTP origin serving its CRL and
//! intermediate, which Windows fetches itself.
#![cfg(feature = "test-trust-roots")]

use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::LocalDestinations;
use voltget_core::net::InterfaceClient;
use voltget_core::Error;
use voltget_testserver::pki::{Leaf, TestPki};
use voltget_testserver::{Behaviour, Route, TestOrigin};

fn link() -> Arc<NetInterface> {
    link_with(997)
}

/// A loopback adapter of its own id: what an origin said about HTTP/3 is
/// remembered per adapter.
fn link_with(id: u32) -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(id),
        ipv6_if_index: id,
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

/// A client built after `pki`'s root is trusted.
fn client() -> InterfaceClient {
    let tls = voltget_core::net::tls::client_config().unwrap();
    InterfaceClient::new(link(), tls, Default::default(), Arc::new(AtomicU64::new(0)))
}

/// A CA trusted from now on, and the plain origin that serves its CRL
/// (revoking `revoked`) and its intermediate.
async fn authority(revoked: &[u64]) -> (TestPki, TestOrigin) {
    let pki = TestPki::new().unwrap();
    voltget_core::net::tls::test_roots::add_der(pki.root_der.clone());
    let mut b = Behaviour::serving(Behaviour::pseudo_random(16));
    b.routes = vec![
        Route::new("/ca.crl", "application/pkix-crl", pki.crl(revoked).unwrap()),
        Route::new("/int.cer", "application/pkix-cert", pki.intermediate_der.clone()),
    ];
    let files = TestOrigin::start(b).await.unwrap();
    (pki, files)
}

async fn get(c: &InterfaceClient, url: &str) -> voltget_core::Result<u16> {
    use http_body_util::BodyExt;
    let mut req = http::Request::get(url).body(http_body_util::Full::new(bytes::Bytes::new())).unwrap();
    req.extensions_mut().insert(LocalDestinations::Allow);
    let r = c.send(req).await?;
    let status = r.response.status().as_u16();
    let _ = r.response.into_body().collect().await;
    Ok(status)
}

async fn serve(pki: &TestPki, leaf: Leaf) -> TestOrigin {
    TestOrigin::start_tls_with(Behaviour::serving(Behaviour::pseudo_random(4096)), &pki.issue(&leaf).unwrap()).await.unwrap()
}

fn url(o: &TestOrigin) -> String {
    format!("https://localhost:{}/file", o.addr().port())
}

fn refused_because(r: voltget_core::Result<u16>, why: &str) {
    match r {
        Err(e @ Error::Certificate(_)) => {
            assert!(e.to_string().contains(why), "{e}");
            assert!(e.is_fatal(), "a refused certificate is never retried");
        }
        other => panic!("expected a certificate refusal ({why}), got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_good_chain_is_accepted() {
    let (pki, files) = authority(&[]).await;
    let o = serve(&pki, Leaf { crl_url: Some(files.url("/ca.crl")), ..Leaf::default() }).await;
    assert_eq!(get(&client(), &url(&o)).await.unwrap(), 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_other_name_and_untrusted_fail_at_once_with_their_reason() {
    let (pki, _files) = authority(&[]).await;
    let expired = serve(&pki, Leaf { expired: true, ..Leaf::default() }).await;
    refused_because(get(&client(), &url(&expired)).await, "expired");
    let other = serve(&pki, Leaf { names: vec!["files.example".into()], ..Leaf::default() }).await;
    refused_because(get(&client(), &url(&other)).await, "another name");
    // A CA nobody trusts.
    let stranger = TestPki::new().unwrap();
    let untrusted = serve(&stranger, Leaf::default()).await;
    refused_because(get(&client(), &url(&untrusted)).await, "not issued by an authority");
}

/// Linux checks no revocation (stated in the release notes): the certificate
/// is judged by its chain, dates and name alone, and one whose chain the
/// server leaves incomplete is refused.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_linux_revocation_is_not_checked_and_an_incomplete_chain_is_refused() {
    let (pki, files) = authority(&[66]).await;
    let revoked = serve(&pki, Leaf { serial: 66, crl_url: Some(files.url("/ca.crl")), ..Leaf::default() }).await;
    assert_eq!(get(&client(), &url(&revoked)).await.unwrap(), 200);
    let bare = serve(&pki, Leaf { send_intermediate: false, issuer_url: Some(files.url("/int.cer")), ..Leaf::default() }).await;
    refused_because(get(&client(), &url(&bare)).await, "not issued by an authority");
}

/// The revocation and AIA answers are Windows' own chain engine's (`net::certs`).
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_certificate_is_refused() {
    let (pki, files) = authority(&[66]).await;
    let o = serve(&pki, Leaf { serial: 66, crl_url: Some(files.url("/ca.crl")), ..Leaf::default() }).await;
    // The first handshake may go ahead before Windows has the CRL (the
    // budget); the answer is kept, and from then on the certificate is
    // refused. Bounded: Windows fetches from this machine.
    let c = client();
    let until = Instant::now() + Duration::from_secs(20);
    let refusal = loop {
        let fresh = client();
        match get(&fresh, &url(&o)).await {
            Err(e @ Error::Certificate(_)) => break e,
            Ok(_) => {}
            Err(other) => panic!("{other:?}"),
        }
        assert!(Instant::now() < until, "a revoked certificate was never refused");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(refusal.to_string().contains("revoked"), "{refusal}");
    refused_because(get(&c, &url(&o)).await, "revoked");
}

/// The revocation and AIA answers are Windows' own chain engine's (`net::certs`).
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_sends_its_certificate_alone_is_completed_through_aia() {
    let (pki, files) = authority(&[]).await;
    let o = serve(&pki, Leaf { send_intermediate: false, issuer_url: Some(files.url("/int.cer")), ..Leaf::default() }).await;
    // webpki alone cannot build this chain; Windows fetches the intermediate.
    assert_eq!(get(&client(), &url(&o)).await.unwrap(), 200);
    // Without the AIA address there is nothing to fetch: refused. Another
    // authority: Windows keeps an intermediate it has fetched and would
    // complete this one's chain with it.
    let (other, _) = authority(&[]).await;
    let bare = serve(&other, Leaf { send_intermediate: false, ..Leaf::default() }).await;
    refused_because(get(&client(), &url(&bare)).await, "not issued by an authority");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_that_cannot_be_reached_never_stalls_the_handshake() {
    // TEST-NET-1: a CRL address that answers nothing. Windows would wait
    // for it up to 10 s; the handshake waits at most the revocation budget.
    let (pki, _files) = authority(&[]).await;
    let o = serve(&pki, Leaf { crl_url: Some("http://192.0.2.1/x.crl".into()), ..Leaf::default() }).await;
    let (_, late_before) = voltget_core::net::certs::counters();
    let t0 = Instant::now();
    assert_eq!(get(&client(), &url(&o)).await.unwrap(), 200, "unknown revocation is accepted");
    let took = t0.elapsed();
    let (_, late_after) = voltget_core::net::certs::counters();
    eprintln!("first request with an unreachable CRL: {took:?}");
    assert!(took < voltget_core::net::certs::REVOCATION_BUDGET + Duration::from_millis(850), "the handshake stalled: {took:?}");
    assert!(late_after > late_before || !cfg!(windows), "Windows had not answered within the budget, and the handshake went ahead");
}

/// HTTP/3 takes the very same verifier (QUIC is built from this
/// `ClientConfig`): a certificate of this authority is used over QUIC, and a
/// revoked one is refused there as over TCP, with nothing fetched over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http3_checks_certificates_as_tcp_does() {
    use std::sync::atomic::Ordering::Relaxed;
    let (pki, files) = authority(&[77]).await;
    let h3_client = || {
        let tls = voltget_core::net::tls::client_config().unwrap();
        let opts = voltget_core::net::ClientConfigOpts { http3: true, ..Default::default() };
        InterfaceClient::new(link_with(998), tls, opts, Arc::new(AtomicU64::new(0)))
    };
    let body = || Behaviour::serving(Behaviour::pseudo_random(4096));
    let good = TestOrigin::start_tls_h3_with(body(), &pki.issue(&Leaf { serial: 76, crl_url: Some(files.url("/ca.crl")), ..Leaf::default() }).unwrap()).await.unwrap();
    let c = h3_client();
    for _ in 0..4 {
        assert_eq!(get(&c, &url(&good)).await.unwrap(), 200);
    }
    assert!(good.stats().h3_requests.load(Relaxed) > 0, "the good certificate was used over HTTP/3");
    if !cfg!(windows) {
        return; // no revocation to check (see the top of this file's revocation tests)
    }

    let revoked = TestOrigin::start_tls_h3_with(body(), &pki.issue(&Leaf { serial: 77, crl_url: Some(files.url("/ca.crl")), ..Leaf::default() }).unwrap()).await.unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        match get(&h3_client(), &url(&revoked)).await {
            Err(e @ Error::Certificate(_)) => {
                assert!(e.to_string().contains("revoked"), "{e}");
                break;
            }
            Ok(_) => assert!(Instant::now() < until, "a revoked certificate was never refused"),
            Err(other) => panic!("{other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Once refused, refused on every path: no request reaches the origin
    // over HTTP/3 or TCP again.
    let (h3_then, all_then) = (revoked.stats().h3_requests.load(Relaxed), revoked.stats().total_requests.load(Relaxed));
    for _ in 0..3 {
        refused_because(get(&h3_client(), &url(&revoked)).await, "revoked");
    }
    assert_eq!(revoked.stats().h3_requests.load(Relaxed), h3_then, "a request over HTTP/3 after the refusal");
    assert_eq!(revoked.stats().total_requests.load(Relaxed), all_then, "a request after the refusal");
}
