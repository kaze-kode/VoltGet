// SPDX-License-Identifier: AGPL-3.0-only
//! Preflight, reuse only. The Add dialog's probe of an address leaves its
//! connection open for the download that address may become: the download
//! is prepared over it, revalidated without DNS, TCP or TLS. Nothing more is
//! fetched before the user confirms, and what the probe kept is let go when
//! the dialog calls it off, when a download takes it, or soon after in any
//! case.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(934),
        ipv6_if_index: 934,
        name: "Ethernet".into(),
        description: "synthetic loopback adapter".into(),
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

/// Fetching ahead is the user's choice since RC2 issue 12 (off unless turned
/// on): these tests are of what it does once they made it.
async fn consented(core: VoltGetCore) -> VoltGetCore {
    core.set_predownload(true).await.unwrap();
    core
}

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    /// `idle`: how long the clients keep an unused connection, which is how
    /// long a probe's is kept for a download.
    async fn start(idle: Option<Duration>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-preflight-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        if let Some(idle) = idle {
            cfg.session.client.idle_timeout = idle;
        }
        Self { core: consented(VoltGetCore::start(cfg).await.unwrap()).await, dir }
    }

    async fn finish(&self, id: DownloadId) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let s = self.core.get_download(id).await.unwrap().summary;
            if s.state == DownloadState::Completed {
                return;
            }
            assert!(Instant::now() < deadline, "never finished; is {:?} ({:?})", s.state, s.error);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

/// The connections the origin was asked its probes over, in order: the first
/// byte alone (`bytes=0-0`, the dialog's and a preparation over its
/// connection), or since c12 the file from its first byte (`bytes=0-`, a
/// preparation's own, whose answer is the download's first request).
fn probe_connections(origin: &TestOrigin) -> Vec<u64> {
    let mut asked: Vec<_> = origin.stats().requests().into_iter().filter(|r| matches!(r.range.as_deref(), Some("bytes=0-0" | "bytes=0-"))).collect();
    asked.sort_by_key(|r| r.arrived);
    asked.into_iter().map(|r| r.conn).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_of_the_address_the_dialog_probed_goes_over_its_connection() {
    let h = Harness::start(None).await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    let info = h.core.probe_url(&origin.file_url()).await.unwrap();
    assert_eq!(info.size, Some(256 * 1024));
    assert_eq!(h.core.probes_kept(), 1, "the probe's connection is kept for the download");

    // A download that asks otherwise than the dialog did is asked again,
    // over the dialog's connection (one that asks the same uses the
    // dialog's answer as it is: ENG-019, below).
    let id = h.core.create_download(asking_again(origin.file_url())).await.unwrap();
    h.finish(id).await;
    let conns = probe_connections(&origin);
    assert_eq!(conns.len(), 2, "revalidated when the download started: {conns:?}");
    assert_eq!(conns[0], conns[1], "over the dialog probe's connection");
    assert_eq!(h.core.probes_kept(), 0, "taken by the download");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_probe_the_dialog_called_off_keeps_nothing() {
    let h = Harness::start(None).await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    h.core.probe_url(&origin.file_url()).await.unwrap();
    assert_eq!(h.core.probes_kept(), 1);
    h.core.release_probe(&origin.file_url());
    assert_eq!(h.core.probes_kept(), 0, "let go when the dialog closed");

    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    h.finish(id).await;
    let conns = probe_connections(&origin);
    assert_eq!(conns.len(), 2);
    assert_ne!(conns[0], conns[1], "the released connection was not used");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_probe_called_off_while_it_runs_stops_and_keeps_nothing() {
    let h = Harness::start(None).await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(64 * 1024));
    b.response_delay = Some(Duration::from_secs(10));
    let origin = TestOrigin::start(b).await.unwrap();
    let url = origin.file_url();

    let release = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        h.core.release_probe(&url);
        Instant::now()
    };
    let (answer, called_off) = tokio::join!(tokio::time::timeout(Duration::from_secs(3), h.core.probe_url(&url)), release);
    let answer = answer.expect("stopped at once");
    assert!(answer.is_err(), "a called-off probe answers nothing");
    assert!(called_off.elapsed() < Duration::from_secs(1), "not left to its own timeouts: {:?}", called_off.elapsed());
    assert_eq!(h.core.probes_kept(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_probe_kept_is_let_go_once_its_connection_would_idle_out() {
    let h = Harness::start(Some(Duration::from_millis(400))).await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    h.core.probe_url(&origin.file_url()).await.unwrap();
    assert_eq!(h.core.probes_kept(), 1);
    let deadline = Instant::now() + Duration::from_secs(3);
    while h.core.probes_kept() > 0 {
        assert!(Instant::now() < deadline, "still kept long after the idle timeout");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ── V1 preflight (ENG-017–020, GUI-006/014/015/017; tests PB-1..PB-4, PB-10) ──
//
// The dialog's probe now asks with the browser's request, counts against the
// origin's connection cap, keeps its answer for a download that asks the same,
// and fetches the first bytes of a file while the dialog is open (bounded,
// memory only, owner-approved). These tests hold each of those to the
// preservation contract: nothing written or listed before the user confirms,
// nothing kept after the dialog closes, and no byte spliced from another
// version of the file.

const MIB: usize = 1024 * 1024;

impl Harness {
    async fn start_with(f: impl FnOnce(&mut CoreConfig)) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "voltget-preflight-v1-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("downloads")).unwrap();
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
        f(&mut cfg);
        Self { core: consented(VoltGetCore::start(cfg).await.unwrap()).await, dir }
    }

    /// Completed or failed, whichever comes; the summary.
    async fn settle(&self, id: DownloadId) -> voltget_app_api::DownloadSummary {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let s = self.core.get_download(id).await.unwrap().summary;
            if matches!(s.state, DownloadState::Completed | DownloadState::Failed) {
                return s;
            }
            assert!(Instant::now() < deadline, "never settled; is {:?}", s.state);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn nothing_written(&self) -> bool {
        std::fs::read_dir(self.dir.join("downloads")).unwrap().next().is_none()
    }

    async fn until_prefetched(&self, want: u64) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.core.prefetched_bytes() != want {
            assert!(Instant::now() < deadline, "prefetched {} of {want}", self.core.prefetched_bytes());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn served(origin: &TestOrigin) -> u64 {
    origin.stats().body_bytes_sent.load(std::sync::atomic::Ordering::Relaxed)
}

/// Requests for ranges starting below `below`, excluding the probes.
fn early_ranges(origin: &TestOrigin, below: u64) -> Vec<(u64, u64)> {
    origin.stats().spans().into_iter().filter(|s| s.start < below && s.end > 1).map(|s| (s.start, s.end)).collect()
}

/// A request that differs from the dialog's, so the download asks again over
/// the dialog's connection rather than using its answer.
fn asking_again(url: String) -> CreateDownloadRequest {
    let mut req = CreateDownloadRequest::new(url, "");
    req.referer = Some("https://another.example/page".into());
    req
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pb1_a_closed_dialog_leaves_no_file_no_entry_and_no_prefetched_bytes() {
    let h = Harness::start(None).await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(16 * MIB))).await.unwrap();
    h.core.probe_url(&origin.file_url()).await.unwrap();
    h.until_prefetched(4 * MIB as u64).await;
    assert!(h.nothing_written(), "nothing on disk while the dialog is open");
    assert!(h.core.list_downloads().await.is_empty(), "no entry before the user confirms");
    assert_eq!(served(&origin), 1 + 4 * MIB as u64, "the probe's byte and the bounded prefetch, nothing more");
    h.core.release_probe(&origin.file_url());
    assert_eq!(h.core.prefetched_bytes(), 0, "the prefetched bytes are dropped when the dialog closes");
    assert_eq!(h.core.probes_kept(), 0);
    assert!(h.nothing_written());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eng017_a_confirmed_download_starts_with_the_prefetched_bytes_and_asks_once() {
    let h = Harness::start(None).await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(16 * MIB))).await.unwrap();
    h.core.probe_url(&origin.file_url()).await.unwrap();
    h.until_prefetched(4 * MIB as u64).await;
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    h.finish(id).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref(), "exact file");
    // The prefetched start was never asked for again, but for the 16 KiB
    // before the boundary the download went on from, once (B-28's witness).
    let early = early_ranges(&origin, 4 * MIB as u64);
    assert_eq!(early.first(), Some(&(0, 4 * MIB as u64)), "the prefetch: {early:?}");
    let (again, _) = voltget_testserver::without_resume_witnesses(&early[1..], &[(0, 4 * MIB as u64)], 16 * MIB as u64).unwrap_or_else(|e| panic!("{e}"));
    assert!(again.iter().all(|(s, _)| *s >= 4 * MIB as u64), "the prefetched start was never asked for again: {early:?}");
    assert_eq!(probe_connections(&origin).len(), 1, "the dialog's answer was used: the download did not probe again (ENG-019)");
    assert_eq!(h.core.prefetched_bytes(), 0);
    assert_eq!(h.core.probes_kept(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eng017_nothing_is_prefetched_on_a_metered_link_without_a_version_or_when_turned_off() {
    let metered = Harness::start_with(|c| c.interfaces = InterfaceSource::Fixed(vec![NetInterface { metered_hint: MeteredHint::LikelyMetered, ..adapter() }])).await;
    let mut unversioned = Behaviour::serving(Behaviour::pseudo_random(8 * MIB));
    unversioned.etag = None;
    unversioned.last_modified = None;
    let plain = Harness::start(None).await;
    let off = Harness::start_with(|c| c.preflight_prefetch = 0).await;
    for (h, b, what) in [
        (&metered, Behaviour::serving(Behaviour::pseudo_random(8 * MIB)), "a metered link"),
        (&plain, unversioned, "a file without a version"),
        (&off, Behaviour::serving(Behaviour::pseudo_random(8 * MIB)), "prefetch turned off"),
    ] {
        let origin = TestOrigin::start(b).await.unwrap();
        h.core.probe_url(&origin.file_url()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(h.core.prefetched_bytes(), 0, "{what}");
        assert_eq!(served(&origin), 1, "{what}: the probe's byte only");
        h.core.release_probe(&origin.file_url());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eng017_a_file_that_changed_since_the_prefetch_is_never_spliced() {
    for same_request in [false, true] {
        let h = Harness::start(None).await;
        let v1 = Behaviour::pseudo_random(8 * MIB);
        let origin = TestOrigin::start(Behaviour::serving(v1.clone())).await.unwrap();
        h.core.probe_url(&origin.file_url()).await.unwrap();
        h.until_prefetched(4 * MIB as u64).await;
        let v2: Vec<u8> = v1.iter().map(|b| b ^ 0x5a).collect();
        origin.set(|b| {
            b.body = v2.clone().into();
            b.etag = Some("\"v2\"".into());
        });
        let req = if same_request { CreateDownloadRequest::new(origin.file_url(), "") } else { asking_again(origin.file_url()) };
        let id = h.core.create_download(req).await.unwrap();
        let s = h.settle(id).await;
        if s.state == DownloadState::Completed {
            assert!(std::fs::read(&s.destination).unwrap() == v2, "same request {same_request}: the new version, whole");
        } else {
            // Prepared from the dialog's answer (v1), the download meets v2
            // and stops rather than join the two.
            assert!(same_request, "asked again, it finds v2 and finishes: {:?}", s.error);
            let part = voltget_core::partial::part_path(std::path::Path::new(&s.destination));
            if let Ok(bytes) = std::fs::read(&part) {
                assert!(bytes.len() <= v1.len());
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pb8_an_origin_sending_the_probes_byte_after_its_headers_still_lends_its_connection_to_the_download() {
    // W2 real-app finding (GUI-016 PB-8, on a Node origin): headers first, the one byte of the `bytes=0-0` answer
    // in a packet of its own, as most servers send them. The probe dropped that body unread, so hyper could not
    // reuse the connection and the download opened another one. The in-process origin's single packet hid it.
    let h = Harness::start(None).await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(256 * 1024));
    b.pause_sources = vec![("127.0.0.1".parse().unwrap(), 0, Duration::from_millis(200))];
    let origin = TestOrigin::start(b).await.unwrap();
    h.core.probe_url(&origin.file_url()).await.unwrap();
    let id = h.core.create_download(asking_again(origin.file_url())).await.unwrap();
    h.finish(id).await;
    let conns = probe_connections(&origin);
    assert_eq!(conns.len(), 2, "revalidated: {conns:?}");
    assert_eq!(conns[0], conns[1], "over the dialog probe's connection, its byte having come after the headers");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pb2_with_http3_on_the_download_still_uses_the_probes_connection() {
    let h = Harness::start(None).await;
    h.core.set_http3(true).await.unwrap();
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    h.core.probe_url(&origin.file_url()).await.unwrap();
    let id = h.core.create_download(asking_again(origin.file_url())).await.unwrap();
    h.finish(id).await;
    let conns = probe_connections(&origin);
    assert_eq!(conns.len(), 2, "revalidated: {conns:?}");
    assert_eq!(conns[0], conns[1], "over the dialog probe's connection, HTTP/3 on (ENG-018)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pb3_following_windows_the_download_still_uses_the_probes_connection() {
    let h = Harness::start_with(|c| c.system_proxy_lookup = Some(std::sync::Arc::new(|_: &str| Ok((Vec::new(), Vec::new()))))).await;
    h.core
        .set_proxy(Some(voltget_app_api::ProxyInput { kind: voltget_app_api::ProxyKind::System, host: String::new(), port: 0, username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    h.core.probe_url(&origin.file_url()).await.unwrap();
    let id = h.core.create_download(asking_again(origin.file_url())).await.unwrap();
    h.finish(id).await;
    let conns = probe_connections(&origin);
    assert_eq!(conns.len(), 2, "revalidated: {conns:?}");
    assert_eq!(conns[0], conns[1], "over the dialog probe's connection, following Windows (GUI-015)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pb4_a_call_off_while_the_probe_is_set_up_keeps_nothing() {
    // Windows takes 600 ms to say "direct": the call-off comes while the
    // probe's clients are being made, before it has asked anything.
    let h = Harness::start_with(|c| {
        c.system_proxy_lookup = Some(std::sync::Arc::new(|_: &str| {
            std::thread::sleep(Duration::from_millis(600));
            Ok((Vec::new(), Vec::new()))
        }))
    })
    .await;
    h.core
        .set_proxy(Some(voltget_app_api::ProxyInput { kind: voltget_app_api::ProxyKind::System, host: String::new(), port: 0, username: None, password: None, windows_sign_in: false, plain_http_via_get: false }))
        .await
        .unwrap();
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(64 * 1024))).await.unwrap();
    let url = origin.file_url();
    let release = async {
        tokio::time::sleep(Duration::from_millis(150)).await;
        h.core.release_probe(&url);
    };
    let (answer, ()) = tokio::join!(h.core.probe_url(&url), release);
    assert!(answer.is_err(), "a probe called off before it asked answers nothing");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(h.core.probes_kept(), 0, "nothing kept after the call-off (GUI-017)");
    assert_eq!(h.core.prefetched_bytes(), 0);
}

/// PB-6 (GUI-016): Download Later, started after the probe's connection would
/// have gone idle: nothing of the dialog is kept by then, and the start
/// prepares afresh (its own probe, on a new connection). The file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pb6_download_later_started_after_the_idle_time_prepares_afresh() {
    let h = Harness::start(Some(Duration::from_millis(400))).await;
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    h.core.probe_url(&origin.file_url()).await.unwrap();
    let mut later = CreateDownloadRequest::new(origin.file_url(), "");
    later.start_immediately = false;
    let id = h.core.create_download(later).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while h.core.probes_kept() > 0 {
        assert!(Instant::now() < deadline, "the dialog's probe was kept past the idle time");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h.core.prefetched_bytes(), 0);
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.core.start_download(id).await.unwrap();
    h.finish(id).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref(), "exact file");
    let conns = probe_connections(&origin);
    assert_eq!(conns.len(), 2, "the start probed again: {conns:?}");
    assert_ne!(conns[0], conns[1], "on a new connection, not the idle one");
    assert_eq!(h.core.probes_kept(), 0);
}

/// PB-7 (GUI-016): the dialog's probe is told to wait (429, `Retry-After: 2`):
/// the download confirmed straight after sends nothing before that wait is
/// over, and then completes exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pb7_a_probe_told_to_wait_holds_the_downloads_first_request() {
    let h = Harness::start(None).await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(256 * 1024));
    b.status_for_requests = Some((1..2, 429));
    b.retry_after_secs = Some(2);
    let origin = TestOrigin::start(b).await.unwrap();
    // The probe is dropped half a second after it was answered, not after it
    // was begun: on a busy machine it was dropped before the answer, and the
    // download's request was sent by an engine that nothing had told to wait.
    let url = origin.file_url();
    let answered = async {
        while origin.stats().requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    tokio::select! {
        _ = h.core.probe_url(&url) => {}
        _ = tokio::time::timeout(Duration::from_secs(20), answered) => {}
    }
    let id = h.core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    h.finish(id).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref(), "exact file");
    let requests = origin.stats().requests();
    assert_eq!(requests[0].status, 429, "{:?}", requests.iter().map(|r| r.status).collect::<Vec<_>>());
    let told = requests[0].answered;
    for r in &requests[1..] {
        let after = r.arrived.saturating_duration_since(told);
        assert!(after >= Duration::from_millis(1900), "a request {after:?} after being told to wait 2 s");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pb10_a_signed_in_link_is_probed_with_the_browsers_request() {
    let mut b = Behaviour::serving(Behaviour::pseudo_random(300 * 1024));
    b.require_cookie = Some("sid=SECRET".into());
    b.content_disposition = Some("attachment; filename=\"report.pdf\"".into());
    let origin = TestOrigin::start(b).await.unwrap();
    let h = Harness::start(None).await;
    assert!(h.core.probe_url(&origin.file_url()).await.is_err(), "without the browser's cookie the site refuses");
    let browser = voltget_app_api::ProbeContext { cookie: Some("sid=SECRET".into()), referrer: Some("https://site.example/files".into()), user_agent: Some("Mozilla/5.0 Test".into()) };
    let info = h.core.probe_url_in(&origin.file_url(), &browser).await.expect("probed as the browser would ask");
    assert_eq!((info.file_name.as_str(), info.size), ("report.pdf", Some(300 * 1024)));
    // The download the dialog creates asks the same: prepared from that answer.
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.cookie = browser.cookie.clone();
    req.referer = browser.referrer.clone();
    req.user_agent = browser.user_agent.clone();
    let id = h.core.create_download(req).await.unwrap();
    h.finish(id).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref());
    assert!(format!("{browser:?}").contains("<redacted>") && !format!("{browser:?}").contains("SECRET"), "the cookie never reaches a log");
}

/// ENG-017: no extra requests to an origin that holds this address off. The
/// dialog's probe is answered while another request to the same origin has
/// just been told to wait 30 s (429 with `Retry-After`): the prefetch is never
/// sent. The origin sees the probe's one request for the file and no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eng017_nothing_is_prefetched_from_an_origin_that_asked_to_wait() {
    let h = Harness::start(None).await;
    let mut file = voltget_testserver::Route::new("/slow.bin", "application/octet-stream", Behaviour::pseudo_random(8 * MIB));
    file.delay = Some(Duration::from_millis(800));
    file.headers = vec![("etag".into(), "\"v1\"".into()), ("accept-ranges".into(), "bytes".into())];
    let mut busy = voltget_testserver::Route::new("/busy", "text/plain", "slow down");
    busy.status = 429;
    busy.headers = vec![("retry-after".into(), "30".into())];
    let mut b = Behaviour::serving(Behaviour::pseudo_random(1024));
    b.routes = vec![file, busy];
    let origin = TestOrigin::start(b).await.unwrap();
    let url = origin.url("/slow.bin");
    let told = async {
        // While the probe's answer is on its way: another request to the
        // origin is told to wait. What follows it is not this test's.
        tokio::time::sleep(Duration::from_millis(250)).await;
        let _ = tokio::time::timeout(Duration::from_millis(400), h.core.probe_url(&origin.url("/busy"))).await;
        assert_eq!(origin.stats().path_hits("/busy"), 1, "the origin said to wait");
    };
    let (answer, ()) = tokio::join!(h.core.probe_url(&url), told);
    let info = answer.expect("the probe itself was answered");
    assert_eq!(info.size, Some(8 * MIB as u64));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(h.core.prefetched_bytes(), 0, "prefetched from an origin that asked this address to wait");
    assert_eq!(origin.stats().path_hits("/slow.bin"), 1, "the probe's request, and no other");
    h.core.release_probe(&url);
    assert_eq!(h.core.probes_kept(), 0);
}

/// ENG-020 with the prefetch on (the default 4 MiB): a download is running on
/// the origin's two connections when a dialog probes the same origin and
/// prefetches, and then that dialog's Download Now: the origin never sees
/// more than two at once, and both files are exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eng020_with_the_prefetch_on_the_dialog_still_counts_against_the_cap() {
    let h = Harness::start_with(|c| c.session.limits.per_origin = 2).await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(12 * MIB));
    b.throttle_bps = Some(2_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let first = h.core.create_download(asking_again(origin.file_url())).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.core.get_download(first).await.unwrap().summary.downloaded_bytes < 512 * 1024 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let dialog = origin.url("/file?dialog=1");
    h.core.probe_url(&dialog).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let second = h.core.create_download(CreateDownloadRequest::new(dialog.clone(), "")).await.unwrap();
    for id in [first, second] {
        h.finish(id).await;
        let s = h.core.get_download(id).await.unwrap().summary;
        assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref(), "exact file");
    }
    let peak = origin.stats().peak_flowing();
    assert!(peak <= 2, "the origin saw {peak} connections at once; its cap is 2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eng020_the_dialogs_probe_counts_against_the_origins_connection_cap() {
    let h = Harness::start_with(|c| {
        c.session.limits.per_origin = 2;
        c.preflight_prefetch = 0;
    })
    .await;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(6 * MIB));
    b.throttle_bps = Some(1_000_000);
    let origin = TestOrigin::start(b).await.unwrap();
    let id = h.core.create_download(asking_again(origin.file_url())).await.unwrap();
    // The download is transferring on its two connections; then a dialog
    // asks about the same origin.
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.core.get_download(id).await.unwrap().summary.downloaded_bytes < 512 * 1024 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.core.probe_url(&origin.url("/file?dialog=1")).await.unwrap();
    h.finish(id).await;
    let peak = origin.stats().peak_flowing();
    assert!(peak <= 2, "the origin saw {peak} connections at once; its cap is 2");
}

// W2 real-app finding (GUI-016 PB-8, on a LAN address): every test above probes 127.0.0.1, an address on this
// computer, for which the dialog's probe and the download are allowed the same destinations. For an address
// elsewhere the download is confined (`confine_to_typed_host`) and the probe was not: the download's requests went
// to another pool than the one holding the probe's connection, so it opened a second one, and it asked again what
// the probe had answered (ENG-019), since the two did not ask alike.

/// This machine's private LAN address, with its adapter's interface indexes (Windows pins a connection only to an
/// adapter it has), if it has one; no packet is sent. Unlike 127.0.0.1 it is judged as any other host: a server
/// elsewhere, as the real app's LAN fixture was.
fn lan() -> Option<(std::net::IpAddr, NetInterface)> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) if v4.is_private() => v4,
        _ => return None,
    };
    let real = voltget_core::interfaces::enumerate().ok()?.into_iter().find(|i| i.ipv4.contains(&ip))?;
    Some((ip.into(), NetInterface { id: InterfaceId::new(real.id.if_index), ipv6_if_index: real.ipv6_if_index, ipv4: vec![ip], ..adapter() }))
}

/// A Core on this machine's LAN adapter and an origin on its LAN address; the origin's file URL. `None` (the test
/// skips) without a private LAN address.
async fn elsewhere(f: impl FnOnce(&mut CoreConfig)) -> Option<(Harness, TestOrigin, String)> {
    let Some((ip, nic)) = lan() else {
        eprintln!("skipped: no private LAN address on this machine");
        return None;
    };
    let origin = TestOrigin::start_on(std::net::SocketAddr::new(ip, 0), Behaviour::serving(Behaviour::pseudo_random(256 * 1024))).await.unwrap();
    let h = Harness::start_with(|c| {
        c.interfaces = InterfaceSource::Fixed(vec![nic]);
        c.network_probe = Some(std::sync::Arc::new(|| true));
        f(c)
    })
    .await;
    let url = origin.file_url();
    Some((h, origin, url))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pb8_a_download_of_an_address_elsewhere_is_asked_again_over_the_probes_connection() {
    let Some((h, origin, url)) = elsewhere(|_| {}).await else { return };
    h.core.probe_url(&url).await.unwrap();
    assert_eq!(h.core.probes_kept(), 1);
    let id = h.core.create_download(asking_again(url)).await.unwrap();
    h.finish(id).await;
    let conns = probe_connections(&origin);
    assert_eq!(conns.len(), 2, "revalidated: {conns:?}");
    assert_eq!(conns[0], conns[1], "over the dialog probe's connection, for an address elsewhere");
    assert_eq!(h.core.probes_kept(), 0, "taken by the download");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eng019_a_download_of_an_address_elsewhere_asking_as_the_probe_did_uses_its_answer_and_its_connection() {
    // Without the prefetch, so the download's own first request is the one after the probe's.
    let Some((h, origin, url)) = elsewhere(|c| c.preflight_prefetch = 0).await else { return };
    h.core.probe_url(&url).await.unwrap();
    let id = h.core.create_download(CreateDownloadRequest::new(url, "")).await.unwrap();
    h.finish(id).await;
    let probe = probe_connections(&origin);
    assert_eq!(probe.len(), 1, "the dialog's answer was used as it is, not asked again: {probe:?}");
    let mut spans = origin.stats().spans();
    spans.sort_by_key(|s| s.requested);
    assert!(spans.len() >= 2, "{spans:?}");
    assert_eq!(spans[1].conn, probe[0], "the download's first request rides the dialog probe's connection");
    let s = h.core.get_download(id).await.unwrap().summary;
    assert!(std::fs::read(&s.destination).unwrap() == origin.body().as_ref(), "exact file");
}
