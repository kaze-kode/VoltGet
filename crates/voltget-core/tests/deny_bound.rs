// SPDX-License-Identifier: AGPL-3.0-only
//! A download that may not reach this computer, through a proxy running on
//! this computer (audit run 3, F23): the address the destination policy was
//! judged on is the address the proxy is asked for.
//!
//! The name here answers a public address to VoltGet's lookup and this
//! computer to the proxy's own (a rebinding name): `test_dns` gives the
//! first, the test proxy's own name table the second. A proxy handed the
//! name would open the tunnel to a service on this computer. The public
//! addresses are documentation ranges nothing is ever sent to: the proxy's
//! table leads them to a second loopback listener that stands for the public
//! server.
#![cfg(all(feature = "test-dns-faults", feature = "test-trust-roots"))]

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::client::test_dns;
use voltget_core::net::context::LocalDestinations;
use voltget_core::net::proxy::{Proxy, ProxyKind};
use voltget_core::net::{ClientConfigOpts, InterfaceClient};
use voltget_core::Error;
use voltget_testserver::pki::{Leaf, TestPki};
use voltget_testserver::proxy::{TestProxy, TestProxyKind};
use voltget_testserver::{Behaviour, TestOrigin};

fn link() -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(1023),
        ipv6_if_index: 1023,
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

async fn get(c: &InterfaceClient, url: &str, policy: LocalDestinations) -> voltget_core::Result<(u16, Vec<u8>)> {
    use http_body_util::BodyExt;
    let mut req = http::Request::get(url).body(http_body_util::Full::new(bytes::Bytes::new())).unwrap();
    req.extensions_mut().insert(policy);
    let r = c.send(req).await?;
    let status = r.response.status().as_u16();
    Ok((status, r.response.into_body().collect().await.map_err(|e| Error::Http(e.to_string()))?.to_bytes().to_vec()))
}

fn ips(list: &[&str]) -> Vec<IpAddr> {
    list.iter().map(|s| s.parse().unwrap()).collect()
}

/// VoltGet's lookup of `name` answers `public`; the proxy's own answers
/// `here` (a service on this computer).
fn rebinds(proxy: &TestProxy, name: &str, public: &[&str], here: SocketAddr) {
    test_dns::answer_for(name, ips(public), Duration::from_secs(60));
    proxy.stats.names.lock().unwrap().insert(name.into(), here);
}

/// The proxy reaches the public address `ip` (as it arrives in a tunnel
/// request: an IPv6 one in brackets) at `at`, a loopback listener.
fn stands_for(proxy: &TestProxy, ip: &str, at: SocketAddr) {
    proxy.stats.names.lock().unwrap().insert(ip.into(), at);
}

fn targets(proxy: &TestProxy) -> Vec<String> {
    proxy.stats.targets.lock().unwrap().clone()
}

fn kind_of(kind: TestProxyKind) -> ProxyKind {
    match kind {
        TestProxyKind::Http => ProxyKind::Http,
        TestProxyKind::Socks5 => ProxyKind::Socks5,
        TestProxyKind::Socks4 => ProxyKind::Socks4,
    }
}

fn local(p: &TestProxy, kind: TestProxyKind) -> Proxy {
    Proxy::new(kind_of(kind), "127.0.0.1", p.port())
}

async fn serving(seed: u8) -> TestOrigin {
    TestOrigin::start(Behaviour::serving(vec![seed; 2048])).await.unwrap()
}

/// A port on loopback nothing listens on.
async fn dead() -> SocketAddr {
    let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    l.local_addr().unwrap()
}

/// The finding: HTTP `CONNECT`, SOCKS5 and SOCKS4 all carried the name, and
/// the proxy's second lookup decided where the request went.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_proxy_is_asked_for_the_checked_address_and_never_for_the_name() {
    for (i, kind) in [TestProxyKind::Http, TestProxyKind::Socks5, TestProxyKind::Socks4].into_iter().enumerate() {
        let public = serving(7).await;
        let here = serving(9).await;
        let proxy = TestProxy::start(kind, None).await.unwrap();
        let name = format!("rebind-{i}.f23.test");
        let port = public.addr().port();
        rebinds(&proxy, &name, &["203.0.113.7"], here.addr());
        stands_for(&proxy, "203.0.113.7", public.addr());
        // The request itself still names the host: `Host` is the name.
        public.set(|b| b.require_headers = vec![("host".into(), format!("{name}:{port}"))]);

        let got = get(&through(local(&proxy, kind)), &format!("http://{name}:{port}/file"), LocalDestinations::Deny).await;
        assert!(here.stats().sources().is_empty(), "{kind:?}: a page's link reached a service on this computer through the local proxy: {got:?}");
        assert_eq!(targets(&proxy), [format!("203.0.113.7:{port}")], "{kind:?}: the proxy was not asked for the checked address alone");
        let (status, body) = got.unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
        assert_eq!(status, 200, "{kind:?}: the request's Host was not the name");
        assert!(body == public.body().as_ref(), "{kind:?}");
    }
}

/// Several checked addresses: each is tried, in the answer's order, and
/// nothing else. An IPv6 address goes into `CONNECT` in brackets and into
/// SOCKS5 as an address (ATYP 4), not as a name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_checked_address_is_tried_and_only_those() {
    for (i, kind) in [TestProxyKind::Http, TestProxyKind::Socks5].into_iter().enumerate() {
        let public = serving(7).await;
        let here = serving(9).await;
        let proxy = TestProxy::start(kind, None).await.unwrap();
        let name = format!("rebind-many-{i}.f23.test");
        let port = public.addr().port();
        rebinds(&proxy, &name, &["2001:db8::7", "203.0.113.8"], here.addr());
        // The first address does not answer; the second is the server.
        stands_for(&proxy, "[2001:db8::7]", dead().await);
        stands_for(&proxy, "203.0.113.8", public.addr());

        let got = get(&through(local(&proxy, kind)), &format!("http://{name}:{port}/file"), LocalDestinations::Deny).await;
        assert!(here.stats().sources().is_empty(), "{kind:?}: reached this computer: {got:?}");
        assert_eq!(targets(&proxy), [format!("[2001:db8::7]:{port}"), format!("203.0.113.8:{port}")], "{kind:?}");
        let (status, body) = got.unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
        assert_eq!(status, 200, "{kind:?}");
        assert!(body == public.body().as_ref(), "{kind:?}");
    }
}

/// HTTPS keeps its name: the tunnel is asked for by address, and the
/// certificate is still checked against the host name (never against the
/// address, never not at all).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_through_a_local_proxy_still_checks_the_certificate_against_the_name() {
    let pki = TestPki::new().unwrap();
    voltget_core::net::tls::test_roots::add_der(pki.root_der.clone());
    let here = serving(9).await;
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();

    let name = "rebind-tls.f23.test";
    let cert = pki.issue(&Leaf { names: vec![name.into()], ..Leaf::default() }).unwrap();
    let secure = TestOrigin::start_tls_with(Behaviour::serving(Behaviour::pseudo_random(16 * 1024)), &cert).await.unwrap();
    let port = secure.addr().port();
    rebinds(&proxy, name, &["203.0.113.9"], here.addr());
    stands_for(&proxy, "203.0.113.9", secure.addr());
    let got = get(&through(local(&proxy, TestProxyKind::Http)), &format!("https://{name}:{port}/file"), LocalDestinations::Deny).await;
    assert_eq!(targets(&proxy), [format!("203.0.113.9:{port}")]);
    let (status, body) = got.unwrap();
    assert_eq!(status, 200);
    assert!(body == secure.body().as_ref());

    // Another name at the same server: its certificate is for the first.
    let other = "rebind-tls-other.f23.test";
    rebinds(&proxy, other, &["203.0.113.10"], here.addr());
    stands_for(&proxy, "203.0.113.10", secure.addr());
    match get(&through(local(&proxy, TestProxyKind::Http)), &format!("https://{other}:{port}/file"), LocalDestinations::Deny).await {
        Err(Error::Certificate(_)) => {}
        other => panic!("a certificate for another name was accepted: {other:?}"),
    }

    // A certificate for the address the proxy was asked for, not for the
    // name: the address is where the tunnel goes, never who is expected.
    let by_ip = "rebind-tls-ip.f23.test";
    let cert = pki.issue(&Leaf { names: vec!["203.0.113.11".into()], ..Leaf::default() }).unwrap();
    let wrong = TestOrigin::start_tls_with(Behaviour::serving(vec![1u8; 64]), &cert).await.unwrap();
    rebinds(&proxy, by_ip, &["203.0.113.11"], here.addr());
    stands_for(&proxy, "203.0.113.11", wrong.addr());
    match get(&through(local(&proxy, TestProxyKind::Http)), &format!("https://{by_ip}:{}/file", wrong.addr().port()), LocalDestinations::Deny).await {
        Err(Error::Certificate(_)) => {}
        other => panic!("a certificate for the address was accepted for the name: {other:?}"),
    }
    assert!(here.stats().sources().is_empty());
}

/// FTP's control and data connections (`connect_raw`) go the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_raw_stream_through_a_local_proxy_reaches_only_the_checked_address() {
    /// A listener that greets every connection with `hello`.
    async fn greeting(hello: &'static str) -> (SocketAddr, Arc<AtomicU64>) {
        let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let (addr, seen) = (l.local_addr().unwrap(), Arc::new(AtomicU64::new(0)));
        let count = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                count.fetch_add(1, Ordering::Relaxed);
                let _ = s.write_all(hello.as_bytes()).await;
            }
        });
        (addr, seen)
    }
    for (i, kind) in [TestProxyKind::Http, TestProxyKind::Socks5].into_iter().enumerate() {
        let (public, _) = greeting("220 public\r\n").await;
        let (here, reached_here) = greeting("220 here\r\n").await;
        let proxy = TestProxy::start(kind, None).await.unwrap();
        let name = format!("rebind-ftp-{i}.f23.test");
        rebinds(&proxy, &name, &["203.0.113.12"], here);
        stands_for(&proxy, "203.0.113.12", public);

        let stream = through(local(&proxy, kind)).connect_raw(&name, 21, LocalDestinations::Deny).await;
        assert_eq!(targets(&proxy), ["203.0.113.12:21"], "{kind:?}: the proxy was not asked for the checked address alone");
        let mut stream = stream.unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
        let mut hello = [0u8; 12];
        stream.read_exact(&mut hello).await.unwrap();
        assert_eq!(&hello, b"220 public\r\n", "{kind:?}");
        assert_eq!(reached_here.load(Ordering::Relaxed), 0, "{kind:?}: reached a service on this computer");
    }
}

/// A proxy that takes plain HTTP as it is (ENG-053) is handed the request's
/// address, and resolves its name itself: not for a download that may not
/// reach this computer, when the proxy runs here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_proxy_is_not_sent_a_page_links_plain_request_to_resolve_itself() {
    let here = serving(9).await;
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    proxy.stats.refuse_connect_to.lock().unwrap().push((80, 403));
    proxy.stats.forward_plain.store(true, Ordering::Relaxed);
    let name = "rebind-forward.f23.test";
    rebinds(&proxy, name, &["203.0.113.13"], here.addr());
    let forwarding = || through(local(&proxy, TestProxyKind::Http).with_plain_http_forward());

    match get(&forwarding(), &format!("http://{name}/file"), LocalDestinations::Deny).await {
        Err(Error::ProxyRefused { status: 403 }) => {}
        other => panic!("{other:?}"),
    }
    assert!(proxy.stats.forwarded.lock().unwrap().is_empty(), "the request went to the local proxy by name");
    assert!(here.stats().sources().is_empty(), "a page's link reached a service on this computer");
    assert_eq!(targets(&proxy), ["203.0.113.13:80"]);

    // The user's own download still goes that way (control).
    let (status, _) = get(&forwarding(), &format!("http://{name}/file"), LocalDestinations::Allow).await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(proxy.stats.forwarded.lock().unwrap().clone(), [format!("http://{name}/file")]);
}

/// Control: a name with any address on this computer is refused before the
/// proxy hears of it, as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_with_an_address_here_is_refused_before_the_proxy_is_asked() {
    let here = serving(9).await;
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    let name = "half-here.f23.test";
    rebinds(&proxy, name, &["203.0.113.14", "127.0.0.1"], here.addr());
    stands_for(&proxy, "203.0.113.14", here.addr());
    match get(&through(local(&proxy, TestProxyKind::Http)), &format!("http://{name}:{}/file", here.addr().port()), LocalDestinations::Deny).await {
        Err(Error::BlockedDestination(h)) => assert_eq!(h, name),
        other => panic!("{other:?}"),
    }
    assert!(targets(&proxy).is_empty());
    assert!(here.stats().sources().is_empty());
}

/// Control: a proxy that is not on this computer is handed the name under
/// every policy, and the name is not looked up here; its 127.0.0.1 is not
/// this computer. Every proxy these tests can start listens on loopback (is
/// on this computer), and nothing here may be sent off it, so this asks the
/// rule `connect_via_proxy`, `connect_raw` and the helpers' upstream all go
/// by, rather than a connection.
#[tokio::test]
async fn a_proxy_elsewhere_is_still_handed_the_name() {
    use voltget_core::net::proxy::tunnel_addresses;
    let name = "elsewhere.f23.test";
    test_dns::answer_for(name, ips(&["203.0.113.16", "2001:db8::16"]), Duration::from_secs(60));
    let elsewhere = ips(&["203.0.113.50"]);
    for kind in [ProxyKind::Http, ProxyKind::Https, ProxyKind::Socks5, ProxyKind::Socks4] {
        let remote = Proxy::new(kind, "proxy.example", 8080);
        for policy in [LocalDestinations::Deny, LocalDestinations::DenyPrivate, LocalDestinations::Allow] {
            let got = tunnel_addresses(&remote, &elsewhere, name, 443, policy).await.unwrap();
            assert_eq!(got, None, "{kind:?} {policy:?}: a proxy elsewhere was not handed the name");
        }
    }
    // A proxy on this computer, for a download that may reach it: the name.
    let here = Proxy::new(ProxyKind::Socks5, "127.0.0.1", 1080);
    assert_eq!(tunnel_addresses(&here, &ips(&["127.0.0.1"]), name, 443, LocalDestinations::Allow).await.unwrap(), None);
    assert_eq!(test_dns::system_asked(name), 0, "the origin's name was looked up on this computer");

    // The same proxy under Deny: the answer, in its order; and one named
    // `localhost` is on this computer whatever it resolved to.
    let checked = Some(ips(&["203.0.113.16", "2001:db8::16"]));
    assert_eq!(tunnel_addresses(&here, &ips(&["127.0.0.1"]), name, 443, LocalDestinations::Deny).await.unwrap(), checked);
    let named = Proxy::new(ProxyKind::Http, "localhost", 8080);
    assert_eq!(tunnel_addresses(&named, &[], name, 443, LocalDestinations::Deny).await.unwrap(), checked);
}

/// This computer's own addresses outside loopback and link-local.
fn own_addresses() -> Vec<IpAddr> {
    let all = voltget_core::interfaces::enumerate().unwrap();
    all.iter()
        .filter(|i| i.oper_state.is_up())
        .flat_map(|i| i.ipv4.iter().map(|a| IpAddr::V4(*a)).chain(i.ipv6.iter().map(|a| IpAddr::V6(*a))))
        .filter(|ip| !voltget_core::net::context::is_local_address(*ip))
        .collect()
}

/// A proxy that listens on every interface is often entered by this PC's LAN
/// address, or by its name. It is the same proxy on the same computer: its
/// own lookup can still lead to 127.0.0.1 here. Only the rule is asked: a
/// listener on a LAN address would raise a firewall prompt.
#[tokio::test]
async fn a_proxy_here_entered_by_this_computers_lan_address_is_local_too() {
    use voltget_core::net::proxy::tunnel_addresses;
    let own = own_addresses();
    assert!(!own.is_empty(), "this test needs a connected network adapter");
    let name = "lan-entered.f23.test";
    test_dns::answer_for(name, ips(&["203.0.113.17"]), Duration::from_secs(60));
    let inside = "lan-entered-here.f23.test";
    test_dns::answer_for(inside, ips(&["127.0.0.1"]), Duration::from_secs(60));
    for ip in own {
        let mut forms = vec![ip];
        if let IpAddr::V4(v4) = ip {
            forms.push(IpAddr::V6(v4.to_ipv6_mapped()));
        }
        for form in forms {
            for kind in [ProxyKind::Http, ProxyKind::Https, ProxyKind::Socks5, ProxyKind::Socks4] {
                for entered in [ip.to_string(), "this-pc.example".into()] {
                    let proxy = Proxy::new(kind, &entered, 7890);
                    for policy in [LocalDestinations::Deny, LocalDestinations::DenyPrivate] {
                        let got = tunnel_addresses(&proxy, &[form], name, 443, policy).await.unwrap();
                        assert_eq!(got, Some(ips(&["203.0.113.17"])), "{kind:?} {policy:?}: a proxy on this computer was handed the name to look up itself");
                        let refused = tunnel_addresses(&proxy, &[form], inside, 443, policy).await;
                        assert!(matches!(refused, Err(Error::BlockedDestination(_))), "{kind:?} {policy:?}: {refused:?}");
                    }
                    // The user's own download: the name, as before.
                    assert_eq!(tunnel_addresses(&proxy, &[form], name, 443, LocalDestinations::Allow).await.unwrap(), None);
                }
            }
        }
    }
}

/// Control: a download that may reach this computer (the user's own) still
/// hands every proxy the name, and the name is not looked up here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_that_may_reach_this_computer_still_hands_the_proxy_the_name() {
    for (i, kind) in [TestProxyKind::Http, TestProxyKind::Socks5].into_iter().enumerate() {
        let origin = serving(7).await;
        let proxy = TestProxy::start(kind, None).await.unwrap();
        let name = format!("own-{i}.f23.test");
        let port = origin.addr().port();
        rebinds(&proxy, &name, &["203.0.113.15"], origin.addr());
        let (status, body) = get(&through(local(&proxy, kind)), &format!("http://{name}:{port}/file"), LocalDestinations::Allow).await.unwrap();
        assert_eq!(status, 200, "{kind:?}");
        assert!(body == origin.body().as_ref(), "{kind:?}");
        assert_eq!(targets(&proxy), [format!("{name}:{port}")], "{kind:?}: the proxy resolves the name");
        assert_eq!(test_dns::system_asked(&name), 0, "{kind:?}: the origin's name was looked up on this computer");
    }
}
