// SPDX-License-Identifier: AGPL-3.0-only
//! Real downloads through a real proxy.
//!
//! Every test here runs the whole path: the Core API, the queue dispatcher,
//! the engine's adapter-bound sockets, a local HTTP CONNECT or SOCKS5 proxy,
//! and a local origin. The proxy's own counters are the evidence that traffic
//! went through it — a test that only checked the file arrived would pass just
//! as well if the proxy were ignored.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DownloadErrorKind, DownloadId, DownloadState, InterfaceSource, VoltGetCore,
    MediaKind, MediaQuality, MediaRequest, ProxyInput, ProxyKind, WaitReason,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, Route, TestOrigin, TestProxy, TestProxyKind};
use sha2::{Digest, Sha256};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(904),
        ipv6_if_index: 904,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for proxy tests".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    async fn start_with(f: impl FnOnce(&mut CoreConfig)) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-proxy-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.session.checkpoint_interval = Duration::from_millis(100);
        cfg.schedule_ticks = false;
        f(&mut cfg);
        tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
        Self {
            core: VoltGetCore::start(cfg).await.unwrap(),
            dir,
        }
    }

    /// Point the Core at `proxy`, as the settings screen will.
    async fn use_proxy(&self, kind: ProxyKind, port: u16, user: Option<(&str, &str)>) {
        self.core
            .set_proxy(Some(ProxyInput {
                kind,
                host: "127.0.0.1".into(),
                port,
                username: user.map(|(u, _)| u.to_string()),
                password: user.map(|(_, p)| p.to_string()),
                windows_sign_in: false,
                plain_http_via_get: false,
            }))
            .await
            .unwrap();
    }

    async fn add(&self, url: String, name: &str) -> DownloadId {
        let mut req = CreateDownloadRequest::new(url, "");
        req.file_name = Some(name.into());
        self.core.create_download(req).await.unwrap()
    }

    async fn state(&self, id: DownloadId) -> voltget_app_api::DownloadSummary {
        self.core.get_download(id).await.unwrap().summary
    }

    /// A refused proxy sign-in waits for a new one; it is not a failure.
    async fn wait_for_login(&self, id: DownloadId, within: Duration) -> voltget_app_api::DownloadSummary {
        let deadline = Instant::now() + within;
        loop {
            let s = self.state(id).await;
            if s.waiting == Some(WaitReason::Credentials) {
                return s;
            }
            assert!(Instant::now() < deadline, "never waited for a login: {:?} {:?}", s.state, s.error);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_terminal(&self, id: DownloadId, within: Duration) -> voltget_app_api::DownloadSummary {
        let deadline = Instant::now() + within;
        loop {
            let s = self.state(id).await;
            if s.state.is_terminal() {
                return s;
            }
            assert!(
                Instant::now() < deadline,
                "download did not finish within {within:?}: {:?}, {} bytes",
                s.state,
                s.downloaded_bytes
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_for(&self, id: DownloadId, within: Duration, what: &str, pred: impl Fn(&voltget_app_api::DownloadSummary) -> bool) {
        let deadline = Instant::now() + within;
        loop {
            let s = self.state(id).await;
            if pred(&s) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: state {:?}, {} bytes", s.state, s.downloaded_bytes);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn slow(len: u64, bps: u64) -> Behaviour {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(len as usize));
    b.max_range_len = Some(32 * 1024);
    b.throttle_bps = Some(bps);
    b
}

/// A port nothing listens on: bound, then released.
async fn dead_port() -> u16 {
    let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let p = l.local_addr().unwrap().port();
    drop(l);
    p
}

fn targets(proxy: &TestProxy) -> Vec<String> {
    proxy.stats.targets.lock().unwrap().clone()
}

fn tunnels(proxy: &TestProxy) -> u64 {
    proxy.stats.tunnels.load(std::sync::atomic::Ordering::Relaxed)
}

fn auth_failures(proxy: &TestProxy) -> u64 {
    proxy.stats.auth_failures.load(std::sync::atomic::Ordering::Relaxed)
}

// ── the happy paths ────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_through_an_http_proxy_arrives_byte_for_byte() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(2 * MIB as usize))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Http, proxy.port(), None).await;

    let id = h.add(origin.file_url(), "via-http-proxy.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    let got = std::fs::read(&done.destination).unwrap();
    assert_eq!(sha256(&got), sha256(origin.body().as_ref()));

    // The proxy really carried it, and saw only host and port.
    assert!(tunnels(&proxy) >= 1, "nothing went through the proxy");
    let asked = targets(&proxy);
    assert!(asked.iter().all(|t| t == &format!("127.0.0.1:{}", origin.addr().port())), "{asked:?}");
    assert!(asked.iter().all(|t| !t.contains("/file")), "the proxy must not see the path: {asked:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_through_a_socks5_proxy_lets_the_proxy_resolve_the_name() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(MIB as usize))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Socks5, None).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Socks5, proxy.port(), None).await;

    // A name, not an address: the proxy must be the one that resolves it.
    let url = format!("http://localhost:{}/file", origin.addr().port());
    let id = h.add(url, "via-socks.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));
    assert!(tunnels(&proxy) >= 1);
    let asked = targets(&proxy);
    assert!(
        asked.iter().all(|t| t == &format!("localhost:{}", origin.addr().port())),
        "the name should reach the proxy unresolved: {asked:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proxy_that_needs_a_sign_in_works_with_the_right_password() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(512 * KIB as usize))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, Some(("alice", "s3cret pass"))).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Http, proxy.port(), Some(("alice", "s3cret pass"))).await;

    let id = h.add(origin.file_url(), "authed.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));
    assert!(auth_failures(&proxy) <= tunnels(&proxy).max(1), "SEC-15: asked at most once per tunnel, never refused: {} asks, {} tunnels", auth_failures(&proxy), tunnels(&proxy));
    assert!(tunnels(&proxy) >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn socks5_signs_in_too() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * KIB as usize))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Socks5, Some(("bob", "hunter2"))).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Socks5, proxy.port(), Some(("bob", "hunter2"))).await;
    let id = h.add(origin.file_url(), "socks-authed.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(auth_failures(&proxy), 0);
}

// ── failures ───────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_proxy_password_waits_quickly_and_is_not_retried() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * KIB as usize))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, Some(("alice", "right"))).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Http, proxy.port(), Some(("alice", "wrong"))).await;

    let started = Instant::now();
    let id = h.add(origin.file_url(), "bad-password.bin").await;
    let done = h.wait_for_login(id, Duration::from_secs(30)).await;
    let took = started.elapsed();
    assert_eq!(done.state, DownloadState::Queued, "waiting for a sign-in, not failed");
    let err = done.error.expect("a failure reason");
    assert_eq!(err.kind, DownloadErrorKind::AuthRequired);
    assert!(!err.retryable, "a rejected password is not worth retrying");
    assert!(err.message.to_lowercase().contains("proxy"), "{}", err.message);
    assert!(!err.message.contains("wrong") && !err.message.contains("alice"), "credentials leaked: {}", err.message);
    assert!(took < Duration::from_secs(20), "took {took:?}");
    // It stopped asking rather than hammering the proxy.
    let tries = auth_failures(&proxy);
    assert!((1..=8).contains(&tries), "the proxy was asked {tries} times");
    // Nothing reached the origin: a refused proxy is never bypassed.
    assert!(origin.stats().sources().is_empty(), "traffic reached the origin anyway");
    // The right password: what waited for it goes again, through the proxy.
    h.use_proxy(ProxyKind::Http, proxy.port(), Some(("alice", "right"))).await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert!(tunnels(&proxy) >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreachable_proxy_never_falls_back_to_a_direct_connection() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * KIB as usize))).await.unwrap();
    let h = Harness::start().await;
    // About where the traffic goes, not about retrying: one attempt.
    h.core.set_retry_policy(voltget_app_api::RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    h.use_proxy(ProxyKind::Http, dead_port().await, None).await;

    let id = h.add(origin.file_url(), "no-proxy-there.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Failed);
    let err = done.error.expect("a failure reason");
    assert!(!err.message.is_empty());
    assert!(
        origin.stats().sources().is_empty(),
        "the download reached the origin directly when the proxy was down"
    );
    assert_eq!(done.downloaded_bytes, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_saved_password_that_cannot_be_read_stops_the_download_instead_of_going_direct() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * KIB as usize))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, Some(("alice", "right"))).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Http, proxy.port(), Some(("alice", "right"))).await;
    h.core.shutdown().await.unwrap();

    // Corrupt the sealed secret, as a copied or edited store would be.
    let store = h.dir.join("state").join("voltget-jobs.json");
    let text = std::fs::read_to_string(&store).unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(json["proxy_secret"].is_string(), "the sealed password should be on disk");
    json["proxy_secret"] = serde_json::Value::String("00ff00ff".into());
    std::fs::write(&store, serde_json::to_vec_pretty(&json).unwrap()).unwrap();

    let mut cfg = CoreConfig::new(h.dir.join("state"), h.dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    cfg.schedule_ticks = false;
    let core = VoltGetCore::start(cfg).await.unwrap();
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("unreadable-secret.bin".into());
    let id = core.create_download(req).await.unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    let failure = loop {
        let d = core.get_download(id).await.unwrap().summary;
        if d.state.is_terminal() {
            break d;
        }
        assert!(Instant::now() < deadline, "no verdict: {:?}", d.state);
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(failure.state, DownloadState::Failed);
    let err = failure.error.expect("a reason");
    assert_eq!(err.kind, DownloadErrorKind::AuthRequired);
    assert!(err.message.to_lowercase().contains("proxy"), "{}", err.message);
    assert!(origin.stats().sources().is_empty(), "it went direct when the password was unreadable");
    core.shutdown().await.unwrap();
}

// ── behaviour over time ────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proxied_download_pauses_and_resumes_byte_for_byte() {
    let origin = TestOrigin::start(slow(3 * MIB, 512 * KIB)).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Http, proxy.port(), None).await;

    let id = h.add(origin.file_url(), "paused-through-proxy.bin").await;
    h.wait_for(id, Duration::from_secs(20), "transfer starts", |s| s.downloaded_bytes > 64 * KIB).await;
    h.core.pause(id).await.unwrap();
    h.wait_for(id, Duration::from_secs(20), "pause takes effect", |s| s.state == DownloadState::Paused).await;
    let at_pause = h.state(id).await.downloaded_bytes;
    assert!(at_pause > 0);

    h.core.resume(id).await.unwrap();
    let done = h.wait_terminal(id, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));
    assert!(tunnels(&proxy) >= 2, "resuming opened another tunnel");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_download_keeps_the_setting_it_started_with_and_the_next_one_uses_the_new_one() {
    let origin = TestOrigin::start(slow(2 * MIB, 512 * KIB)).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    let h = Harness::start().await;

    // Started with no proxy: it keeps its connections and finishes direct.
    let direct = h.add(origin.file_url(), "started-direct.bin").await;
    h.wait_for(direct, Duration::from_secs(20), "direct transfer starts", |s| s.downloaded_bytes > 0).await;
    h.use_proxy(ProxyKind::Http, proxy.port(), None).await;
    let done = h.wait_terminal(direct, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(tunnels(&proxy), 0, "a running download was moved onto the new proxy");

    // Anything started afterwards uses it.
    let after = h.add(origin.file_url(), "started-after.bin").await;
    let done = h.wait_terminal(after, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert!(tunnels(&proxy) >= 1);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));
}

// ── HTTPS ──────────────────────────────────────────────────────────────────

/// A local HTTPS origin, trusted only by this process because the test says so.
///
/// Verification is untouched: the certificate is checked, the host name is
/// checked, and a certificate this process was not given is still rejected —
/// which is what `an_untrusted_certificate_is_still_refused_through_a_proxy`
/// relies on.
async fn https_origin(body_len: usize) -> TestOrigin {
    let (origin, ca_der) = TestOrigin::start_tls(Behaviour::serving(Behaviour::pseudo_random(body_len)))
        .await
        .unwrap();
    voltget_core::net::tls::test_roots::add_der(ca_der);
    origin
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_https_download_runs_end_to_end_through_a_proxy() {
    let origin = https_origin(2 * MIB as usize).await;
    let proxy = TestProxy::start(TestProxyKind::Http, Some(("alice", "pw"))).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Http, proxy.port(), Some(("alice", "pw"))).await;

    let url = origin.file_url();
    assert!(url.starts_with("https://"), "{url}");
    let id = h.add(url, "secure.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));

    // It went through the proxy, and the proxy saw only the authority: the TLS
    // session is between VoltGet and the origin, inside the tunnel.
    assert!(tunnels(&proxy) >= 1, "nothing tunnelled");
    let asked = targets(&proxy);
    assert!(asked.iter().all(|t| t == &origin.authority()), "{asked:?}");
    assert!(asked.iter().all(|t| !t.contains('/')), "the proxy saw a path: {asked:?}");
    // The origin completed TLS handshakes; it speaks nothing else.
    assert!(origin.stats().sources().values().sum::<u64>() >= 1);
    assert!(auth_failures(&proxy) <= tunnels(&proxy).max(1), "SEC-15: asked at most once per tunnel, never refused: {} asks, {} tunnels", auth_failures(&proxy), tunnels(&proxy));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_https_download_does_not_fall_back_to_a_direct_connection() {
    let origin = https_origin(64 * KIB as usize).await;
    let h = Harness::start().await;
    // About where the traffic goes, not about retrying: one attempt.
    h.core.set_retry_policy(voltget_app_api::RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    h.use_proxy(ProxyKind::Http, dead_port().await, None).await;

    let id = h.add(origin.file_url(), "secure-no-proxy.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Failed);
    assert_eq!(done.downloaded_bytes, 0);
    assert!(
        origin.stats().sources().is_empty(),
        "the HTTPS download reached the origin directly when the proxy was down"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_https_download_through_a_proxy_that_rejects_the_password_waits_cleanly() {
    let origin = https_origin(64 * KIB as usize).await;
    let proxy = TestProxy::start(TestProxyKind::Http, Some(("alice", "right"))).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Http, proxy.port(), Some(("alice", "wrong"))).await;

    let id = h.add(origin.file_url(), "secure-bad-password.bin").await;
    let done = h.wait_for_login(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Queued);
    let err = done.error.expect("a reason");
    assert_eq!(err.kind, DownloadErrorKind::AuthRequired);
    assert!(!err.retryable);
    assert!(!err.message.contains("wrong"), "credentials leaked: {}", err.message);
    // No tunnel was ever opened, so TLS never started and the origin is untouched.
    assert_eq!(tunnels(&proxy), 0);
    assert!(origin.stats().sources().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_untrusted_certificate_is_still_refused_through_a_proxy() {
    // This origin's certificate is never handed to the trust store, so the
    // download must fail: tunnelling through a proxy does not loosen TLS.
    let (origin, _never_trusted) = TestOrigin::start_tls(Behaviour::serving(vec![5u8; 4096])).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Http, proxy.port(), None).await;

    let id = h.add(origin.file_url(), "untrusted.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Failed, "an unknown certificate was accepted");
    assert_eq!(done.downloaded_bytes, 0);
    // The proxy did open a tunnel; the handshake inside it is what failed.
    assert!(tunnels(&proxy) >= 1);
}

// ── media ──────────────────────────────────────────────────────────────────

/// `n` MPEG-TS packets with a distinct payload, as the media tests use.
fn ts_segment(tag: u8, packets: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(packets * 188);
    for p in 0..packets {
        v.push(0x47);
        v.extend((1..188).map(|i| tag.wrapping_mul(31).wrapping_add((p * 7 + i) as u8)));
    }
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_fetches_its_playlist_and_every_segment_through_the_proxy() {
    let (s1, s2) = (ts_segment(1, 30), ts_segment(2, 30));
    let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n\
        #EXTINF:6.0,\nseg1.ts\n#EXTINF:6.0,\nseg2.ts\n#EXT-X-ENDLIST\n";
    let mut behaviour = Behaviour::serving(bytes::Bytes::new());
    behaviour.routes = vec![
        Route::new("/s/show.m3u8", "application/vnd.apple.mpegurl", playlist),
        Route::new("/s/seg1.ts", "video/mp2t", s1.clone()),
        Route::new("/s/seg2.ts", "video/mp2t", s2.clone()),
    ];
    let origin = TestOrigin::start(behaviour).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, Some(("alice", "pw"))).await.unwrap();
    // No idle reuse, so every request opens its own connection and the proxy's
    // tunnel count says exactly how many requests went through it.
    let h = Harness::start_with(|c| c.session.client.max_idle_per_origin = 0).await;
    h.use_proxy(ProxyKind::Http, proxy.port(), Some(("alice", "pw"))).await;

    let id = h
        .core
        .create_download(CreateDownloadRequest {
            media: Some(MediaRequest::new(MediaKind::Stream, MediaQuality::Best)),
            ..CreateDownloadRequest::new(origin.url("/s/show.m3u8"), "")
        })
        .await
        .unwrap();
    let done = h.wait_terminal(id, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);

    let mut expected = s1.clone();
    expected.extend_from_slice(&s2);
    assert_eq!(std::fs::read(&done.destination).unwrap(), expected);
    // Manifest and both segments: every one of them tunnelled.
    assert!(tunnels(&proxy) >= 3, "only {} tunnels for a playlist and two segments", tunnels(&proxy));
    assert_eq!(
        origin.stats().sources().values().sum::<u64>(),
        tunnels(&proxy),
        "the origin saw requests that did not come through the proxy"
    );
    let asked = targets(&proxy);
    assert!(asked.iter().all(|t| t == &format!("127.0.0.1:{}", origin.addr().port())), "{asked:?}");
    assert!(auth_failures(&proxy) <= tunnels(&proxy).max(1), "SEC-15: asked at most once per tunnel, never refused: {} asks, {} tunnels", auth_failures(&proxy), tunnels(&proxy));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_does_not_start_at_all_when_the_proxy_is_unreachable() {
    let mut behaviour = Behaviour::serving(bytes::Bytes::new());
    behaviour.routes = vec![Route::new(
        "/s/show.m3u8",
        "application/vnd.apple.mpegurl",
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg1.ts\n#EXT-X-ENDLIST\n",
    )];
    let origin = TestOrigin::start(behaviour).await.unwrap();
    let h = Harness::start().await;
    // One attempt: this is about where the download goes, not retries.
    h.core.set_retry_policy(voltget_app_api::RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    h.use_proxy(ProxyKind::Http, dead_port().await, None).await;

    let id = h
        .core
        .create_download(CreateDownloadRequest {
            media: Some(MediaRequest::new(MediaKind::Stream, MediaQuality::Best)),
            ..CreateDownloadRequest::new(origin.url("/s/show.m3u8"), "")
        })
        .await
        .unwrap();
    let done = h.wait_terminal(id, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Failed);
    assert!(
        origin.stats().sources().is_empty(),
        "the stream reached the origin directly when the proxy was down"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_proxy_password_is_never_handed_back_or_written_in_the_clear() {
    let secret = "correct-horse-battery-staple";
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(32 * KIB as usize))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, Some(("alice", secret))).await.unwrap();
    let h = Harness::start().await;
    let mut events = h.core.subscribe_events();
    h.use_proxy(ProxyKind::Http, proxy.port(), Some(("alice", secret))).await;

    let id = h.add(origin.file_url(), "secret-check.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);

    let snapshot = serde_json::to_string(&h.core.snapshot().await).unwrap();
    assert!(!snapshot.contains(secret));
    let details = serde_json::to_string(&h.core.get_download(id).await.unwrap()).unwrap();
    assert!(!details.contains(secret));
    let store = std::fs::read_to_string(h.dir.join("state").join("voltget-jobs.json")).unwrap();
    assert!(!store.contains(secret), "the password is on disk in the clear");
    let mut seen = 0;
    while let Ok(ev) = events.try_recv() {
        seen += 1;
        assert!(!serde_json::to_string(&ev).unwrap().contains(secret));
    }
    assert!(seen > 0, "no events were checked");
    // And the settings never hand it back, however they are read.
    let settings = h.core.settings().await;
    assert!(!format!("{settings:?}").contains(secret));
    assert!(settings.proxy.unwrap().has_password);
}

// ── Multi-link and HTTP/2 through the real download path ───────────────────

fn second_adapter() -> NetInterface {
    let mut a = loopback_adapter();
    a.id = InterfaceId::new(905);
    a.ipv6_if_index = 905;
    a.name = "TestLink2".into();
    a.ipv4 = vec!["127.0.0.2".parse().unwrap()];
    a
}

fn aliases_available() -> bool {
    std::net::TcpListener::bind("127.0.0.2:0").is_ok()
}

async fn two_link_harness() -> Harness {
    Harness::start_with(|cfg| {
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter(), second_adapter()]);
    })
    .await
}

/// With a proxy configured and two adapters, every adapter reaches the
/// *proxy* from its own source address, and nothing reaches the origin except
/// the proxy. Aggregation of the local legs is allowed; bypassing the proxy
/// never is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_link_through_a_proxy_reaches_it_from_every_adapter_and_never_goes_direct() {
    if !aliases_available() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    // A per-connection limit, so Volt Boost has a reason to open several.
    let mut b = Behaviour::serving(Behaviour::pseudo_random(24 * MIB as usize));
    b.throttle_bps = Some(2 * MIB);
    let origin = TestOrigin::start(b).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();

    let h = two_link_harness().await;
    h.use_proxy(ProxyKind::Http, proxy.addr.port(), None).await;
    let id = h.add(origin.file_url(), "multi-proxy.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(90)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));

    let clients = proxy.stats.clients();
    let origin_sources = origin.stats().sources();
    let tunnels = proxy.stats.tunnels.load(std::sync::atomic::Ordering::Relaxed);
    let peak = proxy.stats.peak_open.load(std::sync::atomic::Ordering::Relaxed);
    println!("proxy clients {clients:?}; tunnels {tunnels}, peak open {peak}; origin saw {origin_sources:?}");

    assert_eq!(
        clients.keys().map(|a| a.to_string()).collect::<Vec<_>>(),
        vec!["127.0.0.1", "127.0.0.2"],
        "each adapter must reach the proxy from its own address"
    );
    // The origin only ever sees the proxy, which dials it from 127.0.0.1. A
    // request from 127.0.0.2 here would be a direct connection past the proxy.
    assert_eq!(
        origin_sources.keys().map(|a| a.to_string()).collect::<Vec<_>>(),
        vec!["127.0.0.1"],
        "an adapter reached the origin without the proxy"
    );
    assert!(peak <= 64, "tunnels must stay within the connection limits: {peak}");
}

/// HTTP/2 streams are not connections. Each concurrent Volt Boost slot must
/// have its own TCP connection, bound to its own adapter — never a stream
/// riding another adapter's session, which would make two "links" one path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http2_over_two_adapters_uses_its_own_bound_connection_per_slot() {
    if !aliases_available() {
        eprintln!("skipping: loopback aliases unavailable");
        return;
    }
    let mut b = Behaviour::serving(Behaviour::pseudo_random(24 * MIB as usize));
    b.throttle_bps = Some(2 * MIB);
    let (origin, ca_der) = TestOrigin::start_tls(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ca_der);

    let h = two_link_harness().await;
    let id = h.add(origin.file_url(), "h2-multi.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(90)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));

    // Let the origin drop every body before reading its record
    // (`Stats::peak_flowing` counts only bodies that have ended).
    tokio::time::sleep(Duration::from_millis(200)).await;
    let stats = origin.stats();
    let conns = stats.connections_by_source();
    let h2 = stats.h2_connections.load(std::sync::atomic::Ordering::Relaxed);
    // Counted the way the client causes it: bodies still flowing. The raw
    // peak also counts the moment between the client dropping a range it
    // gave up on and the origin's next failed write, long enough for the
    // replacement request to land in it: one too many in about 1 run in 6
    // under a full suite (Phase N, before and after N-NET-05's fix alike).
    let peak = stats.peak_flowing();
    let total: u64 = conns.values().sum();
    println!(
        "h2 connections {h2}; TCP connections per source {conns:?}; peak flowing {peak} (raw {})",
        stats.peak_concurrency()
    );

    assert!(h2 > 0, "ALPN should have agreed HTTP/2");
    assert_eq!(
        conns.keys().map(|a| a.to_string()).collect::<Vec<_>>(),
        vec!["127.0.0.1", "127.0.0.2"],
        "both adapters must carry their own TCP connections"
    );
    // If two slots ever shared one H2 session, concurrent requests would
    // exceed the TCP connections that were ever opened.
    assert!(total as usize >= peak, "{peak} concurrent requests over only {total} TCP connections");
}

// ── SOCKS4a, bypass lists, the Windows setting, testing ───────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_through_socks4a_lets_the_proxy_resolve_the_name_and_sends_the_user_id() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(MIB as usize))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Socks4, Some(("carol", ""))).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Socks4, proxy.port(), Some(("carol", ""))).await;

    let id = h.add(format!("http://localhost:{}/file", origin.addr().port()), "via-socks4.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));
    assert!(tunnels(&proxy) >= 1);
    assert_eq!(auth_failures(&proxy), 0);
    let asked = targets(&proxy);
    assert!(asked.iter().all(|t| t == &format!("localhost:{}", origin.addr().port())), "SOCKS4a: the name reaches the proxy: {asked:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn socks4_refuses_the_wrong_user_id_and_never_goes_direct() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * KIB as usize))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Socks4, Some(("carol", ""))).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Socks4, proxy.port(), Some(("mallory", ""))).await;
    let id = h.add(origin.file_url(), "socks4-refused.bin").await;
    // A refused user id is a refused sign-in: it waits for a new one.
    let done = h.wait_for_login(id, Duration::from_secs(60)).await;
    assert_eq!(done.state, DownloadState::Queued);
    assert!(auth_failures(&proxy) >= 1);
    assert!(origin.stats().sources().is_empty(), "traffic reached the origin anyway");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bypassed_host_goes_direct_and_every_other_host_still_goes_through_the_proxy() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * KIB as usize))).await.unwrap();
    // A proxy that cannot be reached: anything sent to it fails.
    let h = Harness::start().await;
    // One attempt: what is under test is the route, not retries.
    h.core.set_retry_policy(voltget_app_api::RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    h.use_proxy(ProxyKind::Http, dead_port().await, None).await;
    h.core.set_proxy_bypass(vec!["127.0.0.0/8".into(), " *.corp.example ".into()]).await.unwrap();

    // The bypassed address is fetched directly.
    let id = h.add(origin.file_url(), "bypassed.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));

    // The same server by name is not on the list: the proxy is required, and
    // it being unreachable fails the download rather than going direct.
    let before: u64 = origin.stats().sources().values().sum();
    let id = h.add(format!("http://localhost:{}/file", origin.addr().port()), "not-bypassed.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Failed);
    let after: u64 = origin.stats().sources().values().sum();
    assert_eq!(after, before, "a host off the list went direct");

    // `<local>` covers plain names such as localhost.
    h.core.set_proxy_bypass(vec!["<local>".into()]).await.unwrap();
    let id = h.add(format!("http://localhost:{}/file", origin.addr().port()), "local.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
}

#[tokio::test]
async fn the_bypass_list_is_validated_needs_a_proxy_and_survives_changing_the_proxy() {
    let h = Harness::start().await;
    assert!(h.core.set_proxy_bypass(vec!["intranet".into()]).await.is_err(), "no proxy, nothing to bypass");
    h.use_proxy(ProxyKind::Http, 3128, None).await;
    let long = "a".repeat(254);
    for bad in ["has space.example", "semi;colon", "quote\"d", long.as_str()] {
        assert!(h.core.set_proxy_bypass(vec![bad.to_string()]).await.is_err(), "{bad} was accepted");
    }
    assert!(h.core.set_proxy_bypass((0..201).map(|i| format!("h{i}.example")).collect()).await.is_err());
    h.core.set_proxy_bypass(vec!["Intranet.Example".into(), "10.0.0.0/8".into(), "<local>".into()]).await.unwrap();
    h.use_proxy(ProxyKind::Socks5, 1080, None).await;
    let saved = h.core.settings().await.proxy.unwrap();
    assert_eq!(saved.bypass, vec!["intranet.example", "10.0.0.0/8", "<local>"]);
    assert_eq!(saved.kind, ProxyKind::Socks5);
}

/// GUI-078: choosing "No proxy" keeps the "Connect directly to" list rather
/// than deleting it, unused (everything is direct), and the next proxy takes
/// it back: off then on restores it, across a restart too. The proxy's
/// address and sealed password are not kept, and a kept list that is not a
/// valid one is dropped when the store is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_proxy_keeps_the_bypass_list_for_the_next_proxy_and_goes_direct_meanwhile() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(KIB as usize))).await.unwrap();
    let h = Harness::start().await;
    h.use_proxy(ProxyKind::Http, 3128, Some(("alice", "secret"))).await;
    h.core.set_proxy_bypass(vec!["Intranet.Example".into(), "10.0.0.0/8".into(), "<local>".into()]).await.unwrap();
    assert!(h.core.settings().await.proxy.unwrap().has_password);

    // Off: no proxy, the list kept, nothing sealed kept.
    h.core.set_proxy(None).await.unwrap();
    let s = h.core.settings().await;
    assert!(s.proxy.is_none());
    assert_eq!(s.proxy_bypass_kept, vec!["intranet.example", "10.0.0.0/8", "<local>"]);
    // Kept, never used: with no proxy a connection is direct.
    let t = h.core.test_proxy(Some(origin.file_url())).await.unwrap();
    assert!(t.ok, "{t:?}");
    assert_eq!(t.via, None);
    // Editing it needs a proxy, as before.
    assert!(h.core.set_proxy_bypass(vec!["other.example".into()]).await.is_err());

    // It survives a restart while off.
    h.core.shutdown().await.unwrap();
    let start = || {
        let mut cfg = CoreConfig::new(h.dir.join("state"), h.dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.schedule_ticks = false;
        VoltGetCore::start(cfg)
    };
    let core = start().await.unwrap();
    assert_eq!(core.settings().await.proxy_bypass_kept, vec!["intranet.example", "10.0.0.0/8", "<local>"]);
    let store = h.dir.join("state").join("voltget-jobs.json");
    let on_disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    assert!(on_disk["proxy_secret"].is_null(), "the proxy password was kept with the proxy off");

    // On again (another proxy, even): the list comes back as the proxy's own,
    // and nothing is kept beside it. The old password is not.
    core.set_proxy(Some(ProxyInput {
        kind: ProxyKind::Socks5,
        host: "127.0.0.1".into(),
        port: 1080,
        username: Some("alice".into()),
        password: None,
        windows_sign_in: false,
        plain_http_via_get: false,
    }))
    .await
    .unwrap();
    let s = core.settings().await;
    let p = s.proxy.expect("a proxy");
    assert_eq!(p.bypass, vec!["intranet.example", "10.0.0.0/8", "<local>"]);
    assert!(!p.has_password, "a password came back with the proxy");
    assert!(s.proxy_bypass_kept.is_empty());
    core.shutdown().await.unwrap();

    // A kept list nobody could have saved (hand-edited, or a proxy beside it)
    // is dropped when the store is read.
    let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    json["settings"]["proxy"] = serde_json::Value::Null;
    json["settings"]["proxy_bypass_kept"] = serde_json::json!(["has space.example"]);
    std::fs::write(&store, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    let core = start().await.unwrap();
    assert!(core.settings().await.proxy_bypass_kept.is_empty(), "an invalid kept list was loaded");
    core.shutdown().await.unwrap();
    let mut json: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    json["settings"]["proxy"] = serde_json::json!({ "kind": "http", "host": "127.0.0.1", "port": 3128 });
    json["settings"]["proxy_bypass_kept"] = serde_json::json!(["kept.example"]);
    std::fs::write(&store, serde_json::to_vec_pretty(&json).unwrap()).unwrap();
    let core = start().await.unwrap();
    let s = core.settings().await;
    assert!(s.proxy.is_some() && s.proxy_bypass_kept.is_empty(), "a kept list beside a proxy");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn testing_the_proxy_connects_through_it_and_reports_failures_without_the_password() {
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(KIB as usize))).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, Some(("alice", "right"))).await.unwrap();
    let h = Harness::start().await;
    let target = Some(origin.file_url());

    // No proxy: a direct connection.
    let t = h.core.test_proxy(target.clone()).await.unwrap();
    assert!(t.ok, "{t:?}");
    assert_eq!(t.via, None);

    h.use_proxy(ProxyKind::Http, proxy.port(), Some(("alice", "right"))).await;
    let t = h.core.test_proxy(target.clone()).await.unwrap();
    assert!(t.ok, "{t:?}");
    assert_eq!(t.via, Some(format!("127.0.0.1:{}", proxy.port())));
    assert!(tunnels(&proxy) >= 1, "the test went around the proxy");

    h.use_proxy(ProxyKind::Http, proxy.port(), Some(("alice", "wr0ng-secret"))).await;
    let t = h.core.test_proxy(target.clone()).await.unwrap();
    assert!(!t.ok);
    let message = t.message.unwrap();
    assert!(!message.contains("wr0ng-secret"), "{message}");

    h.use_proxy(ProxyKind::Http, dead_port().await, None).await;
    let t = h.core.test_proxy(target.clone()).await.unwrap();
    assert!(!t.ok && t.message.is_some(), "{t:?}");

    assert!(h.core.test_proxy(Some("gopher://h/".into())).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_windows_setting_follows_what_windows_says() {
    use voltget_core::net::system_proxy::{windows_proxy_for, SystemProxy};
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(128 * KIB as usize))).await.unwrap();
    let h = Harness::start().await;
    // Reading Windows' settings never fails and changes nothing.
    let imported = h.core.windows_proxy().await.unwrap();
    assert_eq!(imported.host.is_some(), imported.port.is_some());
    assert!(h.core.settings().await.proxy.is_none());
    h.core
        .set_proxy(Some(ProxyInput { kind: ProxyKind::System, host: "ignored".into(), port: 1, username: Some("x".into()), password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    let saved = h.core.settings().await.proxy.unwrap();
    assert_eq!((saved.kind, saved.host.as_str(), saved.port, saved.username.as_deref()), (ProxyKind::System, "", 0, None));

    // This machine's own answer for the test address decides the route.
    let url = origin.file_url();
    let expected = windows_proxy_for(&url);
    let t = h.core.test_proxy(Some(url.clone())).await.unwrap();
    match expected {
        Ok((list, _)) if list.first().is_none_or(|p| *p == SystemProxy::Direct) => {
            assert!(t.ok, "{t:?}");
            assert_eq!(t.via, None);
            let id = h.add(url, "system-direct.bin").await;
            let done = h.wait_terminal(id, Duration::from_secs(30)).await;
            assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
        }
        Ok((_, bypass)) => {
            eprintln!("this machine sends 127.0.0.1 through a proxy (bypass {bypass:?}); route checked only: {t:?}");
        }
        Err(e) => {
            // A configured PAC script that fails is an error, never direct.
            assert!(!t.ok && t.message.is_some(), "{e}: {t:?}");
        }
    }
}

// ── "follow Windows", host by host (NET-D4) ───────────────────────────────

/// A Core set to "follow Windows", with a stand-in for Windows' answer
/// (Windows' own settings are never touched): `localhost` goes through
/// `proxy_port`, every other host directly.
async fn following_windows(proxy_port: u16) -> Harness {
    use voltget_core::net::system_proxy::SystemProxy;
    let h = Harness::start_with(move |cfg| {
        cfg.system_proxy_lookup = Some(std::sync::Arc::new(move |url: &str| {
            let host = url.split("://").nth(1).and_then(|r| r.split([':', '/']).next()).unwrap_or_default();
            Ok(if host.eq_ignore_ascii_case("localhost") {
                (vec![SystemProxy::Proxy { host: "127.0.0.1".into(), port: proxy_port, socks: false }], Vec::new())
            } else {
                (Vec::new(), Vec::new())
            })
        }));
    })
    .await;
    h.core
        .set_proxy(Some(ProxyInput { kind: ProxyKind::System, host: String::new(), port: 0, username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    h
}

/// Windows says the first address goes directly and the one it redirects to
/// through the proxy: the redirect goes through the proxy. Before, Windows
/// was asked about the first address only and every host the download
/// reached went the same way, so the second host was reached directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn following_windows_a_redirect_to_a_proxied_host_goes_through_the_proxy() {
    let target = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * KIB as usize))).await.unwrap();
    let mut first = Behaviour::serving(Vec::new());
    first.redirect_to = Some((302, format!("http://localhost:{}/file", target.addr().port())));
    let first = TestOrigin::start(first).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    let h = following_windows(proxy.port()).await;

    let id = h.add(first.url("/redirect-to"), "redirected-into-the-proxy.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(target.body().as_ref()));
    let asked = targets(&proxy);
    assert!(asked.contains(&format!("localhost:{}", target.addr().port())), "the redirect went around the proxy: {asked:?}");
    assert!(!asked.iter().any(|t| t.ends_with(&format!(":{}", first.addr().port()))), "the direct host went through the proxy: {asked:?}");
}

/// The reverse: the first address through the proxy, the one it redirects
/// to directly — not to the proxy, which is how an intranet address would
/// reach an outside proxy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn following_windows_a_redirect_to_a_direct_host_does_not_go_to_the_proxy() {
    let target = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * KIB as usize))).await.unwrap();
    let mut first = Behaviour::serving(Vec::new());
    first.redirect_to = Some((302, format!("http://127.0.0.1:{}/file", target.addr().port())));
    let first = TestOrigin::start(first).await.unwrap();
    let proxy = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    let h = following_windows(proxy.port()).await;

    let id = h.add(format!("http://localhost:{}/redirect-to", first.addr().port()), "redirected-out-of-the-proxy.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(target.body().as_ref()));
    let asked = targets(&proxy);
    assert!(asked.contains(&format!("localhost:{}", first.addr().port())), "the proxied host went around the proxy: {asked:?}");
    assert!(!asked.iter().any(|t| t.ends_with(&format!(":{}", target.addr().port()))), "the direct host was sent to the proxy: {asked:?}");
}

// ── Windows sign-in to a proxy (ENG-052) ───────────────────────────────────

fn ntlm_proxy_input(port: u16, windows_sign_in: bool, kind: ProxyKind) -> ProxyInput {
    ProxyInput { kind, host: "127.0.0.1".into(), port, username: None, password: None, windows_sign_in, plain_http_via_get: false }
}

/// Off Windows there is no Windows logon to answer with: the permission is
/// not kept, and the proxy is sent nothing.
#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_windows_sign_in_is_never_kept_off_windows() {
    let h = Harness::start().await;
    h.core.set_proxy(Some(ntlm_proxy_input(9, true, ProxyKind::Http))).await.unwrap();
    assert!(h.core.settings().await.proxy.is_some_and(|p| !p.windows_sign_in));
}

/// An NTLM proxy is answered with the user's Windows logon only once the
/// user has allowed it for the proxy they entered. Before that the download
/// waits for a sign-in and nothing of the user's reaches the proxy; "follow
/// Windows" and SOCKS never keep the permission.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_windows_sign_in_proxy_is_answered_only_once_the_user_allows_it() {
    use voltget_testserver::proxy::ProxyAuthMode;
    use voltget_testserver::windows_auth::{WindowsAuth, WindowsScheme};
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(512 * KIB as usize))).await.unwrap();
    let proxy = TestProxy::start_authenticating(ProxyAuthMode::Windows(WindowsAuth::new(WindowsScheme::Ntlm))).await.unwrap();
    let h = Harness::start().await;

    h.core.set_proxy(Some(ntlm_proxy_input(proxy.port(), false, ProxyKind::Http))).await.unwrap();
    let id = h.add(origin.file_url(), "ntlm.bin").await;
    let waiting = h.wait_for_login(id, Duration::from_secs(30)).await;
    assert_eq!(waiting.error.map(|e| e.kind), Some(DownloadErrorKind::AuthRequired));
    assert!(proxy.stats.auth_schemes.lock().unwrap().is_empty(), "the logon went to a proxy not allowed it");

    h.core.set_proxy(Some(ntlm_proxy_input(proxy.port(), true, ProxyKind::Http))).await.unwrap();
    assert!(h.core.settings().await.proxy.is_some_and(|p| p.windows_sign_in));
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));
    assert!(proxy.stats.windows.authenticated() >= 1, "Windows accepted the logon");

    // Never for a proxy Windows or a PAC script names, nor for SOCKS.
    h.core.set_proxy(Some(ntlm_proxy_input(0, true, ProxyKind::System))).await.unwrap();
    assert!(h.core.settings().await.proxy.is_some_and(|p| !p.windows_sign_in));
    h.core.set_proxy(Some(ntlm_proxy_input(1080, true, ProxyKind::Socks5))).await.unwrap();
    assert!(h.core.settings().await.proxy.is_some_and(|p| !p.windows_sign_in));
}

// ── a PAC list, in order (ENG-053) ─────────────────────────────────────────

/// "Follow Windows" with a PAC list for every host: the first proxy is dead,
/// so the next entry carries the download, as browsers do.
async fn following_a_pac_list(list: Vec<voltget_core::net::system_proxy::SystemProxy>) -> Harness {
    let h = Harness::start_with(move |cfg| {
        cfg.system_proxy_lookup = Some(std::sync::Arc::new(move |_: &str| Ok((list.clone(), Vec::new()))));
    })
    .await;
    h.core
        .set_proxy(Some(ProxyInput { kind: ProxyKind::System, host: String::new(), port: 0, username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    h
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pac_list_fails_over_to_its_next_proxy_and_to_direct_where_it_says_so() {
    use voltget_core::net::system_proxy::SystemProxy;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * KIB as usize))).await.unwrap();
    let live = TestProxy::start(TestProxyKind::Http, None).await.unwrap();
    let entry = |port| SystemProxy::Proxy { host: "127.0.0.1".into(), port, socks: false };

    // PROXY dead; PROXY live
    let h = following_a_pac_list(vec![entry(dead_port().await), entry(live.port())]).await;
    let id = h.add(origin.file_url(), "pac-second.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(origin.body().as_ref()));
    assert!(tunnels(&live) >= 1, "the second entry carried it");

    // PROXY dead; DIRECT: the script allows it, so it goes direct.
    let h = following_a_pac_list(vec![entry(dead_port().await), SystemProxy::Direct]).await;
    let id = h.add(origin.file_url(), "pac-direct.bin").await;
    let done = h.wait_terminal(id, Duration::from_secs(30)).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);

    // PROXY dead alone: never direct.
    let tunnels_before = tunnels(&live);
    let h = following_a_pac_list(vec![entry(dead_port().await)]).await;
    let id = h.add(origin.file_url(), "pac-dead.bin").await;
    h.wait_for(id, Duration::from_secs(30), "the dead proxy's failure", |s| s.error.is_some()).await;
    assert_ne!(h.state(id).await.state, DownloadState::Completed, "went around a proxy the list did not let go direct");
    assert_eq!(tunnels(&live), tunnels_before);
}

/// ENG-053: sending plain HTTP to a proxy as it is (no tunnel) is the user's
/// choice for a proxy they entered: kept for HTTP and HTTPS proxies, never
/// for "follow Windows" or SOCKS.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_plain_http_without_a_tunnel_permission_is_kept_only_for_an_http_proxy() {
    let h = Harness::start().await;
    for (kind, port, kept) in [(ProxyKind::Http, 3128, true), (ProxyKind::Https, 3129, true), (ProxyKind::System, 0, false), (ProxyKind::Socks5, 1080, false)] {
        h.core
            .set_proxy(Some(ProxyInput { kind, host: "127.0.0.1".into(), port, username: None, password: None, windows_sign_in: false, plain_http_via_get: true }))
            .await
            .unwrap();
        assert_eq!(h.core.settings().await.proxy.map(|p| p.plain_http_via_get), Some(kept), "{kind:?}");
    }
}
