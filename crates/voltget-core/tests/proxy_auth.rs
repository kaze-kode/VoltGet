// SPDX-License-Identifier: AGPL-3.0-only
//! Proxy sign-in beyond Basic (ENG-052): Digest, NTLM and Negotiate over
//! `CONNECT`, the user's Windows sign-in only for a proxy they allowed it
//! for, and proxies that challenge in ways nothing should answer.
//!
//! The test proxies (`voltget_testserver::proxy::ProxyAuthMode`) check every
//! answer the way a real one does: Digest against the account, NTLM and
//! Negotiate with Windows itself, per connection.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::context::LocalDestinations;
use voltget_core::net::proxy::{Proxy, ProxyKind};
use voltget_core::net::{ClientConfigOpts, InterfaceClient};
use voltget_core::Error;
use voltget_testserver::login::{LoginScheme, TestLogin};
use voltget_testserver::proxy::{ProxyAuthMode, TestProxy, TestProxyKind};
#[cfg(windows)]
use voltget_testserver::windows_auth::{WindowsAuth, WindowsScheme};
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(999),
        ipv6_if_index: 999,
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

async fn get(c: &InterfaceClient, url: &str) -> voltget_core::Result<u16> {
    use http_body_util::BodyExt;
    let mut req = http::Request::get(url).body(http_body_util::Full::new(bytes::Bytes::new())).unwrap();
    req.extensions_mut().insert(LocalDestinations::Allow);
    let r = c.send(req).await?;
    let status = r.response.status().as_u16();
    let _ = r.response.into_body().collect().await;
    Ok(status)
}

async fn origin() -> TestOrigin {
    TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(4096))).await.unwrap()
}

fn http(p: &TestProxy) -> Proxy {
    Proxy::new(ProxyKind::Http, "127.0.0.1", p.port())
}

fn schemes(p: &TestProxy) -> Vec<String> {
    p.stats.auth_schemes.lock().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_digest_proxy_signs_in_and_is_never_sent_the_password_in_clear_again() {
    let o = origin().await;
    let p = TestProxy::start_authenticating(ProxyAuthMode::Login(TestLogin::new("alice", "s3cret", LoginScheme::DigestSha256))).await.unwrap();
    assert_eq!(get(&through(http(&p).with_credentials("alice", "s3cret")), &o.file_url()).await.unwrap(), 200);
    // SEC-15: nothing before the proxy asks (no Basic unasked), then the
    // Digest it asked for.
    assert_eq!(schemes(&p), ["Digest"], "never the password in clear, not even once");
    // A later tunnel to the same proxy answers Digest at once.
    assert_eq!(get(&through(http(&p).with_credentials("alice", "s3cret")), &o.file_url()).await.unwrap(), 200);
    assert_eq!(schemes(&p)[1..], ["Digest"], "no Basic, no extra round");
    // A wrong password: one Digest answer, then the refusal stands.
    let q = TestProxy::start_authenticating(ProxyAuthMode::Login(TestLogin::new("alice", "s3cret", LoginScheme::DigestMd5))).await.unwrap();
    match get(&through(http(&q).with_credentials("alice", "wrong")), &o.file_url()).await {
        Err(Error::ProxyAuth) => {}
        other => panic!("{other:?}"),
    }
    assert!(q.stats.challenges_sent.load(Ordering::Relaxed) <= 3, "bounded");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ntlm_and_negotiate_proxies_sign_in_with_the_users_windows_logon_only_when_allowed() {
    let o = origin().await;
    for scheme in [WindowsScheme::Ntlm, WindowsScheme::Negotiate, WindowsScheme::Both] {
        let p = TestProxy::start_authenticating(ProxyAuthMode::Windows(WindowsAuth::new(scheme))).await.unwrap();
        // Not allowed (a proxy Windows or a PAC script named, or the user did
        // not say so): nothing of the user's is sent, and it fails.
        match get(&through(http(&p)), &o.file_url()).await {
            Err(Error::ProxyAuth) => {}
            other => panic!("{scheme:?}: {other:?}"),
        }
        assert!(schemes(&p).is_empty(), "{scheme:?}: credentials went to a proxy not allowed them: {:?}", schemes(&p));
        // Allowed: the logon answers, on one connection.
        assert_eq!(get(&through(http(&p).with_windows_sign_in()), &o.file_url()).await.unwrap(), 200, "{scheme:?}");
        assert!(p.stats.windows.authenticated() >= 1, "{scheme:?}: Windows accepted the sign-in");
        assert_eq!(p.stats.tunnels.load(Ordering::Relaxed), 1);
    }
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_windows_proxy_given_a_wrong_account_refuses_it_once() {
    let o = origin().await;
    let p = TestProxy::start_authenticating(ProxyAuthMode::Windows(WindowsAuth::new(WindowsScheme::Ntlm))).await.unwrap();
    match get(&through(http(&p).with_credentials("nobody-voltget", "wrong-password")), &o.file_url()).await {
        Err(Error::ProxyAuth) => {}
        other => panic!("{other:?}"),
    }
    assert!(p.stats.windows.attempted.lock().unwrap().iter().any(|u| u.to_ascii_lowercase().contains("nobody-voltget")), "the configured account was the one tried");
    assert_eq!(p.stats.tunnels.load(Ordering::Relaxed), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hostile_challenges_end_in_a_bounded_refusal() {
    let o = origin().await;
    // A proxy that asks forever: bounded rounds, then refused.
    let endless = TestProxy::start_authenticating(ProxyAuthMode::Hostile(vec!["Digest realm=\"x\", nonce=\"n1\", qop=\"auth\"".into(), "Basic realm=\"x\"".into()])).await.unwrap();
    match get(&through(http(&endless).with_credentials("alice", "pw")), &o.file_url()).await {
        Err(Error::ProxyAuth) => {}
        other => panic!("{other:?}"),
    }
    assert!(endless.stats.challenges_sent.load(Ordering::Relaxed) <= 5, "{}", endless.stats.challenges_sent.load(Ordering::Relaxed));
    // A Windows challenge whose next token is garbage: an error, no panic,
    // no tunnel.
    let garbage = TestProxy::start_authenticating(ProxyAuthMode::Hostile(vec!["NTLM Zm9vYmFyIG5vdCBhIHRva2Vu".into()])).await.unwrap();
    match get(&through(http(&garbage).with_windows_sign_in()), &o.file_url()).await {
        Err(Error::ProxyAuth) | Err(Error::Proxy(_)) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(garbage.stats.tunnels.load(Ordering::Relaxed), 0);
    // A Basic challenge to a client with no account: nothing sent.
    let basic = TestProxy::start_authenticating(ProxyAuthMode::Hostile(vec!["Basic realm=\"x\"".into()])).await.unwrap();
    match get(&through(http(&basic).with_windows_sign_in()), &o.file_url()).await {
        Err(Error::ProxyAuth) => {}
        other => panic!("{other:?}"),
    }
    assert!(schemes(&basic).is_empty(), "the Windows logon is never turned into a Basic answer: {:?}", schemes(&basic));
}

// ── plain HTTP without a tunnel (ENG-053) ──────────────────────────────────

/// A proxy that will not tunnel to port 80 (403) but takes plain-HTTP
/// requests as they are. Such requests go to it that way only where the
/// user allowed it for this proxy; never HTTPS, never another port.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_http_goes_to_a_proxy_as_it_is_only_where_the_user_allowed_it() {
    let o = origin().await;
    let p = TestProxy::start(TestProxyKind::Http, Some(("alice", "pw"))).await.unwrap();
    // Only the proxy knows this name, so the address can only have come from it.
    p.stats.names.lock().unwrap().insert("files.example".into(), o.addr());
    p.stats.refuse_connect_to.lock().unwrap().extend([(80, 403), (443, 405), (8080, 403)]);
    p.stats.forward_plain.store(true, Ordering::Relaxed);
    let forwarded = || p.stats.forwarded.lock().unwrap().clone();

    // Not allowed: the refusal stands, nothing is sent as it is.
    match get(&through(http(&p).with_credentials("alice", "pw")), "http://files.example/file").await {
        Err(Error::ProxyRefused { status: 403 }) => {}
        other => panic!("{other:?}"),
    }
    assert!(forwarded().is_empty());

    // Allowed: the request goes to the proxy as it is, signed in.
    let allowed = || through(http(&p).with_credentials("alice", "pw").with_plain_http_forward());
    assert_eq!(get(&allowed(), "http://files.example/file").await.unwrap(), 200);
    assert_eq!(forwarded(), ["http://files.example/file"]);
    assert!(o.stats().total_requests.load(Ordering::Relaxed) >= 1, "it reached the origin");

    // Never HTTPS, never another port: the refusal stands.
    match get(&allowed(), "https://files.example/file").await {
        Err(Error::ProxyRefused { status: 405 }) => {}
        other => panic!("{other:?}"),
    }
    match get(&allowed(), "http://files.example:8080/file").await {
        Err(Error::ProxyRefused { status: 403 }) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(forwarded().len(), 1);
}
