// SPDX-License-Identifier: AGPL-3.0-only
//! Sites that ask for a login, and the rest of a download's request context:
//! Basic and Digest answered only to a challenge, never sent to another host,
//! refused logins not retried, saved site logins, a configured Authorization
//! value, User-Agent and custom headers — and none of the secrets written to
//! the job store in plain text.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{
    CoreApiError, CoreConfig, CreateDownloadRequest, DownloadErrorKind, DownloadId, DownloadState, InterfaceSource,
    LoginRequest, RetryPolicy, VoltGetCore, WaitReason,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, LoginScheme, TestLogin, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(961),
        ipv6_if_index: 961,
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

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-auth-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn start(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    VoltGetCore::start(cfg).await.unwrap()
}

/// A refused login is not a failure: the download waits for one.
async fn until_waiting_for_login(core: &VoltGetCore, id: DownloadId) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.waiting == Some(WaitReason::Credentials) {
            return s;
        }
        assert!(Instant::now() < deadline, "never waited for a login: {:?} {:?} {:?}", s.state, s.waiting, s.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn until_terminal(core: &VoltGetCore, id: DownloadId) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state.is_terminal() {
            return s;
        }
        assert!(Instant::now() < deadline, "stuck in {:?}: {:?}", s.state, s.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn protected(scheme: LoginScheme, len: usize) -> (Behaviour, Vec<u8>) {
    let body = Behaviour::pseudo_random(len);
    let mut b = Behaviour::serving(body.clone());
    b.require_login = Some(TestLogin::new("alice", "s3cret pass", scheme));
    (b, body.to_vec())
}

fn with_login(url: String) -> CreateDownloadRequest {
    CreateDownloadRequest { login: Some(LoginRequest { username: "alice".into(), password: "s3cret pass".into() }), ..CreateDownloadRequest::new(url, "") }
}

#[tokio::test]
async fn a_saved_site_login_answers_a_basic_challenge_and_is_never_sent_unasked() {
    let dir = scratch("basic");
    let (b, body) = protected(LoginScheme::Basic, 256 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let saved = core.set_site_login(&origin.file_url(), "alice", "s3cret pass").await.unwrap();
    assert!(saved.origin.starts_with("http://127.0.0.1:"));
    assert_eq!(core.site_logins().await, vec![saved.clone()], "listed without the password");

    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    let s = until_terminal(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&body));
    let st = &origin.stats().login;
    assert!(st.challenges.load(Ordering::Relaxed) >= 1);
    assert_eq!(st.unsolicited.load(Ordering::Relaxed), 0, "no password before the server asked");

    core.remove_site_login(&saved.origin).await.unwrap();
    assert!(core.site_logins().await.is_empty());
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn digest_is_answered_per_request_across_a_segmented_download() {
    for scheme in [LoginScheme::DigestMd5, LoginScheme::DigestSha256] {
        let dir = scratch("digest");
        let (mut b, body) = protected(scheme, 3 * 1024 * 1024);
        // Many ranged requests, each needing its own answer.
        b.max_range_len = Some(128 * 1024);
        let origin = TestOrigin::start(b).await.unwrap();
        let core = start(&dir.0).await;
        let id = core.create_download(with_login(origin.file_url())).await.unwrap();
        let s = until_terminal(&core, id).await;
        assert_eq!(s.state, DownloadState::Completed, "{scheme:?}: {:?}", s.error);
        assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&body));
        assert!(origin.stats().login.admitted.load(Ordering::Relaxed) > 10, "{scheme:?}: every range was admitted");
        core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_rotated_digest_nonce_is_answered_again_without_failing_the_download() {
    let dir = scratch("stale");
    let (mut b, body) = protected(LoginScheme::DigestSha256, 2 * 1024 * 1024);
    b.max_range_len = Some(128 * 1024);
    if let Some(l) = b.require_login.as_mut() {
        l.rotate_nonce_every = Some(4);
    }
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.create_download(with_login(origin.file_url())).await.unwrap();
    let s = until_terminal(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&body));
    assert!(origin.stats().login.challenges.load(Ordering::Relaxed) > 2, "the nonce really did rotate");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_refused_login_waits_for_a_new_one_and_is_never_asked_again() {
    let dir = scratch("refused");
    let (b, body) = protected(LoginScheme::DigestMd5, 64 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = with_login(origin.file_url());
    req.login.as_mut().unwrap().password = "wrong".into();
    let id = core.create_download(req).await.unwrap();
    let s = until_waiting_for_login(&core, id).await;
    assert_eq!(s.state, DownloadState::Queued, "waiting for a login is not a failure");
    let e = s.error.unwrap();
    assert_eq!(e.kind, DownloadErrorKind::AuthRequired);
    assert!(!e.retryable);
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    assert!(asked <= 3, "asked {asked} times: one challenge, one answer, then stop");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), asked, "and not again with the same login");
    // The right login, given to the download: it goes again by itself.
    core.set_download_login(id, Some(LoginRequest { username: "alice".into(), password: "s3cret pass".into() })).await.unwrap();
    let s = until_terminal(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&body));
    core.shutdown().await.unwrap();
}

/// A login saved for the site wakes every download from it that was
/// refused one (and had none of its own).
#[tokio::test]
async fn saving_a_site_login_lets_what_waited_for_it_go_again() {
    let dir = scratch("site-wake");
    let (b, body) = protected(LoginScheme::Basic, 64 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    until_waiting_for_login(&core, id).await;
    core.set_site_login(&origin.file_url(), "alice", "s3cret pass").await.unwrap();
    let s = until_terminal(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&body));
    core.shutdown().await.unwrap();
}

/// A download refused again: the server was asked once more (with what is
/// on file now) and the download waits for a login again.
async fn until_refused_again(core: &VoltGetCore, origin: &TestOrigin, id: DownloadId, asked: u64) -> voltget_app_api::DownloadSummary {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = core.get_download(id).await.unwrap().summary;
        if origin.stats().total_requests.load(Ordering::Relaxed) > asked && s.waiting == Some(WaitReason::Credentials) {
            return s;
        }
        assert!(Instant::now() < deadline, "never went and waited again: {:?} {:?} {:?}", s.state, s.waiting, s.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// RC2 issue 07: a download's own login (here from its address) comes before
/// the site's. Saving a login for the site does not wake it: its own refused
/// login is the one it would send, and a refused login is never sent again
/// by itself (batch 2 review; it used to go once more and wait again). Only
/// a login given to the download itself (the native login box's call) lets
/// it finish.
#[tokio::test]
async fn a_downloads_own_refused_login_wins_over_the_sites_until_it_is_given_another() {
    let dir = scratch("own-wins");
    let (b, body) = protected(LoginScheme::Basic, 64 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let url = origin.file_url().replacen("http://", "http://alice:wrong@", 1);
    let id = core.create_download(CreateDownloadRequest::new(url, "")).await.unwrap();
    until_waiting_for_login(&core, id).await;
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    core.set_site_login(&origin.file_url(), "alice", "s3cret pass").await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), asked, "its own refused login is not sent again");
    let s = core.get_download(id).await.unwrap().summary;
    assert_eq!((s.state, s.waiting), (DownloadState::Queued, Some(WaitReason::Credentials)), "still waiting for a login of its own");
    assert_eq!(s.error.map(|e| e.kind), Some(DownloadErrorKind::AuthRequired));

    core.set_download_login(id, Some(LoginRequest { username: "alice".into(), password: "s3cret pass".into() })).await.unwrap();
    let s = until_terminal(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&body));
    core.shutdown().await.unwrap();
}

/// RC2 issue 07, the login box's calls: a wrong login given to a waiting
/// download sends it back to the wait (asked once, never again by itself);
/// then the right one "for the whole site", in the box's order (the
/// download's own first, then the site's), lets it and the site's other
/// waiting download finish. Neither password is in the store in plain text.
#[tokio::test]
async fn the_login_box_order_unblocks_the_download_and_the_rest_of_its_site() {
    let dir = scratch("box-order");
    let (b, body) = protected(LoginScheme::DigestSha256, 64 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let a = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    until_waiting_for_login(&core, a).await;
    let other = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    until_waiting_for_login(&core, other).await;

    // a wrong one: refused, waiting again, not asked again
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    core.set_download_login(a, Some(LoginRequest { username: "alice".into(), password: "typo-pass-111".into() })).await.unwrap();
    let s = until_refused_again(&core, &origin, a, asked).await;
    assert_eq!(s.state, DownloadState::Queued);
    let e = s.error.unwrap();
    assert_eq!(e.kind, DownloadErrorKind::AuthRequired);
    assert!(!e.message.contains("typo-pass-111"), "the refusal never carries the login: {}", e.message);
    let again = origin.stats().total_requests.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(origin.stats().total_requests.load(Ordering::Relaxed), again, "a refused login is not sent again by itself");
    assert_eq!(core.get_download(other).await.unwrap().summary.waiting, Some(WaitReason::Credentials), "the other download still waits");

    // the right one, for the whole site: the download's own first, then the site's
    core.set_download_login(a, Some(LoginRequest { username: "alice".into(), password: "s3cret pass".into() })).await.unwrap();
    core.set_site_login(&origin.file_url(), "alice", "s3cret pass").await.unwrap();
    for id in [a, other] {
        let s = until_terminal(&core, id).await;
        assert_eq!(s.state, DownloadState::Completed, "{id:?}: {:?}", s.error);
        assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&body));
    }
    core.shutdown().await.unwrap();
    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    for secret in ["s3cret pass", "typo-pass-111"] {
        assert!(!store.contains(secret), "{secret} is in the store in plain text");
    }
}

/// Batch 2 review, the login box with "for the whole site" ticked: a wrong
/// login is given to the download and refused. Saved for the site after that
/// (the box no longer does, but Options > Site logins can), it is not sent
/// again by this download, which has it as its own: the site was asked with
/// it exactly once. Another download of the site that had no login of its
/// own is woken and tries it once.
#[tokio::test]
async fn a_wrong_login_saved_for_the_site_is_not_sent_twice_by_the_download_that_was_refused_it() {
    let dir = scratch("site-twice");
    let (b, _) = protected(LoginScheme::Basic, 64 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let a = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    until_waiting_for_login(&core, a).await;
    let other = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    until_waiting_for_login(&core, other).await;
    let wrong = LoginRequest { username: "alice".into(), password: "typo-pass-555".into() };
    let asked = origin.stats().total_requests.load(Ordering::Relaxed);
    core.set_download_login(a, Some(wrong.clone())).await.unwrap();
    until_refused_again(&core, &origin, a, asked).await;
    let once = origin.stats().total_requests.load(Ordering::Relaxed);
    core.set_site_login(&origin.file_url(), &wrong.username, &wrong.password).await.unwrap();
    // the other download goes once with the site's login and waits again
    until_refused_again(&core, &origin, other, once).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = core.get_download(a).await.unwrap().summary;
    assert_eq!((s.state, s.waiting), (DownloadState::Queued, Some(WaitReason::Credentials)), "{:?}", s.error);
    let after = origin.stats().total_requests.load(Ordering::Relaxed);
    // one try is what `a`'s own try cost, measured above (the challenge and
    // its answer: credentials go only in answer to a challenge). The other
    // download's one try is all that was added, never one of `a` too (batch 3
    // review: measured here rather than assumed to be at most three).
    let one_try = once - asked;
    assert!(one_try >= 2, "a try is at least the challenge and its answer: {one_try}");
    assert!(after - once <= one_try, "asked {} times after the site save, one try is {one_try}: only the other download's one try", after - once);
    assert_eq!(core.get_download(other).await.unwrap().summary.waiting, Some(WaitReason::Credentials));
    core.shutdown().await.unwrap();
}

/// A login the Core refuses to take is refused in words that never repeat it.
#[tokio::test]
async fn a_login_the_core_refuses_is_never_repeated_in_its_answer() {
    let dir = scratch("refuse-words");
    let (b, _) = protected(LoginScheme::Basic, 16 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let core = start(&dir.0).await;
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();
    until_waiting_for_login(&core, id).await;
    // a line break in the password, a colon in the user name, no user name: each refused, its secret never echoed
    for (user, pass, marker) in [("alice", "break-secret-222\r\n", "break-secret-222"), ("al:ice", "colon-secret-333", "colon-secret-333"), ("", "empty-user-secret-444", "empty-user-secret-444")] {
        let err = core.set_download_login(id, Some(LoginRequest { username: user.into(), password: pass.into() })).await.expect_err(marker);
        assert!(matches!(err, CoreApiError::InvalidRequest(_)), "{err:?}");
        let words = format!("{err} {err:?}");
        assert!(!words.contains(marker), "{words}");
    }
    assert_eq!(core.get_download(id).await.unwrap().summary.waiting, Some(WaitReason::Credentials), "still waiting");
    // Batch 2 review: saving one for the site is refused in the same words.
    // These answers are what the native app logs (`tools::command_failed`).
    let site = origin.file_url();
    for (url, user, pass, marker) in [
        (site.as_str(), "alice", "site-break-555\r\n", "site-break-555"),
        (site.as_str(), "al:ice", "site-colon-666", "site-colon-666"),
        (site.as_str(), "", "site-empty-777", "site-empty-777"),
        ("not an address", "alice", "site-badurl-888", "site-badurl-888"),
    ] {
        let err = core.set_site_login(url, user, pass).await.expect_err(marker);
        let words = format!("{err} {err:?}");
        assert!(!words.contains(marker), "{words}");
    }
    assert!(core.site_logins().await.is_empty(), "nothing saved");
    core.shutdown().await.unwrap();
}

/// The same for Basic and Digest on a file big enough to be segmented and
/// served slowly, the shape of the desktop QA's origin: the refusal must be
/// the answer, not a connection failure retried later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_login_waits_once_on_a_large_slow_file_too() {
    for scheme in [LoginScheme::Basic, LoginScheme::DigestSha256] {
        let dir = scratch("refused-large");
        let (mut b, _) = protected(scheme, 6 * 1024 * 1024);
        b.throttle_bps = Some(4 * 1024 * 1024);
        let origin = TestOrigin::start(b).await.unwrap();
        let core = start(&dir.0).await;
        let mut req = with_login(origin.file_url());
        req.login.as_mut().unwrap().password = "wrong".into();
        let id = core.create_download(req).await.unwrap();
        let s = until_waiting_for_login(&core, id).await;
        assert_eq!(s.state, DownloadState::Queued, "{scheme:?}");
        let e = s.error.unwrap();
        assert_eq!(e.kind, DownloadErrorKind::AuthRequired, "{scheme:?}: {e:?}");
        assert!(!e.retryable, "{scheme:?}");
        core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn credentials_and_custom_headers_never_follow_a_redirect_to_another_host() {
    let dir = scratch("redirect");
    // The file lives on another origin that refuses any Authorization.
    let body = Behaviour::pseudo_random(128 * 1024);
    let mut other = Behaviour::serving(body.clone());
    other.forbid_authorization = true;
    let elsewhere = TestOrigin::start(other).await.unwrap();
    let mut first = Behaviour::serving(Behaviour::pseudo_random(16));
    first.redirect_to = Some((302, elsewhere.file_url()));
    let origin = TestOrigin::start(first).await.unwrap();

    let core = start(&dir.0).await;
    core.set_retry_policy(RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    let mut req = with_login(origin.file_url());
    req.authorization = Some("Bearer tok-123".into());
    req.headers = vec![("X-Api-Key".into(), "key-456".into())];
    let id = core.create_download(req).await.unwrap();
    let s = until_terminal(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "{:?}", s.error);
    assert_eq!(elsewhere.stats().leaked_authorization.load(Ordering::Relaxed), 0);
    assert_eq!(elsewhere.stats().header_seen("x-api-key"), None, "the custom header stayed with its origin");
    assert_eq!(origin.stats().header_seen("authorization").as_deref(), Some("Bearer tok-123"), "the origin itself got it");
    assert_eq!(origin.stats().header_seen("x-api-key").as_deref(), Some("key-456"));
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn user_agent_and_headers_reach_the_origin_and_reserved_headers_are_refused() {
    let dir = scratch("headers");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(32 * 1024))).await.unwrap();
    let core = start(&dir.0).await;
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.user_agent = Some("Mozilla/5.0 (Windows NT 10.0) Test".into());
    req.referer = Some("https://example.org/page".into());
    req.headers = vec![("Accept-Language".into(), "fr-FR".into())];
    let id = core.create_download(req).await.unwrap();
    assert_eq!(until_terminal(&core, id).await.state, DownloadState::Completed);
    let st = origin.stats();
    assert_eq!(st.header_seen("user-agent").as_deref(), Some("Mozilla/5.0 (Windows NT 10.0) Test"));
    assert_eq!(st.header_seen("referer").as_deref(), Some("https://example.org/page"));
    assert_eq!(st.header_seen("accept-language").as_deref(), Some("fr-FR"));

    for bad in [("Range", "bytes=0-"), ("Host", "evil"), ("X-Ok", "a\r\nInjected: 1")] {
        let mut req = CreateDownloadRequest::new(origin.file_url(), "");
        req.headers = vec![(bad.0.into(), bad.1.into())];
        let err = core.create_download(req).await.expect_err(bad.0);
        assert!(matches!(err, CoreApiError::InvalidRequest(_)), "{err:?}");
    }
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn logins_and_headers_are_sealed_in_the_store_and_survive_a_restart() {
    let dir = scratch("sealed");
    let (b, body) = protected(LoginScheme::DigestMd5, 256 * 1024);
    let origin = TestOrigin::start(b).await.unwrap();
    let id = {
        let core = start(&dir.0).await;
        core.set_site_login("https://nas.example", "bob", "site-password-789").await.unwrap();
        let mut req = with_login(origin.file_url());
        req.authorization = None;
        req.headers = vec![("X-Api-Key".into(), "key-sealed-000".into())];
        req.start_immediately = false;
        let id = core.create_download(req).await.unwrap();
        core.shutdown().await.unwrap();
        id
    };
    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    for secret in ["s3cret pass", "key-sealed-000", "site-password-789"] {
        assert!(!store.contains(secret), "{secret} is in the store in plain text");
    }
    assert!(store.contains("\"bob\""), "the user name of a saved login is not a secret");

    let core = start(&dir.0).await;
    core.start_download(id).await.unwrap();
    let s = until_terminal(&core, id).await;
    assert_eq!(s.state, DownloadState::Completed, "the sealed login came back: {:?}", s.error);
    assert_eq!(sha(&std::fs::read(&s.destination).unwrap()), sha(&body));
    assert_eq!(origin.stats().header_seen("x-api-key").as_deref(), Some("key-sealed-000"));
    core.shutdown().await.unwrap();
}
