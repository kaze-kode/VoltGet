// SPDX-License-Identifier: AGPL-3.0-only
//! ENG-045 / GUI-120: Refresh Download Address.
//!
//! A download's link stops working part-way (an expiring link: the origin
//! goes away after some bytes). The user gives it a new link for the same
//! file — pasted, or taken from the browser again with the browser's fresh
//! cookie — and the Core checks it as the download would ask it, judges it
//! as it judges a mirror, and only then makes it the download's own: the same
//! file continues from what is on disk, fetching nothing twice, and the file
//! is exact; another file is refused and nothing changes; one that cannot be
//! shown to be the same starts over only when asked.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::sources::Compatibility;
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, ProbeContext, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(947),
        ipv6_if_index: 947,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for refresh tests".into(),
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

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The same file, as an origin serves it: ranges, a strong version tag.
fn serving(body: &bytes::Bytes, etag: Option<&str>) -> Behaviour {
    let mut b = Behaviour::serving(body.clone());
    b.etag = etag.map(str::to_string);
    b.max_range_len = Some(64 * KIB);
    b
}

struct Harness {
    core: VoltGetCore,
    dir: std::path::PathBuf,
}

impl Harness {
    async fn start() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("voltget-refresh-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.session.checkpoint_interval = Duration::from_millis(100);
        cfg.schedule_ticks = false;
        tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
        // One attempt: what is under test is the refresh, not retries.
        let core = VoltGetCore::start(cfg).await.unwrap();
        core.set_retry_policy(voltget_app_api::RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
        Self { core, dir }
    }

    async fn state(&self, id: DownloadId) -> voltget_app_api::DownloadSummary {
        self.core.get_download(id).await.unwrap().summary
    }

    async fn wait_for(&self, id: DownloadId, within: Duration, what: &str, pred: impl Fn(&voltget_app_api::DownloadSummary) -> bool) -> voltget_app_api::DownloadSummary {
        let deadline = Instant::now() + within;
        loop {
            let s = self.state(id).await;
            if pred(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "{what}: state {:?}, {} bytes, {:?}", s.state, s.downloaded_bytes, s.error);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A download whose link stops working after `cut` bytes: it fails with
    /// part of the file on disk.
    async fn expired(&self, body: &bytes::Bytes, etag: Option<&str>, cut: u64) -> (DownloadId, TestOrigin) {
        let mut b = serving(body, etag);
        b.gone_after_bytes = Some(cut);
        b.throttle_bps = Some(4 * MIB);
        let old = TestOrigin::start(b).await.unwrap();
        let mut req = CreateDownloadRequest::new(old.file_url(), "");
        req.file_name = Some("video.bin".into());
        let id = self.core.create_download(req).await.unwrap();
        let s = self.wait_for(id, Duration::from_secs(30), "the link to expire", |s| s.state == DownloadState::Failed).await;
        assert!(s.downloaded_bytes > 0, "nothing was kept before the link expired");
        (id, old)
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.dir);
    }
}

/// The browser's new link needs the browser's fresh cookie: checked with it,
/// it is the same file (same version tag); used, the download continues
/// from what it has, the new origin is asked only for the rest, and the file
/// is exact. Without the cookie the link cannot be checked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_browser_link_with_its_fresh_cookie_continues_the_download_and_fetches_nothing_twice() {
    let body = Behaviour::pseudo_random(3 * MIB as usize);
    let h = Harness::start().await;
    let (id, _old) = h.expired(&body, Some("\"v1\""), MIB).await;
    let kept = h.state(id).await.downloaded_bytes;

    let mut b = serving(&body, Some("\"v1\""));
    b.require_cookie = Some("session=fresh".into());
    let fresh = TestOrigin::start(b).await.unwrap();

    // Pasted, with nothing from the browser: refused by the site.
    let check = h.core.check_refresh(id, &fresh.file_url(), None).await.unwrap();
    assert_eq!(check.compatibility, Compatibility::Unknown, "{check:?}");
    assert!(check.reason.is_some());
    assert!(h.core.apply_refresh(id, false).await.is_err(), "an unchecked link was used");

    let browser = ProbeContext { referrer: Some("https://site.example/watch/1".into()), cookie: Some("session=fresh".into()), user_agent: Some("Browser/1".into()) };
    let check = h.core.check_refresh(id, &fresh.file_url(), Some(browser)).await.unwrap();
    assert_eq!(check.compatibility, Compatibility::SameByValidator, "{check:?}");
    assert_eq!(check.size, Some(3 * MIB));
    let served_before = fresh.stats().bytes_served.load(Ordering::Relaxed);
    h.core.apply_refresh(id, false).await.unwrap();
    let done = h.wait_for(id, Duration::from_secs(60), "completion", |s| s.state.is_terminal()).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(&body), "the refreshed download is not the file");
    assert_eq!(h.state(id).await.url, fresh.file_url(), "the new link is the download's own");
    let fetched = fresh.stats().bytes_served.load(Ordering::Relaxed) - served_before;
    assert!(fetched <= 3 * MIB - kept + 256 * KIB, "fetched {fetched} from the new link though {kept} were kept");
}

/// A link to another file (another size) is refused, and the download is
/// left exactly as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_to_another_file_changes_nothing() {
    let body = Behaviour::pseudo_random(2 * MIB as usize);
    let h = Harness::start().await;
    let (id, old) = h.expired(&body, Some("\"v1\""), 512 * KIB).await;
    let before = h.state(id).await;
    let other = TestOrigin::start(serving(&Behaviour::pseudo_random(MIB as usize), Some("\"v9\""))).await.unwrap();
    let check = h.core.check_refresh(id, &other.file_url(), None).await.unwrap();
    assert_eq!(check.compatibility, Compatibility::Different);
    assert!(h.core.apply_refresh(id, true).await.is_err(), "another file was used, even to start over");
    let after = h.state(id).await;
    assert_eq!(after.url, old.file_url());
    assert_eq!(after.downloaded_bytes, before.downloaded_bytes);
    assert_eq!(after.state, DownloadState::Failed);
}

/// A link with no evidence either way (no version tag, and no ranges to
/// compare samples) cannot continue; with Start Over it starts again from
/// the beginning and the file is exact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unproven_link_starts_over_only_when_asked_and_the_file_is_exact() {
    let body = Behaviour::pseudo_random(2 * MIB as usize);
    let h = Harness::start().await;
    let (id, _old) = h.expired(&body, None, 512 * KIB).await;
    let mut b = serving(&body, None);
    b.support_ranges = false;
    let plain = TestOrigin::start(b).await.unwrap();
    let check = h.core.check_refresh(id, &plain.file_url(), None).await.unwrap();
    assert_eq!(check.compatibility, Compatibility::Unproven, "{check:?}");
    assert!(h.core.apply_refresh(id, false).await.is_err(), "continued on an unproven link");
    h.core.apply_refresh(id, true).await.unwrap();
    let done = h.wait_for(id, Duration::from_secs(60), "completion", |s| s.state.is_terminal()).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(&body));
}

/// Round 97 (E7): a refresh that starts over discarded what the download had:
/// its row says so at once, not the old progress until the new run's first
/// bytes (which may be long, with its queue full or stopped).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn starting_over_on_a_refreshed_link_shows_nothing_kept() {
    let body = Behaviour::pseudo_random(2 * MIB as usize);
    let h = Harness::start().await;
    let (id, _old) = h.expired(&body, None, 512 * KIB).await;
    let mut b = serving(&body, None);
    b.support_ranges = false;
    b.response_delay = Some(Duration::from_millis(1500));
    let plain = TestOrigin::start(b).await.unwrap();
    let check = h.core.check_refresh(id, &plain.file_url(), None).await.unwrap();
    assert_eq!(check.compatibility, Compatibility::Unproven, "{check:?}");
    h.core.apply_refresh(id, true).await.unwrap();
    assert_eq!(h.state(id).await.downloaded_bytes, 0, "the discarded run's progress is still shown");
    let done = h.wait_for(id, Duration::from_secs(60), "completion", |s| s.state.is_terminal()).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
}

/// What cannot be a new link is refused before anything is asked: not a web
/// or FTP link, a user name in it, the link the download already has; and
/// a running or finished download is not refreshed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_cannot_be_a_new_link_is_refused() {
    let body = Behaviour::pseudo_random(MIB as usize);
    let h = Harness::start().await;
    let (id, old) = h.expired(&body, Some("\"v1\""), 256 * KIB).await;
    for bad in ["file:///C:/Windows/win.ini", "javascript:alert(1)", "not a link", "https://user:pass@cdn.example/v.bin"] {
        assert!(h.core.check_refresh(id, bad, None).await.is_err(), "{bad} was accepted");
    }
    assert!(h.core.check_refresh(id, &old.file_url(), None).await.is_err(), "the same link was accepted");
    // A finished download has nothing to refresh.
    let whole = TestOrigin::start(serving(&body, Some("\"v1\""))).await.unwrap();
    let mut req = CreateDownloadRequest::new(whole.file_url(), "");
    req.file_name = Some("whole.bin".into());
    let done_id = h.core.create_download(req).await.unwrap();
    h.wait_for(done_id, Duration::from_secs(30), "completion", |s| s.state == DownloadState::Completed).await;
    assert!(h.core.check_refresh(done_id, &old.file_url(), None).await.is_err());
    // Cancelling forgets the checked link.
    let check = h.core.check_refresh(id, &whole.file_url(), None).await.unwrap();
    assert_eq!(check.compatibility, Compatibility::SameByValidator);
    h.core.cancel_refresh(id);
    assert!(h.core.apply_refresh(id, false).await.is_err(), "a cancelled check was used");
}

/// Run-2 lead 2. A download has an `Authorization` value and an API-key
/// header the user gave for its site. Its link is refreshed with one the
/// browser sent for another origin: that origin is asked without either,
/// and the download still finishes there with the browser's own context.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_browser_refresh_to_another_origin_gets_none_of_the_old_credentials() {
    let body = Behaviour::pseudo_random(2 * MIB as usize);
    let h = Harness::start().await;

    // The old link: it wants the bearer token, and stops after some bytes.
    let mut a = serving(&body, Some("\"v1\""));
    a.require_auth = Some("Bearer tok-A".into());
    a.gone_after_bytes = Some(512 * KIB);
    a.throttle_bps = Some(4 * MIB);
    let old = TestOrigin::start(a).await.unwrap();
    let mut req = CreateDownloadRequest::new(old.file_url(), "");
    req.file_name = Some("secret.bin".into());
    req.authorization = Some("Bearer tok-A".into());
    req.headers = vec![("X-Api-Key".into(), "key-A".into())];
    let id = h.core.create_download(req).await.unwrap();
    let s = h.wait_for(id, Duration::from_secs(30), "the link to expire", |s| s.state == DownloadState::Failed).await;
    assert!(s.downloaded_bytes > 0, "nothing was kept before the link expired");
    assert_eq!(old.stats().header_seen("authorization").as_deref(), Some("Bearer tok-A"), "the old origin was asked with the token");
    assert_eq!(old.stats().header_seen("x-api-key").as_deref(), Some("key-A"));

    // The new link, on another origin: any Authorization it is sent is a leak.
    let mut b = serving(&body, Some("\"v1\""));
    b.forbid_authorization = true;
    let other = TestOrigin::start(b).await.unwrap();
    assert_ne!(other.file_url(), old.file_url());
    let browser = ProbeContext { referrer: Some("https://site.example/p".into()), cookie: None, user_agent: Some("Browser/1".into()) };
    let check = h.core.check_refresh(id, &other.file_url(), Some(browser)).await.unwrap();
    assert_eq!(check.compatibility, Compatibility::SameByValidator, "{check:?}");
    h.core.apply_refresh(id, false).await.unwrap();
    let done = h.wait_for(id, Duration::from_secs(60), "completion", |s| s.state.is_terminal()).await;
    assert_eq!(done.state, DownloadState::Completed, "{:?}", done.error);
    assert_eq!(sha256(&std::fs::read(&done.destination).unwrap()), sha256(&body));
    assert_eq!(other.stats().leaked_authorization.load(Ordering::Relaxed), 0, "the old origin's Authorization value reached the new one");
    assert_eq!(other.stats().header_seen("authorization"), None);
    assert_eq!(other.stats().header_seen("x-api-key"), None, "the old origin's API key reached the new one");
    assert_eq!(other.stats().header_seen("user-agent").as_deref(), Some("Browser/1"), "asked as the browser asked");
}

/// Run-2 leads 1 and 2. A link the browser sent for another host is a
/// page's choice, so it may not reach this computer: here the page names
/// `localhost` for a download the user started at `127.0.0.1`. Nothing is
/// asked of it, at the check or after Start Over. The same link pasted by
/// the user is the user's own and is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_browser_link_for_another_host_never_reaches_this_computer() {
    let body = Behaviour::pseudo_random(MIB as usize);
    let h = Harness::start().await;
    let (id, old) = h.expired(&body, Some("\"v1\""), 256 * KIB).await;
    let local = TestOrigin::start(serving(&body, Some("\"v1\""))).await.unwrap();
    let named = local.file_url().replacen("127.0.0.1", "localhost", 1);
    assert_ne!(named, local.file_url(), "the origin is expected at 127.0.0.1");
    assert!(old.file_url().contains("127.0.0.1"));

    let browser = ProbeContext { referrer: Some("https://site.example/p".into()), cookie: None, user_agent: Some("Browser/1".into()) };
    let check = h.core.check_refresh(id, &named, Some(browser)).await.unwrap();
    assert_eq!(check.compatibility, Compatibility::Unknown, "{check:?}");
    assert!(local.stats().requests().is_empty(), "the check reached this computer for a page: {:?}", local.stats().requests().len());
    h.core.apply_refresh(id, true).await.unwrap();
    // the restarted download runs and is refused; give it the time to try
    tokio::time::sleep(Duration::from_secs(2)).await;
    let ended = h.wait_for(id, Duration::from_secs(30), "the refusal", |s| s.state == DownloadState::Failed).await;
    assert_eq!(h.state(id).await.url, named, "the refresh was applied");
    assert_ne!(ended.state, DownloadState::Completed, "a page's link to this computer was downloaded");
    assert!(local.stats().requests().is_empty(), "the download reached this computer for a page");

    // Pasted by the user, the same address is theirs to ask.
    let h2 = Harness::start().await;
    let (id2, _old2) = h2.expired(&body, Some("\"v1\""), 256 * KIB).await;
    let check = h2.core.check_refresh(id2, &named, None).await.unwrap();
    assert_eq!(check.compatibility, Compatibility::SameByValidator, "{check:?}");
    assert!(!local.stats().requests().is_empty());
}
