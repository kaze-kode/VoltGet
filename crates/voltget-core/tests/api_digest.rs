// SPDX-License-Identifier: AGPL-3.0-only
//! A Digest login answers the request it is sent with (ENG-042): a POST is
//! answered for POST (RFC 7616 A2 covers the method), and an API call answers
//! the server's challenge once, as a download's requests do. The test origin
//! checks every answer against the method it received.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::Method;
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::auth::Login;
use voltget_core::net::context::{LocalDestinations, RequestContext};
use voltget_core::net::fetch::FetchLimits;
use voltget_core::net::InterfaceClient;
use voltget_testserver::login::{LoginScheme, TestLogin};
use voltget_testserver::{Behaviour, TestOrigin};

fn client() -> InterfaceClient {
    let link = Arc::new(NetInterface {
        id: InterfaceId::new(1003),
        ipv6_if_index: 1003,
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
    });
    InterfaceClient::new(link, voltget_core::net::tls::client_config().unwrap(), Default::default(), Arc::new(AtomicU64::new(0)))
}

#[tokio::test]
async fn a_digest_login_answers_a_post_for_a_post() {
    for scheme in [LoginScheme::DigestMd5, LoginScheme::DigestSha256] {
        let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
        b.require_login = Some(TestLogin::new("alice", "s3cret", scheme));
        let o = TestOrigin::start(b).await.unwrap();
        let url = o.url("/upload");
        let mut ctx = RequestContext::for_url(&url).unwrap();
        ctx.login = Some(Login { username: "alice".into(), password: "s3cret".into() });
        ctx.local_destinations = LocalDestinations::Allow;
        let limits = FetchLimits { max_bytes: 1 << 20, idle: Duration::from_secs(10) };
        let c = client();
        for method in [Method::POST, Method::PUT, Method::GET] {
            let body = if method == Method::GET { Bytes::new() } else { Bytes::from_static(b"hello") };
            let r = voltget_core::net::api::call(&c, &ctx, method.clone(), &url.parse().unwrap(), &[], body, limits).await.unwrap();
            assert!(r.status < 300, "{scheme:?} {method}: HTTP {}", r.status);
        }
    }
}
