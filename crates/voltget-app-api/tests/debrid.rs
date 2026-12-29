// SPDX-License-Identifier: AGPL-3.0-only
//! Debrid as a Core job: connected, routed, downloaded, restarted.
//!
//! Every test runs its own stand-in provider on loopback — a real HTTP server
//! answering the shapes Real-Debrid answers, holding real bytes — so nothing
//! here needs an account, a payment or the Internet. What is under test is
//! VoltGet's part: where the token goes, which route a download takes, what
//! lands on disk, what survives a restart, and what a provider is never
//! allowed to make VoltGet do.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use voltget_app_api::{
    CoreConfig, CreateDownloadRequest, DebridPhase, DebridProvider, DownloadId, DownloadRoute, DownloadState,
    InterfaceSource, TorrentRequest, VoltGetCore,
};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_debrid::testing::{MockProvider, MockServer, MockTorrentSpec};

/// A synthetic adapter on loopback: the mock is the only thing reachable.
fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(931),
        ipv6_if_index: 931,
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
    let d = std::env::temp_dir().join(format!(
        "voltget-debrid-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

/// Everything a test needs: a provider, a Core, and a folder they share.
struct Harness {
    mock: std::sync::Arc<MockProvider>,
    server: MockServer,
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    async fn new(tag: &'static str) -> (Harness, Scratch) {
        Self::with_spec(tag, MockTorrentSpec::default()).await
    }

    async fn with_spec(tag: &'static str, spec: MockTorrentSpec) -> (Harness, Scratch) {
        Self::configured(tag, spec, |_| {}).await
    }

    /// With the Core's configuration adjusted first: quick retries, a short
    /// stall allowance.
    async fn configured(tag: &'static str, spec: MockTorrentSpec, tweak: impl FnOnce(&mut CoreConfig)) -> (Harness, Scratch) {
        let dir = scratch(tag);
        let mock = MockProvider::with_spec(spec);
        let server = mock.serve().await.unwrap();
        let core = start_with(&dir.0, &server.base, tweak).await;
        (Harness { mock, server, core, dir: dir.0.clone() }, dir)
    }

    /// Connect the account and turn it on, as the user would.
    async fn connect(&self) {
        self.core.connect_debrid(DebridProvider::RealDebrid, MockProvider::TOKEN.into()).await.unwrap();
        self.core.set_debrid_enabled(true).await.unwrap();
        // The hoster list is fetched in the background; Auto is native until
        // it lands, so a test that routes on it waits for it.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.core.debrid_supports("https://hoster.example/f/abc").await {
            assert!(Instant::now() < deadline, "the hoster list never arrived");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn downloads(&self) -> PathBuf {
        self.dir.join("downloads")
    }
}

async fn start(dir: &Path, api_base: &str) -> VoltGetCore {
    start_with(dir, api_base, |_| {}).await
}

async fn start_with(dir: &Path, api_base: &str, tweak: impl FnOnce(&mut CoreConfig)) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    cfg.debrid_api_base = Some(api_base.to_string());
    tweak(&mut cfg);
    std::fs::create_dir_all(dir.join("downloads")).unwrap();
    VoltGetCore::start(cfg).await.unwrap()
}

/// Retries within a test's patience.
fn quick_retries(cfg: &mut CoreConfig) {
    cfg.retry_timing = voltget_app_api::RetryTiming {
        base: Duration::from_millis(100),
        cap: Duration::from_millis(400),
        tick: Duration::from_millis(20),
    };
}

fn request(url: &str, route: DownloadRoute) -> CreateDownloadRequest {
    let mut req = CreateDownloadRequest::new(url.to_string(), "");
    req.policy.route = Some(route);
    req.start_immediately = true;
    req
}

async fn until(core: &VoltGetCore, id: DownloadId, want: DownloadState) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = core.get_download(id).await.expect("the download exists").summary;
        if s.state == want {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "never reached {want:?}: it is {:?}{}",
            s.state,
            s.error.map(|e| format!(" — {}", e.message)).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

// ── the account ────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_account_is_connected_verified_and_forgotten() {
    let (h, _dir) = Harness::new("account").await;

    let account = h.core.connect_debrid(DebridProvider::RealDebrid, MockProvider::TOKEN.into()).await.unwrap();
    assert_eq!(account.username.as_deref(), Some("tester"));
    let settings = h.core.settings().await.debrid.expect("connected");
    assert!(settings.connected);
    assert!(!settings.enabled, "connecting alone never starts spending the account");
    assert!(settings.capabilities.unrestrict_links && settings.capabilities.torrents);
    assert!(!settings.capabilities.cached_lookup, "this provider withdrew that, and says so");

    assert_eq!(h.core.verify_debrid().await.unwrap().username.as_deref(), Some("tester"));

    h.core.disconnect_debrid().await.unwrap();
    assert!(h.core.settings().await.debrid.is_none());
    assert!(h.core.verify_debrid().await.is_err(), "there is nothing left to verify");
}

#[tokio::test]
async fn a_token_the_provider_rejects_is_not_kept() {
    let (h, _dir) = Harness::new("badtoken").await;
    assert!(h.core.connect_debrid(DebridProvider::RealDebrid, "WRONG".into()).await.is_err());
    assert!(h.core.settings().await.debrid.is_none(), "a typo must not leave a half-connected account");
}

#[tokio::test]
async fn the_token_is_never_written_in_plain_text_and_never_in_a_snapshot() {
    let (h, dir) = Harness::new("secret").await;
    h.connect().await;
    // Force a write of the job store.
    h.core.set_global_limit(Some(1_000_000)).await.unwrap();

    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    assert!(!store.contains(MockProvider::TOKEN), "the token is in the job store in plain text");
    assert!(store.contains("debrid_secret"), "but something sealed is");

    let snapshot = serde_json::to_string(&h.core.snapshot().await).unwrap();
    assert!(!snapshot.contains(MockProvider::TOKEN), "the token reached the frontend");
    assert!(snapshot.contains("real_debrid"), "the provider itself is not a secret");
}

#[tokio::test]
async fn an_account_survives_a_restart_and_still_works() {
    let (h, dir) = Harness::new("persist").await;
    h.connect().await;
    let base = h.server.base.clone();
    h.core.shutdown().await.unwrap();
    drop(h.core);

    let core = start(&dir.0, &base).await;
    let settings = core.settings().await.debrid.expect("still connected");
    assert!(settings.connected && settings.enabled);
    assert_eq!(core.verify_debrid().await.unwrap().username.as_deref(), Some("tester"));
    core.shutdown().await.unwrap();
}

// ── routing ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn auto_uses_the_account_for_a_host_it_serves() {
    let (h, _dir) = Harness::new("auto").await;
    h.connect().await;

    let id = h.core.create_download(request(&h.server.hoster_link(), DownloadRoute::Auto)).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;

    let details = h.core.get_download(id).await.unwrap();
    let debrid = details.debrid.expect("the row says the account did this");
    assert_eq!(debrid.provider, DebridProvider::RealDebrid);
    assert_eq!(debrid.host.as_deref(), Some("hoster.example"));
    assert_eq!(details.summary.file_name, "payload.bin", "the provider's name, not the URL's");
    assert_eq!(std::fs::read(h.downloads().join("payload.bin")).unwrap(), h.mock.payload_of("payload.bin").unwrap());
}

#[tokio::test]
async fn removing_a_finished_debrid_download_keeps_what_it_fetched() {
    let (h, _dir) = Harness::new("remove").await;
    h.connect().await;
    let id = h.core.create_download(request(&h.server.hoster_link(), DownloadRoute::Debrid)).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;
    let magnet = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    until(&h.core, magnet, DownloadState::Completed).await;

    h.core.remove(id, false).await.unwrap();
    h.core.remove(magnet, false).await.unwrap();
    assert!(h.core.list_downloads().await.is_empty());
    assert_eq!(std::fs::read(h.downloads().join("payload.bin")).unwrap(), h.mock.payload_of("payload.bin").unwrap());
    for name in ["one.bin", "two.bin"] {
        assert!(h.downloads().join("show").join(name).is_file(), "{name} was deleted by Remove");
    }
}

#[tokio::test]
async fn auto_leaves_a_host_the_account_does_not_serve_alone() {
    let (h, _dir) = Harness::new("autoskip").await;
    h.connect().await;
    // The mock serves this path directly, so the download can still succeed.
    h.mock.set_link_payload("direct.bin", voltget_debrid::testing::payload(2048, 5));
    let url = format!("{}/dl/direct.bin", h.server.base);

    // `route_for` is what decides; the URL's host is the mock's loopback
    // address, which is not in the hoster list.
    let id = h.core.create_download(request(&url, DownloadRoute::Auto)).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;

    let details = h.core.get_download(id).await.unwrap();
    let debrid = details.debrid.expect("the reason is recorded");
    assert_eq!(debrid.note, Some(voltget_app_api::DebridNote::HostNotSupported));
    assert_eq!(debrid.phase, DebridPhase::Downloading);
    assert!(details.final_url.is_some(), "an ordinary download keeps its final URL");
}

#[tokio::test]
async fn native_never_asks_the_account_at_all() {
    let (h, _dir) = Harness::new("native").await;
    h.connect().await;
    h.mock.set_link_payload("payload.bin", voltget_debrid::testing::payload(4096, 7));
    let before = h.mock.call_count();

    let url = format!("{}/dl/payload.bin", h.server.base);
    let id = h.core.create_download(request(&url, DownloadRoute::Native)).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;

    assert!(h.core.get_download(id).await.unwrap().debrid.is_none());
    let api_calls = h
        .mock
        .requests()
        .into_iter()
        .skip(before as usize)
        .filter(|r| !r.url.contains("/dl/"))
        .count();
    assert_eq!(api_calls, 0, "Native asked the provider nothing");
}

#[tokio::test]
async fn choosing_the_account_for_a_host_it_does_not_serve_fails_rather_than_going_direct() {
    let (h, _dir) = Harness::new("explicit").await;
    h.connect().await;

    let id = h.core.create_download(request("https://nowhere.example/f/abc", DownloadRoute::Debrid)).await.unwrap();
    until(&h.core, id, DownloadState::Failed).await;

    let error = h.core.get_download(id).await.unwrap().summary.error.expect("it says why");
    assert_eq!(error.kind, voltget_app_api::DownloadErrorKind::Unsupported);
    assert!(!error.retryable, "trying the same thing again cannot help");
}

#[tokio::test]
async fn auto_falls_back_when_the_provider_cannot_help_and_records_why() {
    let (h, _dir) = Harness::new("fallback").await;
    h.connect().await;
    // One attempt: this is about where the download goes, not retries.
    h.core.set_retry_policy(voltget_app_api::RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    h.mock.set_link_payload("payload.bin", voltget_debrid::testing::payload(4096, 7));
    // The account serves this host, but the call will fail.
    h.mock.set_unrestrict_error("hoster_unavailable", 503);

    let id = h.core.create_download(request(&h.server.hoster_link(), DownloadRoute::Auto)).await.unwrap();
    until(&h.core, id, DownloadState::Failed).await;

    // Going direct was tried — the note says so — and the source really is
    // unreachable, so the download fails as an ordinary one would.
    let debrid = h.core.get_download(id).await.unwrap().debrid.expect("the reason is recorded");
    assert_eq!(debrid.note, Some(voltget_app_api::DebridNote::ResolutionFailed));
}

#[tokio::test]
async fn nothing_is_routed_through_an_account_that_is_connected_but_not_turned_on() {
    let (h, _dir) = Harness::new("offswitch").await;
    h.core.connect_debrid(DebridProvider::RealDebrid, MockProvider::TOKEN.into()).await.unwrap();
    // Deliberately not enabled.
    assert!(!h.core.debrid_supports(&h.server.hoster_link()).await);

    h.mock.set_link_payload("payload.bin", voltget_debrid::testing::payload(4096, 7));
    let url = format!("{}/dl/payload.bin", h.server.base);
    let id = h.core.create_download(request(&url, DownloadRoute::Auto)).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;
    assert!(h.core.get_download(id).await.unwrap().debrid.is_none());
}

#[tokio::test]
async fn voltget_works_normally_when_the_provider_is_unreachable() {
    let (h, _dir) = Harness::new("offline").await;
    h.connect().await;
    h.mock.set_link_payload("payload.bin", voltget_debrid::testing::payload(4096, 7));
    let url = format!("{}/dl/payload.bin", h.server.base);
    // Take the provider away entirely.
    drop(h.server);

    // One attempt: this is about debrid staying out of the way, not retries.
    h.core.set_retry_policy(voltget_app_api::RetryPolicy { enabled: false, ..Default::default() }).await.unwrap();
    let id = h.core.create_download(request(&url, DownloadRoute::Native)).await.unwrap();
    until(&h.core, id, DownloadState::Failed).await;
    // The mock served the file too, so this only proves the Core kept going;
    // what matters is that nothing waited on or failed because of debrid.
    assert!(h.core.get_download(id).await.unwrap().debrid.is_none());
    assert!(h.core.snapshot().await.settings.debrid.is_some(), "the account is still configured");
}

// ── torrents ───────────────────────────────────────────────────────────────

fn magnet(hash: &str) -> String {
    format!("magnet:?xt=urn:btih:{hash}&dn=show")
}

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

fn torrent_request(route: DownloadRoute, files: Option<Vec<usize>>) -> CreateDownloadRequest {
    let mut req = CreateDownloadRequest::new(magnet(HASH), "");
    req.torrent = Some(TorrentRequest { torrent_file: None, files });
    req.policy.route = Some(route);
    req.start_immediately = true;
    req
}

#[tokio::test]
async fn a_magnet_goes_through_the_account_and_its_files_land_on_disk() {
    let (h, _dir) = Harness::new("magnet").await;
    h.connect().await;

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;

    let details = h.core.get_download(id).await.unwrap();
    let debrid = details.debrid.expect("it went through the account");
    assert_eq!(debrid.phase, DebridPhase::Complete);
    assert!(debrid.cached, "the provider already had it");
    assert_eq!(debrid.files.len(), 2);
    assert!(debrid.remote_id.is_some(), "the remote task is recorded");

    // Every chosen file reports itself as finished, not as zero.
    for f in &debrid.files {
        assert_eq!(f.downloaded_bytes, f.length, "{} is shown as {} of {}", f.path, f.downloaded_bytes, f.length);
    }

    for name in ["one.bin", "two.bin"] {
        let path = h.downloads().join("show").join(name);
        let on_disk = std::fs::read(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        assert_eq!(on_disk, h.mock.payload_of(&format!("show/{name}")).unwrap(), "{name} is not what the provider had");
    }
    assert_eq!(details.summary.downloaded_bytes, 1024 + 2048);
}

#[tokio::test]
async fn only_the_chosen_files_are_fetched() {
    let (h, _dir) = Harness::new("choose").await;
    h.connect().await;

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, Some(vec![1]))).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;

    // The file nobody asked for stays at zero however far along the job got.
    let files = h.core.get_download(id).await.unwrap().debrid.unwrap().files;
    assert_eq!(files[0].downloaded_bytes, 0, "an unchosen file reported progress");
    assert_eq!(files[1].downloaded_bytes, files[1].length);

    assert!(h.downloads().join("show").join("two.bin").exists());
    assert!(!h.downloads().join("show").join("one.bin").exists(), "a file nobody asked for was fetched");
    assert_eq!(h.core.get_download(id).await.unwrap().summary.total_bytes, Some(2048));

    // And the provider was told, so it did not fetch the other one either.
    let remote = h.mock.torrents().into_iter().next().unwrap();
    assert_eq!(remote.selected, vec![2], "the provider's own numbering, translated in the Core");
}

#[tokio::test]
async fn an_uncached_torrent_waits_remotely_and_says_so() {
    let spec = MockTorrentSpec { polls_in_metadata: 2, polls_before_ready: 3, ..Default::default() };
    let (h, _dir) = Harness::with_spec("uncached", spec).await;
    h.connect().await;

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();

    // It passes through the provider's own phases before a byte is local.
    let mut seen: Vec<DebridPhase> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let d = h.core.get_download(id).await.unwrap();
        if let Some(debrid) = &d.debrid {
            if !seen.contains(&debrid.phase) {
                seen.push(debrid.phase);
            }
            // The provider's own progress is the provider's own. While it is
            // still working remotely nothing has been downloaded here,
            // however far along it reports itself to be: the two numbers
            // measure different things and are never added.
            if matches!(debrid.phase, DebridPhase::FetchingMetadata | DebridPhase::PreparingRemotely) {
                assert_eq!(d.summary.downloaded_bytes, 0, "remote progress reached the local bytes: {debrid:?}");
                assert_ne!(d.summary.state, DownloadState::Completed);
            }
        }
        if d.summary.state == DownloadState::Completed {
            break;
        }
        assert!(Instant::now() < deadline, "never finished: {:?} {:?}", d.summary.state, d.debrid);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(seen.contains(&DebridPhase::FetchingMetadata), "seen: {seen:?}");
    assert!(seen.contains(&DebridPhase::PreparingRemotely), "seen: {seen:?}");
    assert!(!h.core.get_download(id).await.unwrap().debrid.unwrap().cached);
}

/// Its own speed limit, set while the provider still works on it and lifted
/// while its files arrive: both reach the running download (103). The limit
/// changed another limiter than the one its files were fetched under, so it
/// was shown and did nothing until the next start.
#[tokio::test]
async fn a_running_debrid_torrents_own_limit_changes_at_once() {
    const SIZE: usize = 4 * 1024 * 1024;
    let one = voltget_debrid::testing::payload(SIZE, 3);
    let spec = MockTorrentSpec { files: vec![("show/one.bin".into(), one)], polls_before_ready: 3, ..Default::default() };
    let (h, _dir) = Harness::with_spec("limit", spec).await;
    h.connect().await;
    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    h.core.set_download_limit(id, Some(96 * 1024)).await.unwrap();
    let first = Instant::now() + Duration::from_secs(60);
    while h.core.get_download(id).await.unwrap().summary.downloaded_bytes == 0 {
        assert!(Instant::now() < first, "nothing arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let s = h.core.get_download(id).await.unwrap().summary;
    assert!(s.state != DownloadState::Completed && s.downloaded_bytes < 1024 * 1024, "the limit did nothing: {} of {SIZE} bytes", s.downloaded_bytes);
    // At the old limit the rest would take some forty seconds more.
    h.core.set_download_limit(id, None).await.unwrap();
    let lifted = Instant::now();
    while h.core.get_download(id).await.unwrap().summary.state != DownloadState::Completed {
        assert!(lifted.elapsed() < Duration::from_secs(15), "the lifted limit did not reach the running download");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    h.core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_finds_the_remote_task_instead_of_making_another() {
    let spec = MockTorrentSpec { polls_before_ready: 40, ..Default::default() };
    let (h, dir) = Harness::with_spec("restart", spec).await;
    h.connect().await;
    let base = h.server.base.clone();

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    // Wait until the task exists on the provider's side.
    let deadline = Instant::now() + Duration::from_secs(30);
    while h.core.get_download(id).await.unwrap().debrid.and_then(|d| d.remote_id).is_none() {
        assert!(Instant::now() < deadline, "the remote task was never recorded");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // And until its files are chosen: the test marks it downloaded below,
    // which a provider only ever does after a selection. Shutting down in
    // between left a "downloaded" task with no links, a state no provider
    // produces (a restart before the selection finds the task still waiting
    // for one, and selects then).
    while h.mock.torrents().first().is_none_or(|t| t.selected.is_empty()) {
        assert!(Instant::now() < deadline, "the files were never chosen");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let first = h.mock.torrents();
    assert_eq!(first.len(), 1);

    h.core.shutdown().await.unwrap();
    drop(h.core);

    let core = start(&dir.0, &base).await;
    let kept = core.get_download(id).await.unwrap().debrid.expect("still a debrid job");
    assert_eq!(kept.remote_id, first[0].id.clone().into(), "the task it made is the task it comes back to");

    // Start it again; it must not submit a second one.
    h.mock.set_torrent_status(&first[0].id, "downloaded");
    core.start_download(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    assert_eq!(h.mock.torrents().len(), 1, "a second remote task was created");
    core.shutdown().await.unwrap();
}

/// A-02: a debrid torrent is kept beside its files. While the provider gets
/// it ready, a file of the user's takes a name the download is to have, next
/// to resume state of an attempt whose part file is gone: that file stays as
/// it is and the download's own is saved beside it. For a torrent of one file
/// and of several.
#[tokio::test]
async fn a_users_file_under_a_debrid_torrents_name_is_never_taken() {
    let one = vec![("solo.bin".to_string(), voltget_debrid::testing::payload(4096, 3))];
    let several = MockTorrentSpec::default().files;
    for (tag, files, theirs_at, saved_as) in [
        ("theirs-one", one, "", "solo.bin"),
        ("theirs-several", several, "one.bin", "show/one.bin"),
    ] {
        let spec = MockTorrentSpec { files, polls_before_ready: 100_000, ..Default::default() };
        let (h, _dir) = Harness::with_spec(tag, spec).await;
        h.connect().await;
        let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let remote = loop {
            if let Some(t) = h.mock.torrents().into_iter().find(|t| !t.selected.is_empty()) {
                break t;
            }
            assert!(Instant::now() < deadline, "{tag}: the files were never chosen");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        // Where the Core planned it: the file itself, or the torrent's folder.
        let planned = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
        let theirs = if theirs_at.is_empty() { planned } else { planned.join(theirs_at) };
        std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
        std::fs::write(&theirs, b"the user's own").unwrap();
        let bytes = h.mock.payload_of(saved_as).unwrap();
        let identity = voltget_core::probe::identity::ResourceIdentity {
            final_url: String::new(),
            size: bytes.len() as u64,
            validator: voltget_core::probe::identity::Validator::Strong("\"v1\"".into()),
            content_type: None,
            range_capable: true,
        };
        let under_way = voltget_core::resume::ResumeManifest::new("dl-old", format!("debrid-torrent:{HASH}:{saved_as}"), identity, theirs.clone());
        voltget_core::resume::ResumeStore::for_destination(&theirs).save_now(&under_way).unwrap();

        h.mock.set_torrent_status(&remote.id, "downloaded");
        until(&h.core, id, DownloadState::Completed).await;
        assert!(std::fs::read(&theirs).unwrap() == b"the user's own", "{tag}: the user's file was taken or changed");
        assert!(std::fs::read(voltget_core::naming::numbered(&theirs, 1)).unwrap() == bytes, "{tag}: the download's own file is saved beside it");
        // The download is the file it saved: a torrent of one file is there.
        let saved = voltget_core::naming::numbered(&theirs, 1);
        if theirs_at.is_empty() {
            assert_eq!(PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination), saved, "{tag}");
        }
        // Taken off the list with its files: the user's stays, its own go.
        h.core.remove(id, true).await.unwrap();
        assert_eq!(std::fs::read(&theirs).unwrap(), b"the user's own", "{tag}: Remove took the user's file");
        assert!(!saved.exists(), "{tag}: Remove left the download's own file behind");
    }
}

/// A-02: the same with a file of the user's that is exactly as long as the
/// download's. A length does not say whose file it is: it is not taken for
/// the download's, the download's own is fetched and saved beside it.
#[tokio::test]
async fn a_users_file_as_long_as_a_debrid_torrents_is_not_taken_for_it() {
    let one = vec![("solo.bin".to_string(), voltget_debrid::testing::payload(4096, 3))];
    let several = MockTorrentSpec::default().files;
    for (tag, files, theirs_at, saved_as) in [("long-one", one, "", "solo.bin"), ("long-several", several, "one.bin", "show/one.bin")] {
        let spec = MockTorrentSpec { files, polls_before_ready: 100_000, ..Default::default() };
        let (h, _dir) = Harness::with_spec(tag, spec).await;
        h.connect().await;
        let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let remote = loop {
            if let Some(t) = h.mock.torrents().into_iter().find(|t| !t.selected.is_empty()) {
                break t;
            }
            assert!(Instant::now() < deadline, "{tag}: the files were never chosen");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let planned = PathBuf::from(h.core.get_download(id).await.unwrap().summary.destination);
        let theirs = if theirs_at.is_empty() { planned } else { planned.join(theirs_at) };
        std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
        let bytes = h.mock.payload_of(saved_as).unwrap();
        let own = vec![9u8; bytes.len()];
        std::fs::write(&theirs, &own).unwrap();

        h.mock.set_torrent_status(&remote.id, "downloaded");
        until(&h.core, id, DownloadState::Completed).await;
        assert!(std::fs::read(&theirs).unwrap() == own, "{tag}: the user's file was taken or changed");
        let saved = voltget_core::naming::numbered(&theirs, 1);
        assert!(std::fs::read(&saved).is_ok_and(|b| b == bytes), "{tag}: the download is said to be complete and its file is not there");
        h.core.remove(id, true).await.unwrap();
        assert!(std::fs::read(&theirs).unwrap() == own && !saved.exists(), "{tag}");
        h.core.shutdown().await.unwrap();
    }
}

/// A-02: a file is the download's own by the record of it alone. Stopped
/// before that record was on disk, the next run still knows the file it saved
/// and does not fetch it again beside it.
#[tokio::test]
async fn a_file_saved_just_before_a_stop_is_not_fetched_again() {
    let spec = MockTorrentSpec { polls_before_ready: 100_000, ..Default::default() };
    let (h, dir) = Harness::with_spec("unsaved", spec).await;
    h.connect().await;
    let base = h.server.base.clone();
    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while h.mock.torrents().first().is_none_or(|t| t.selected.is_empty()) || h.core.get_download(id).await.unwrap().debrid.is_none_or(|d| d.files.is_empty()) {
        assert!(Instant::now() < deadline, "the files were never chosen");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // From here on nothing VoltGet records reaches the disk, as if it had
    // been ended before each save.
    let store = dir.0.join("state").join("voltget-jobs.json");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = std::fs::read(&store).unwrap();
    std::fs::remove_file(&store).unwrap();
    std::fs::create_dir(&store).unwrap();
    let remote = h.mock.torrents().remove(0);
    h.mock.set_torrent_status(&remote.id, "downloaded");
    until(&h.core, id, DownloadState::Completed).await;
    let _ = h.core.shutdown().await;
    drop(h.core);
    std::fs::remove_dir(&store).unwrap();
    std::fs::write(&store, before).unwrap();

    let core = start(&dir.0, &base).await;
    core.start_download(id).await.unwrap();
    until(&core, id, DownloadState::Completed).await;
    let mut there: Vec<String> = std::fs::read_dir(dir.0.join("downloads").join("show")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    there.sort();
    assert_eq!(there, ["one.bin", "two.bin"], "fetched again, or its resume files were left");
    core.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_torrent_the_provider_gives_up_on_fails_and_says_which_provider() {
    let spec = MockTorrentSpec { polls_before_ready: 20, ..Default::default() };
    let (h, _dir) = Harness::with_spec("remotefail", spec).await;
    h.connect().await;

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    // The provider gives up on a task it is fetching: once the files are
    // chosen. Forced any earlier, choosing them sets the task fetching again
    // (as the service does) and the test waited out its deadline on a task
    // that was never dead.
    let deadline = Instant::now() + Duration::from_secs(30);
    let remote = loop {
        if let Some(r) = h.mock.torrents().into_iter().find(|r| !r.selected.is_empty()) {
            break r;
        }
        assert!(Instant::now() < deadline, "nothing was submitted and chosen");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    h.mock.set_torrent_status(&remote.id, "dead");

    until(&h.core, id, DownloadState::Failed).await;
    let error = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    // VoltGet's own sentence, which the UI translates; never the provider's
    // status word.
    assert_eq!(error.message, "the debrid provider could not fetch that: nobody is sharing it any more");
    assert!(!error.message.contains("dead"), "{}", error.message);
}

#[tokio::test]
async fn cancelling_leaves_the_users_remote_task_alone() {
    let spec = MockTorrentSpec { polls_before_ready: 200, ..Default::default() };
    let (h, _dir) = Harness::with_spec("cancel", spec).await;
    h.connect().await;

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while h.mock.torrents().is_empty() {
        assert!(Instant::now() < deadline, "nothing was submitted");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.core.cancel(id).await.unwrap();
    until(&h.core, id, DownloadState::Cancelled).await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.mock.torrents().len(), 1, "VoltGet deleted something from the user's account");
}

#[tokio::test]
async fn a_native_torrent_and_a_debrid_one_for_the_same_hash_are_different_jobs() {
    let (h, _dir) = Harness::new("identity").await;
    h.connect().await;

    let native = h.core.create_download({
        let mut r = torrent_request(DownloadRoute::Native, None);
        r.start_immediately = false;
        r
    })
    .await
    .unwrap();
    let debrid = h.core.create_download({
        let mut r = torrent_request(DownloadRoute::Debrid, None);
        r.start_immediately = false;
        r
    })
    .await
    .unwrap();
    assert_ne!(native, debrid, "the two are not the same download");

    // Asking for the same one twice still gives back the first.
    let again = h.core.create_download({
        let mut r = torrent_request(DownloadRoute::Debrid, None);
        r.start_immediately = false;
        r
    })
    .await
    .unwrap();
    assert_eq!(again, debrid);

    // And they never write to the same place.
    let a = h.core.get_download(native).await.unwrap().summary.destination;
    let b = h.core.get_download(debrid).await.unwrap().summary.destination;
    assert_ne!(a, b, "two jobs pointed at one folder");
}

#[tokio::test]
async fn a_provider_that_names_a_file_outside_the_folder_is_refused() {
    let spec = MockTorrentSpec {
        name: "hostile".into(),
        files: vec![
            ("hostile/fine.bin".into(), voltget_debrid::testing::payload(64, 1)),
            ("../../../evil.exe".into(), voltget_debrid::testing::payload(64, 2)),
        ],
        ..Default::default()
    };
    let (h, dir) = Harness::with_spec("traversal", spec).await;
    h.connect().await;

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    until(&h.core, id, DownloadState::Failed).await;

    assert!(!dir.0.parent().unwrap().join("evil.exe").exists(), "something was written outside the folder");
    assert!(!h.dir.join("evil.exe").exists());
    let error = h.core.get_download(id).await.unwrap().summary.error.unwrap();
    assert!(error.message.contains("will not write"), "{}", error.message);
}

#[tokio::test]
async fn a_name_the_provider_reports_is_sanitised_before_it_becomes_a_path() {
    // The account is authenticated; the hoster behind it is not, and the
    // file name comes from the hoster. It used to be joined to the download
    // folder exactly as given, which is the one naming route in VoltGet that
    // skipped the sanitiser every other one goes through.
    let cases: [(&str, &str); 7] = [
        // A device name is not a file: opening `NUL` talks to a device.
        ("NUL", "_NUL"),
        ("CON.txt", "_CON.txt"),
        // A colon opens an alternate data stream rather than a file.
        ("payload.bin:hidden", "payload.bin_hidden"),
        // Windows drops a trailing dot, so this and `evil.exe` are one file.
        ("evil.exe. ", "evil.exe"),
        // A direction override reads as `payloadexe.bin` wherever it is shown.
        ("payload\u{202e}nib.exe", "payload_nib.exe"),
        // A separator is a separator in either notation. This one is
        // reduced twice over: the provider adapter keeps only the last
        // segment of whatever it is handed, and the sanitiser would map
        // any separator that survived it. Either way what is left is one
        // component, inside the folder.
        ("..\\..\\evil.exe", "evil.exe"),
        ("../../evil2.exe", "evil2.exe"),
    ];

    for (claimed, expected) in cases {
        let (h, dir) = Harness::new("hostile-name").await;
        h.connect().await;
        h.mock.set_unrestrict_name(claimed);

        let id = h.core.create_download(request(&h.server.hoster_link(), DownloadRoute::Debrid)).await.unwrap();
        until(&h.core, id, DownloadState::Completed).await;

        let summary = h.core.get_download(id).await.unwrap().summary;
        assert_eq!(summary.file_name, expected, "claimed {claimed:?}");

        // The name is one component, and it landed inside the folder.
        let written = PathBuf::from(&summary.destination);
        assert_eq!(written.parent(), Some(h.downloads().as_path()), "claimed {claimed:?} -> {written:?}");
        assert!(written.is_file(), "claimed {claimed:?} wrote nothing at {written:?}");
        assert!(!dir.0.parent().unwrap().join("evil.exe").exists(), "something escaped for {claimed:?}");

        h.core.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn a_debrid_job_waiting_on_the_provider_does_not_hold_a_queue_slot() {
    let spec = MockTorrentSpec { polls_before_ready: 200, ..Default::default() };
    let (h, _dir) = Harness::with_spec("queue", spec).await;
    h.connect().await;
    h.core.set_queue_max_active(voltget_app_api::QueueId::MAIN, 1).await.unwrap();
    h.mock.set_link_payload("payload.bin", voltget_debrid::testing::payload(4096, 7));

    // One torrent, which will sit on the provider for a long time.
    let slow = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while h
        .core
        .get_download(slow)
        .await
        .unwrap()
        .debrid
        .map(|d| d.phase != DebridPhase::PreparingRemotely)
        .unwrap_or(true)
    {
        assert!(Instant::now() < deadline, "it never reached the provider");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // An ordinary download in the same queue of one still runs.
    let url = format!("{}/dl/payload.bin", h.server.base);
    let ordinary = h.core.create_download(request(&url, DownloadRoute::Native)).await.unwrap();
    until(&h.core, ordinary, DownloadState::Completed).await;
}

#[tokio::test]
async fn a_debrid_downloads_signed_link_is_never_stored_or_reported() {
    let (h, dir) = Harness::new("signed").await;
    h.connect().await;

    let id = h.core.create_download(request(&h.server.hoster_link(), DownloadRoute::Auto)).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;

    let details = h.core.get_download(id).await.unwrap();
    assert_eq!(details.final_url, None, "the signed link would have been shown in Properties");
    assert_eq!(details.summary.url, h.server.hoster_link(), "the row keeps the link the user gave us");

    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    assert!(!store.contains("/dl/payload.bin"), "the signed link is in the job store");
}

/// A-01: a service's torrent keeps the adapter it was started on. A VPN that
/// connects while the provider still works on it sends it back to its queue
/// and it goes on through the VPN, with the same remote task. While a file
/// arrives that its server cannot resume, it is left to finish: stopped, it
/// would lose what it has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vpn_that_connects_takes_over_a_debrid_torrent_only_when_nothing_is_lost() {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use voltget_core::interfaces::DefaultRoutes;
    const VPN: u32 = 932;
    let routed = |cfg: &mut CoreConfig, route: Arc<AtomicU32>| {
        quick_retries(cfg);
        let vpn = NetInterface { id: InterfaceId::new(VPN), ipv6_if_index: VPN, name: "WireGuard".into(), kind: InterfaceKind::Vpn, has_gateway: false, ..adapter() };
        cfg.interfaces = InterfaceSource::Fixed(vec![adapter(), vpn]);
        cfg.route_probe = Some(Arc::new(move || DefaultRoutes { v4: Some(route.load(Ordering::SeqCst)), v6: None }));
    };
    // How often the download went back to its queue so far.
    let requeued = |events: &mut tokio::sync::broadcast::Receiver<voltget_app_api::CoreEvent>, id: DownloadId| {
        let mut n = 0;
        while let Ok(event) = events.try_recv() {
            if let voltget_app_api::CoreEvent::DownloadStateChanged { id: of, state: DownloadState::Queued, .. } = event {
                n += usize::from(of == id);
            }
        }
        n
    };

    // Waiting on the provider.
    let route = Arc::new(AtomicU32::new(931));
    let asked = route.clone();
    let spec = MockTorrentSpec { polls_before_ready: 1000, ..Default::default() };
    let (h, _dir) = Harness::configured("vpn-waits", spec, |cfg| routed(cfg, asked)).await;
    h.connect().await;
    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while h.mock.torrents().first().is_none_or(|t| t.selected.is_empty()) {
        assert!(Instant::now() < deadline, "the files were never chosen");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut events = h.core.subscribe_events();
    route.store(VPN, Ordering::SeqCst);
    while requeued(&mut events, id) == 0 {
        assert!(Instant::now() < deadline, "it stayed on the card");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let remote = h.mock.torrents().remove(0);
    h.mock.set_torrent_status(&remote.id, "downloaded");
    until(&h.core, id, DownloadState::Completed).await;
    assert_eq!(h.mock.torrents().len(), 1, "a second remote task was made");
    h.core.shutdown().await.unwrap();

    // A file under way that cannot be resumed: the stand-in serves no ranges.
    let route = Arc::new(AtomicU32::new(931));
    let asked = route.clone();
    let one = voltget_debrid::testing::payload(1024 * 1024, 3);
    let spec = MockTorrentSpec { files: vec![("show/one.bin".into(), one)], ..Default::default() };
    let (h, _dir) = Harness::configured("vpn-file", spec, |cfg| routed(cfg, asked)).await;
    h.connect().await;
    let mut req = torrent_request(DownloadRoute::Debrid, None);
    req.policy.limit_bps = Some(256 * 1024);
    let id = h.core.create_download(req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while h.core.get_download(id).await.unwrap().summary.downloaded_bytes == 0 {
        assert!(Instant::now() < deadline, "nothing arrived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut events = h.core.subscribe_events();
    route.store(VPN, Ordering::SeqCst);
    until(&h.core, id, DownloadState::Completed).await;
    assert_eq!(requeued(&mut events, id), 0, "it was stopped, and what it had was lost");
    h.core.shutdown().await.unwrap();
}

/// The service took the torrent but the answer never came back. Submitting
/// again would make a second task on the user's account; VoltGet looks for
/// the one it made instead.
#[tokio::test]
async fn a_submission_whose_answer_was_lost_is_found_rather_than_repeated() {
    let (h, _dir) = Harness::configured("lostreply", MockTorrentSpec::default(), quick_retries).await;
    h.connect().await;
    h.mock.set_duplicates(true);
    h.mock.lose_next_add_reply();

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;
    assert_eq!(h.mock.torrents().len(), 1, "a second remote task was made");
    let adds = h.mock.requests().iter().filter(|r| r.url.contains("/torrents/addMagnet")).count();
    assert_eq!(adds, 1, "a submission is never sent twice");
}

/// A provider failing for a while — while submitting, or while polling a task
/// that takes hours — is waited out. Before, the retry was planned and then
/// overwritten, and the download sat in its queue for ever.
#[tokio::test]
async fn a_provider_having_a_bad_moment_is_waited_out() {
    let spec = MockTorrentSpec { polls_before_ready: 3, ..Default::default() };
    let (h, _dir) = Harness::configured("busy", spec, quick_retries).await;
    h.connect().await;

    // Every attempt at looking up the account's tasks fails at first: the
    // job fails for now, retries, and gets there.
    h.mock.busy_for(4);
    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while h.mock.torrents().is_empty() {
        assert!(Instant::now() < deadline, "never submitted");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // And while the task is being prepared, a few failed polls in a row.
    h.mock.busy_for(4);
    until(&h.core, id, DownloadState::Completed).await;
    assert_eq!(h.mock.torrents().len(), 1);
}

/// The user deleted the task on the provider's website. VoltGet does not ask
/// about it for ever: it forgets it and submits again.
#[tokio::test]
async fn a_task_the_provider_no_longer_has_is_submitted_again() {
    let spec = MockTorrentSpec { polls_before_ready: 400, ..Default::default() };
    let (h, _dir) = Harness::configured("gone", spec, quick_retries).await;
    h.connect().await;

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let first = loop {
        if let Some(r) = h.core.get_download(id).await.unwrap().debrid.and_then(|d| d.remote_id) {
            break r;
        }
        assert!(Instant::now() < deadline, "the remote task was never recorded");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    h.mock.set_spec(MockTorrentSpec::default());
    h.mock.delete_torrent(&first);

    until(&h.core, id, DownloadState::Completed).await;
    let now = h.core.get_download(id).await.unwrap().debrid.unwrap().remote_id.unwrap();
    assert_ne!(now, first, "it kept asking about a task that is gone");
    assert_eq!(h.mock.torrents().len(), 1);
}

/// A remote task that never moves — a dead torrent the provider is still
/// "downloading" — fails after the allowance instead of waiting for ever.
/// It is not retried by itself: the same task would still be dead.
#[tokio::test]
async fn a_remote_task_that_never_moves_stops_being_waited_for() {
    let spec = MockTorrentSpec { polls_before_ready: 10_000, ..Default::default() };
    let (h, _dir) = Harness::configured("stall", spec, |cfg| {
        quick_retries(cfg);
        cfg.debrid_stall = Duration::from_secs(1);
    })
    .await;
    h.connect().await;

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    until(&h.core, id, DownloadState::Failed).await;
    let d = h.core.get_download(id).await.unwrap();
    let error = d.summary.error.unwrap();
    assert!(error.message.contains("no progress"), "{}", error.message);
    assert!(!error.retryable);
    assert!(d.debrid.unwrap().remote_id.is_some(), "Retry asks about the same task again");
}

/// Pausing while the provider is slow to answer does not wait for the
/// answer.
#[tokio::test]
async fn pausing_does_not_wait_for_a_slow_provider() {
    let spec = MockTorrentSpec { polls_before_ready: 400, ..Default::default() };
    let (h, _dir) = Harness::configured("pauseslow", spec, quick_retries).await;
    h.connect().await;

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while h.core.get_download(id).await.unwrap().debrid.and_then(|d| d.remote_id).is_none() {
        assert!(Instant::now() < deadline, "the remote task was never recorded");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The next poll is told to come back in twenty seconds, and the provider
    // layer honours that inside the call.
    let before = h.mock.call_count();
    h.mock.rate_limit_next(20);
    let deadline = Instant::now() + Duration::from_secs(20);
    while h.mock.call_count() <= before {
        assert!(Instant::now() < deadline, "never polled again");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let asked = Instant::now();
    h.core.pause(id).await.unwrap();
    until(&h.core, id, DownloadState::Paused).await;
    assert!(asked.elapsed() < Duration::from_secs(2), "the pause waited {:?}", asked.elapsed());
}

/// The user chose one file of a `.torrent`; the provider lists that
/// torrent's files in another order. The file fetched is the one chosen,
/// matched by its name and size, not the one in the same position.
#[tokio::test]
async fn a_torrents_files_are_matched_by_name_and_size_not_by_position() {
    let a = voltget_debrid::testing::payload(1500, 11);
    let b = voltget_debrid::testing::payload(2500, 12);
    let spec = MockTorrentSpec {
        name: "pair".into(),
        files: vec![("pair/b.bin".into(), b.clone()), ("pair/a.bin".into(), a.clone())],
        ..Default::default()
    };
    let (h, dir) = Harness::with_spec("matchfiles", spec).await;
    h.connect().await;
    let made = voltget_torrent::testing::make_torrent(&dir.0.join("src"), "pair", &[("a.bin", a.clone()), ("b.bin", b.clone())])
        .await
        .unwrap();
    let info = voltget_torrent::TorrentInfo::from_bytes(&made.bytes).unwrap();
    let a_index = info.files.iter().position(|f| f.path.last().map(String::as_str) == Some("a.bin")).unwrap();
    assert_eq!(a_index, 0, "a.bin is first in the .torrent");

    let mut req = CreateDownloadRequest::new(format!("magnet:?xt=urn:btih:{}&dn=pair", info.info_hash.to_hex()), "");
    req.torrent = Some(TorrentRequest { torrent_file: Some(made.bytes.to_vec()), files: Some(vec![a_index]) });
    req.policy.route = Some(DownloadRoute::Debrid);
    req.start_immediately = true;
    let id = h.core.create_download(req).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;

    assert_eq!(std::fs::read(h.downloads().join("pair").join("a.bin")).unwrap(), a, "the wrong file's bytes landed");
    assert!(!h.downloads().join("pair").join("b.bin").exists(), "the file in a.bin's position was fetched");
    let remote = h.mock.torrents().into_iter().next().unwrap();
    assert_eq!(remote.selected, vec![2], "a.bin is the provider's second file");
}

/// The provider stops accepting the account while it is in use. Settings
/// says so; nothing more is routed through it (Auto goes direct and says
/// why, an explicit choice fails without asking); verifying it again, once
/// it works, puts it back.
#[tokio::test]
async fn an_account_the_provider_stops_accepting_needs_attention() {
    let (h, _dir) = Harness::new("revoked").await;
    h.connect().await;
    h.mock.revoke_token(true);

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    until(&h.core, id, DownloadState::Failed).await;
    assert_eq!(
        h.core.settings().await.debrid.unwrap().attention,
        Some(voltget_app_api::DebridAttention::TokenRejected)
    );

    // Auto, for a host the account serves: direct, with the reason kept.
    let link = h.core.create_download(request(&h.server.hoster_link(), DownloadRoute::Auto)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let note = h.core.get_download(link).await.unwrap().debrid.and_then(|d| d.note);
        if note.is_some() {
            assert_eq!(note, Some(voltget_app_api::DebridNote::AccountNeedsAttention));
            break;
        }
        assert!(Instant::now() < deadline, "no reason was recorded");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The account by name: refused without asking the provider again.
    let asked = h.mock.call_count();
    let again = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    until(&h.core, again, DownloadState::Failed).await;
    assert_eq!(h.mock.call_count(), asked, "a refused account was asked again");

    h.mock.revoke_token(false);
    h.core.verify_debrid().await.unwrap();
    assert_eq!(h.core.settings().await.debrid.unwrap().attention, None);
}

/// The account's own refusal fails the download and marks the account in
/// one update: whoever hears that the download failed finds the reason in
/// Settings already, never a moment later.
///
/// Read the instant the failure is announced. This runtime has one thread,
/// so the Core's task is parked at its next await after sending the event
/// (saving the job store) and cannot run until the reads below are done:
/// anything it would do only after announcing is not done yet.
#[tokio::test]
async fn a_download_failed_by_the_account_is_never_seen_without_its_reason() {
    let (h, _dir) = Harness::new("revoked-order").await;
    h.connect().await;
    h.mock.revoke_token(true);
    let mut events = h.core.subscribe_events();

    let id = h.core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, events.recv()).await {
            Ok(Ok(voltget_app_api::CoreEvent::DownloadStateChanged { id: got, state, .. })) if got == id && state == DownloadState::Failed => break,
            Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            other => panic!("the download was never announced as failed: {other:?}"),
        }
    }
    assert_eq!(
        h.core.settings().await.debrid.unwrap().attention,
        Some(voltget_app_api::DebridAttention::TokenRejected),
        "the download was seen failed before the account was marked"
    );
    assert_eq!(h.core.get_download(id).await.unwrap().summary.state, DownloadState::Failed);
}

/// The account's link has run out by the time it is used. VoltGet asks for a
/// fresh one straight away and finishes, and says it did.
#[tokio::test]
async fn a_link_that_has_run_out_is_renewed_and_the_download_finishes() {
    let (h, _dir) = Harness::configured("expired", MockTorrentSpec::default(), quick_retries).await;
    h.connect().await;
    h.mock.expire_next_downloads(1, 410);

    let id = h.core.create_download(request(&h.server.hoster_link(), DownloadRoute::Debrid)).await.unwrap();
    until(&h.core, id, DownloadState::Completed).await;
    let d = h.core.get_download(id).await.unwrap();
    assert_eq!(d.debrid.unwrap().note, Some(voltget_app_api::DebridNote::LinkRenewed));
    let unrestricts = h.mock.requests().iter().filter(|r| r.url.contains("/unrestrict/link")).count();
    assert_eq!(unrestricts, 2, "a fresh link was asked for once");
}

// Audit run 3 (lead debrid-torrent-fetch_one-default-context-allows-local). Written to fail on 88384489 and pass once fixed.
/// A torrent's files come from links the provider generated: as untrusted as
/// a link on a page. They may reach this computer only when the provider's
/// API is itself here, as a single debrid link may. Here the API is a name
/// only the proxy resolves (not this computer, as far as VoltGet can tell),
/// and its file links name 127.0.0.1: nothing may be fetched from them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_providers_torrent_links_never_reach_this_computer() {
    let dir = scratch("torrent-local-links");
    let mock = MockProvider::new();
    // The mock names its file links after where it serves: 127.0.0.1.
    let server = mock.serve().await.unwrap();
    let proxy = voltget_testserver::TestProxy::start(voltget_testserver::TestProxyKind::Http, None).await.unwrap();
    proxy.stats.names.lock().unwrap().insert("api.debrid.example".into(), server.addr);
    let api = format!("http://api.debrid.example:{}/rest/1.0", server.addr.port());
    let core = start(&dir.0, &api).await;
    core.set_proxy(Some(voltget_app_api::ProxyInput {
        kind: voltget_app_api::ProxyKind::Http,
        host: "127.0.0.1".into(),
        port: proxy.port(),
        username: None,
        password: None,
        windows_sign_in: false,
        plain_http_via_get: false,
    }))
    .await
    .unwrap();
    core.connect_debrid(DebridProvider::RealDebrid, MockProvider::TOKEN.into()).await.unwrap();
    core.set_debrid_enabled(true).await.unwrap();
    // Precondition: the provider was reached by its name, through the proxy.
    assert!(proxy.stats.targets.lock().unwrap().iter().any(|t| t.starts_with("api.debrid.example:")), "the API was not reached through the proxy");

    let id = core.create_download(torrent_request(DownloadRoute::Debrid, None)).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let s = loop {
        let s = core.get_download(id).await.unwrap().summary;
        if s.state == DownloadState::Completed || s.error.is_some() {
            break s;
        }
        assert!(Instant::now() < deadline, "neither finished nor refused: {:?}", s.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let fetched: Vec<String> = mock.requests().iter().filter(|r| r.url.contains("/dl/")).map(|r| r.url.clone()).collect();
    assert_ne!(s.state, DownloadState::Completed, "a remote provider's links to 127.0.0.1 were fetched: {fetched:?}");
    for name in ["one.bin", "two.bin"] {
        let path = dir.0.join("downloads").join("show").join(name);
        assert!(!path.exists(), "{path:?} came from this computer");
    }
    assert!(fetched.is_empty(), "the provider's link reached this computer: {fetched:?}");
    core.shutdown().await.unwrap();
    drop(server);
}
