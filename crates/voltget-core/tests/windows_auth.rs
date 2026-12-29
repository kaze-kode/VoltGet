// SPDX-License-Identifier: AGPL-3.0-only
//! Windows integrated authentication (`Negotiate`, `NTLM`) end to end.
//!
//! The origin checks every token with Windows itself
//! (`voltget_testserver::windows_auth`), so a download that finishes here
//! was really authenticated as the Windows user running the test: on a
//! machine without a domain, Negotiate falls back to NTLM inside SPNEGO,
//! which is the protocol path, not a stand-in. Kerberos itself needs a
//! domain controller: on this machine both sides are checked to say NTLM,
//! and `real_domain_negotiate_uses_kerberos` (ignored) is the check a
//! domain-joined machine runs (see `docs/HTTP-AUTH.md`).
#![cfg(windows)]

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::net::auth::Login;
use voltget_core::net::sspi::{self, Handshake, Identity, Mechanism, Package, Step};
use voltget_core::resume::ResumeStore;
use voltget_core::session::{DownloadRequest, DownloadSession, SessionConfig};
use voltget_core::Error;
use voltget_testserver::windows_auth::{check_bound, ConnState, Verdict, WindowsAuthStats};
use voltget_testserver::{Behaviour, TestOrigin, WindowsAuth, WindowsScheme};

/// What the client logs, from every test in this binary: the accepted
/// sign-ins' lines name their mechanism.
fn log() -> Arc<Mutex<Vec<u8>>> {
    static LOG: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOG.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || Capture(sink.clone()))
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one subscriber per test binary");
        buf
    })
    .clone()
}

struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The client's "Windows sign-in accepted" lines for one origin port.
fn accepted_lines(port: u16) -> Vec<String> {
    let text = String::from_utf8_lossy(&log().lock().unwrap()).into_owned();
    text.lines().filter(|l| l.contains("Windows sign-in accepted") && l.contains(&format!("port={port} "))).map(str::to_string).collect()
}

fn iface() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(991),
        ipv6_if_index: 991,
        name: "WinAuthLink".into(),
        description: "synthetic test adapter on 127.0.0.1".into(),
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

struct TempFile(PathBuf);

impl TempFile {
    fn new(tag: &str) -> Self {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        Self(std::env::temp_dir().join(format!("voltget-winauth-{tag}-{}-{n}.bin", std::process::id())))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Four connections, so the handshake is done on each and pooled, and
/// requests of at most 512 KiB, so each connection carries several (since
/// c12 a connection otherwise asks once for its whole share).
fn cfg() -> SessionConfig {
    let mut c = SessionConfig { pin_connections: Some(4), telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
    c.chunk_policy.min_chunk = 256 * 1024;
    c.chunk_policy.max_chunk = 512 * 1024;
    c
}

async fn origin(scheme: WindowsScheme, persist: bool, len: usize) -> (TestOrigin, bytes::Bytes) {
    let body = Behaviour::pseudo_random(len);
    let mut b = Behaviour::serving(body.clone());
    b.windows_auth = Some(WindowsAuth { scheme, persist });
    b.throttle_bps = Some(8_000_000);
    (TestOrigin::start(b).await.unwrap(), body)
}

fn request(origin: &TestOrigin, out: &TempFile, identity: Option<Identity>) -> DownloadRequest {
    let mut req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    req.context.integrated = identity;
    req
}

fn me() -> String {
    std::env::var("USERNAME").unwrap_or_default().to_lowercase()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn negotiate_and_ntlm_authenticate_the_current_user_on_every_connection() {
    for scheme in [WindowsScheme::Negotiate, WindowsScheme::Ntlm, WindowsScheme::Both] {
        let (origin, body) = origin(scheme, true, 4 * 1024 * 1024).await;
        let out = TempFile::new("current");
        let session = DownloadSession::prepare(request(&origin, &out, Some(Identity::CurrentUser)), cfg(), iface()).await.unwrap();
        let summary = session.run(|_| {}).await.unwrap();
        assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref(), "{scheme:?}");
        let w = &origin.stats().windows;
        let handshakes = w.authenticated();
        assert!(handshakes >= 2, "{scheme:?}: the probe and each download connection authenticate ({handshakes})");
        assert_eq!(w.refused.load(Ordering::Relaxed), 0, "{scheme:?}");
        assert!(w.reused.load(Ordering::Relaxed) > 0, "{scheme:?}: an authenticated connection carried later ranges without a new handshake");
        // Each connection authenticated at most once for the whole download.
        let connections = summary.boost.connections_opened;
        assert!(handshakes <= connections, "{scheme:?}: {handshakes} handshakes on {connections} connections");
        let users = w.users.lock().unwrap().clone();
        assert!(!users.is_empty() && users.iter().all(|u| u.to_lowercase().ends_with(&format!("\\{}", me()))), "{scheme:?}: {users:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_an_identity_the_challenge_is_the_answer_and_nothing_is_sent() {
    let (origin, _) = origin(WindowsScheme::Negotiate, true, 64 * 1024).await;
    let out = TempFile::new("none");
    let err = match DownloadSession::prepare(request(&origin, &out, None), cfg(), iface()).await {
        Ok(_) => panic!("no identity: the origin refuses"),
        Err(e) => e,
    };
    assert!(matches!(err, Error::Status { status: 401, .. }), "{err}");
    assert!(origin.stats().header_seen("authorization").is_none(), "no token was sent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_explicit_credentials_are_refused_by_windows_and_carry_their_user() {
    let (origin, _) = origin(WindowsScheme::Ntlm, true, 64 * 1024).await;
    let out = TempFile::new("wrong");
    let wrong = Identity::Explicit(Login { username: r"NOSUCHDOMAIN\nobody".into(), password: "not-the-password".into() });
    let err = match DownloadSession::prepare(request(&origin, &out, Some(wrong)), cfg(), iface()).await {
        Ok(_) => panic!("Windows refuses an unknown account"),
        Err(e) => e,
    };
    assert!(matches!(err, Error::Status { status: 401, .. }), "{err}");
    let w = &origin.stats().windows;
    assert!(w.refused.load(Ordering::Relaxed) >= 1);
    assert_eq!(w.authenticated(), 0);
    let attempted = w.attempted.lock().unwrap().clone();
    assert!(attempted.iter().any(|a| a.eq_ignore_ascii_case(r"NOSUCHDOMAIN\nobody")), "the given user reached the server: {attempted:?}");
    // The error names neither the user nor the password.
    assert!(!err.to_string().contains("not-the-password") && !err.to_string().contains("nobody"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_redirect_to_another_origin_carries_no_windows_token() {
    let (b_origin, _) = origin(WindowsScheme::Negotiate, true, 64 * 1024).await;
    let mut a = Behaviour::serving(Behaviour::pseudo_random(1024));
    a.redirect_to = Some((302, b_origin.file_url()));
    let a_origin = TestOrigin::start(a).await.unwrap();
    let out = TempFile::new("redirect");
    let mut req = DownloadRequest::new(a_origin.url("/redirect-to"), &out.0).unwrap();
    req.context.integrated = Some(Identity::CurrentUser);
    let err = match DownloadSession::prepare(req, cfg(), iface()).await {
        Ok(_) => panic!("the other origin demands a sign-in the download may not give it"),
        Err(e) => e,
    };
    assert!(matches!(err, Error::Status { status: 401, .. }), "{err}");
    assert!(b_origin.stats().header_seen("authorization").is_none(), "a Windows token reached another origin");
    assert_eq!(b_origin.stats().windows.authenticated(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_authenticates_every_request_is_answered_on_every_request() {
    let (origin, body) = origin(WindowsScheme::Ntlm, false, 2 * 1024 * 1024).await;
    let out = TempFile::new("perrequest");
    let session = DownloadSession::prepare(request(&origin, &out, Some(Identity::CurrentUser)), cfg(), iface()).await.unwrap();
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    let w = &origin.stats().windows;
    assert_eq!(w.reused.load(Ordering::Relaxed), 0);
    assert!(w.authenticated() >= 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authenticated_download_resumes_after_a_crash() {
    let (origin, body) = origin(WindowsScheme::Negotiate, true, 8 * 1024 * 1024).await;
    let out = TempFile::new("resume");
    let session = DownloadSession::prepare(request(&origin, &out, Some(Identity::CurrentUser)), cfg(), iface()).await.unwrap();
    let committed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let seen = committed.clone();
    let running = tokio::spawn(session.run(move |s| seen.store(s.committed_bytes, Ordering::Relaxed)));
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while committed.load(Ordering::Relaxed) < 2 * 1024 * 1024 {
        assert!(std::time::Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    running.abort();
    let _ = running.await;
    let before = origin.stats().windows.authenticated();
    let session = DownloadSession::prepare(request(&origin, &out, Some(Identity::CurrentUser)), cfg(), iface()).await.unwrap();
    assert!(session.restored_bytes() > 0);
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    assert!(origin.stats().windows.authenticated() > before, "the new attempt signed in again");
}

/// A client handshake against the test origin's server side, in this
/// process, token by token: whether Windows accepted it, the mechanism the
/// client reports, and what the server side recorded.
fn sign_in_in_process(
    package: Package,
    scheme: WindowsScheme,
    client_binding: Option<Vec<u8>>,
    server_binding: Option<&[u8]>,
) -> (bool, Mechanism, WindowsAuthStats) {
    let cfg = WindowsAuth::new(scheme);
    let state = Mutex::new(ConnState::default());
    let stats = WindowsAuthStats::default();
    let mut h = Handshake::new(package, "localhost", &Identity::CurrentUser, client_binding).unwrap();
    let mut step = h.step(None).unwrap();
    for _ in 0..4 {
        let Step::Send(token) = step else { break };
        let header = sspi::authorization(package, &token);
        match check_bound(&cfg, server_binding, &state, &stats, Some(&header)) {
            Verdict::Allow(last) => {
                if let Some((_, Some(t))) = last.as_deref().and_then(|v| sspi::offered(std::iter::once(v))) {
                    h.step(Some(&t)).expect("the server's last token verifies");
                }
                let m = h.mechanism();
                return (true, m, stats);
            }
            Verdict::Challenge(values) => match sspi::offered(values.iter().map(String::as_str)) {
                Some((_, Some(t))) => match h.step(Some(&t)) {
                    Ok(s) => step = s,
                    Err(_) => break,
                },
                // A plain challenge again: refused.
                _ => break,
            },
        }
    }
    let m = h.mechanism();
    (false, m, stats)
}

/// `SEC_E_BAD_BINDINGS`: the client's channel binding is not this channel's.
const SEC_E_BAD_BINDINGS: u32 = 0x8009_0346;

#[test]
fn without_a_domain_negotiate_runs_ntlm_and_client_and_server_both_say_so() {
    for (package, scheme) in [(Package::Negotiate, WindowsScheme::Negotiate), (Package::Ntlm, WindowsScheme::Ntlm)] {
        let (accepted, client, stats) = sign_in_in_process(package, scheme, None, None);
        assert!(accepted, "{package:?}: refusals {:x?}", stats.refusals.lock().unwrap());
        assert_eq!(client, Mechanism::Ntlm, "{package:?}: the client's account");
        let server = stats.mechanisms.lock().unwrap().clone();
        assert_eq!(server.len(), 1, "{package:?}");
        assert!(server[0].eq_ignore_ascii_case("NTLM"), "{package:?}: Windows on the server side says {server:?}");
        // Where the server side read it: Windows names the package of a
        // same-machine Negotiate handshake only "Negotiate", so its answer
        // there comes from the NTLM AUTHENTICATE message the handshake carried.
        let sources = stats.mechanism_sources.lock().unwrap().clone();
        assert!(matches!(sources[0], "negotiation-info" | "package-info" | "wire"), "{package:?}: {sources:?}");
    }
}

#[test]
fn extended_protection_accepts_this_channel_and_refuses_a_relayed_one() {
    let this_channel = sspi::tls_server_end_point(b"the certificate this TLS channel presented");
    let other_channel = sspi::tls_server_end_point(b"a certificate of another TLS channel");
    for package in [Package::Negotiate, Package::Ntlm] {
        let scheme = if package == Package::Ntlm { WindowsScheme::Ntlm } else { WindowsScheme::Negotiate };
        // Bound to the channel the server sees: accepted.
        let (ok, _, stats) = sign_in_in_process(package, scheme, Some(this_channel.clone()), Some(&this_channel));
        assert!(ok, "{package:?}: refusals {:x?}", stats.refusals.lock().unwrap());
        // A token made for another channel (a relay): Windows refuses it.
        let (ok, _, stats) = sign_in_in_process(package, scheme, Some(other_channel.clone()), Some(&this_channel));
        assert!(!ok, "{package:?}: a token bound to another channel was accepted");
        assert_eq!(stats.authenticated(), 0);
        assert!(stats.refusals.lock().unwrap().contains(&SEC_E_BAD_BINDINGS), "{package:?}: {:x?}", stats.refusals.lock().unwrap());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_accepted_download_sign_in_is_logged_with_its_mechanism() {
    let (origin, body) = origin(WindowsScheme::Both, true, 2 * 1024 * 1024).await;
    let out = TempFile::new("mechanism");
    let _ = log();
    let session = DownloadSession::prepare(request(&origin, &out, Some(Identity::CurrentUser)), cfg(), iface()).await.unwrap();
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    let w = &origin.stats().windows;
    let server = w.mechanisms.lock().unwrap().clone();
    let lines = accepted_lines(origin.addr().port());
    // One client line per handshake the server accepted, and they agree.
    assert_eq!(lines.len() as u64, w.authenticated(), "{lines:#?}");
    assert!(!lines.is_empty());
    assert!(lines.iter().all(|l| l.contains("scheme=\"Negotiate\"") && l.contains("mechanism=\"NTLM\"")), "{lines:#?}");
    assert!(server.iter().all(|m| m.eq_ignore_ascii_case("NTLM")), "{server:?}");
    // The line names no user and no token.
    assert!(lines.iter().all(|l| !l.to_lowercase().contains(&me()) && !l.contains("TlRMTVNT")), "{lines:#?}");
}

/// End to end over TLS: the origin hands Windows its channel's binding, as IIS
/// does with Extended Protection on. The download's handshake carries the
/// binding of the certificate it verified, so it is accepted; an origin whose
/// channel is another one (a relay) refuses the same client.
#[cfg(feature = "test-trust-roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_https_origin_with_extended_protection_accepts_the_download_s_binding() {
    let body = Behaviour::pseudo_random(1024 * 1024);
    let mut b = Behaviour::serving(body.clone());
    b.windows_auth = Some(WindowsAuth::new(WindowsScheme::Negotiate));
    let (origin, cert) = TestOrigin::start_tls(b.clone()).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(cert.clone());
    origin.behaviour_handle().lock().unwrap().windows_auth_binding = Some(sspi::tls_server_end_point(&cert));
    let out = TempFile::new("epa");
    let session = DownloadSession::prepare(request(&origin, &out, Some(Identity::CurrentUser)), cfg(), iface()).await.unwrap();
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    assert!(origin.stats().windows.authenticated() >= 1);
    assert_eq!(origin.stats().windows.refused.load(Ordering::Relaxed), 0);

    // The same origin, told its channel is another one: refused by Windows.
    let (relay, cert) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(cert);
    relay.behaviour_handle().lock().unwrap().windows_auth_binding = Some(sspi::tls_server_end_point(b"another channel's certificate"));
    let out = TempFile::new("epa-relay");
    let err = match DownloadSession::prepare(request(&relay, &out, Some(Identity::CurrentUser)), cfg(), iface()).await {
        Ok(_) => panic!("a handshake bound to another channel was accepted"),
        Err(e) => e,
    };
    assert!(matches!(err, Error::Status { status: 401, .. }), "{err}");
    let w = &relay.stats().windows;
    assert_eq!(w.authenticated(), 0);
    assert!(w.refusals.lock().unwrap().contains(&SEC_E_BAD_BINDINGS), "{:x?}", w.refusals.lock().unwrap());
}

/// **Real-domain validation (ENG-041), by hand, on a domain-joined machine.**
///
/// `VOLTGET_KERBEROS_URL` names a file on an IIS site of the domain with
/// Windows authentication (Negotiate) on; run as a domain user:
///
/// ```text
/// set VOLTGET_KERBEROS_URL=https://intranet.corp.example/files/test.bin
/// cargo test -p voltget-core --test windows_auth real_domain -- --ignored --nocapture
/// ```
///
/// It downloads the file as the logged-on user and passes only if every
/// accepted sign-in used Kerberos, not NTLM inside SPNEGO (a missing or wrong
/// `HTTP/host` SPN shows up here as NTLM). With `VOLTGET_KERBEROS_EXPECT=NTLM`
/// it checks the opposite, for a site known to have no SPN.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a domain-joined machine and VOLTGET_KERBEROS_URL"]
async fn real_domain_negotiate_uses_kerberos() {
    let url = std::env::var("VOLTGET_KERBEROS_URL").expect("VOLTGET_KERBEROS_URL: a file on a domain IIS site with Windows authentication");
    let expect = std::env::var("VOLTGET_KERBEROS_EXPECT").unwrap_or_else(|_| "Kerberos".into());
    let port = url.parse::<http::Uri>().ok().and_then(|u| u.port_u16().or(Some(if u.scheme_str() == Some("https") { 443 } else { 80 }))).unwrap();
    let _ = log();
    let out = TempFile::new("kerberos");
    let mut req = DownloadRequest::new(url.clone(), &out.0).unwrap();
    req.context.integrated = Some(Identity::CurrentUser);
    let adapters = voltget_core::interfaces::enumerate().expect("adapters").into_iter().map(Arc::new).collect();
    let session = DownloadSession::prepare(req, SessionConfig::default(), adapters).await.expect("the domain site signs the user in");
    session.run(|_| {}).await.expect("the download finishes");
    let lines = accepted_lines(port);
    println!("downloaded {} bytes from {url}", std::fs::metadata(&out.0).map(|m| m.len()).unwrap_or(0));
    for l in &lines {
        println!("{l}");
    }
    assert!(!lines.is_empty(), "no Windows sign-in took place: the site did not ask for one");
    let want = format!("mechanism=\"{expect}\"");
    assert!(lines.iter().all(|l| l.contains(&want)), "expected {want} on every accepted sign-in");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn windows_sign_in_works_through_the_proxy() {
    let (origin, body) = origin(WindowsScheme::Negotiate, true, 1024 * 1024).await;
    let proxy = voltget_testserver::TestProxy::start(voltget_testserver::TestProxyKind::Http, None).await.unwrap();
    let mut c = cfg();
    c.client.proxy = Some(Arc::new(voltget_core::net::proxy::Proxy::new(
        voltget_core::net::proxy::ProxyKind::Http,
        "127.0.0.1",
        proxy.port(),
    )));
    let out = TempFile::new("proxy");
    let session = DownloadSession::prepare(request(&origin, &out, Some(Identity::CurrentUser)), c, iface()).await.unwrap();
    session.run(|_| {}).await.unwrap();
    assert_eq!(std::fs::read(&out.0).unwrap(), body.as_ref());
    assert!(proxy.stats.tunnels.load(Ordering::Relaxed) > 0);
    assert!(origin.stats().windows.authenticated() >= 1);
}
