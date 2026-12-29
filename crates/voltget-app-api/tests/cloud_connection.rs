// SPDX-License-Identifier: AGPL-3.0-only
//! Cloud connection status and Test Connection in the Core, for every
//! provider: the state machine's rules (a saved account is not a connected
//! one; refused is not unreachable; a check counts only for what it checked;
//! one check at a time per destination), the new providers' sign-ins and
//! their status after them, and status across a restart.
//!
//! Every provider here is `voltget_cloud::testing::FakeCloud`, in memory: it
//! models each documented API, it is not the provider. Real-provider
//! validation needs real accounts and is recorded as external.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::cloud::{CloudApps, CloudAttention, CloudDestinationInput, CloudSecretInput, CloudSignInStart, CloudSignInState, ExportState, SignInKind, TokenServiceApp};
use voltget_app_api::cloud_status::{CloudConnection, ConnectionState};
use voltget_app_api::{CoreConfig, CoreEvent, CreateDownloadRequest, DownloadState, InterfaceSource, VoltGetCore};
use voltget_cloud::connect::Access;
use voltget_cloud::mediafire::MediaFireApp;
use voltget_cloud::testing::{self, FakeCloud};
use voltget_cloud::{CloudRequest, CloudResponse, CloudTransport, Conflict, OAuthClient, ProviderKind, Target, TransportError};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(968),
        ipv6_if_index: 968,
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

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Dir {
    let d = std::env::temp_dir().join(format!("voltget-cloud-conn-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Dir(d)
}

/// The fakes, each request held back `delay_ms` (0: none), counted.
struct Slow {
    fake: Arc<FakeCloud>,
    delay_ms: AtomicU64,
    sent: AtomicU64,
}

impl CloudTransport for Slow {
    fn send<'a>(&'a self, request: CloudRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<CloudResponse, TransportError>> + Send + 'a>> {
        Box::pin(async move {
            self.sent.fetch_add(1, Ordering::SeqCst);
            let d = self.delay_ms.load(Ordering::SeqCst);
            if d > 0 {
                tokio::time::sleep(Duration::from_millis(d)).await;
            }
            self.fake.send(request).await
        })
    }
}

fn apps() -> CloudApps {
    let client = OAuthClient { client_id: testing::CLIENT_ID.into(), client_secret: None };
    CloudApps {
        google: Some(client.clone()),
        microsoft: Some(client.clone()),
        dropbox: Some(client.clone()),
        box_com: Some(TokenServiceApp { client: client.clone(), service: "https://tokens.fake".into() }),
        pcloud: Some(TokenServiceApp { client, service: "https://tokens.fake".into() }),
        mediafire: Some(MediaFireApp { application_id: testing::MF_APP.into(), api_key: None }),
    }
}

async fn start(dir: &Path, t: &Arc<Slow>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.network_probe = Some(Arc::new(|| true));
    cfg.cloud_apps = apps();
    cfg.cloud_transport = Some(t.clone());
    cfg.cloud_endpoints = Some(testing::endpoints());
    cfg.cloud_chunk_override = Some(320 * 1024);
    VoltGetCore::start(cfg).await.unwrap()
}

fn slow(fake: &Arc<FakeCloud>) -> Arc<Slow> {
    Arc::new(Slow { fake: fake.clone(), delay_ms: AtomicU64::new(0), sent: AtomicU64::new(0) })
}

fn input(label: &str, target: Target) -> CloudDestinationInput {
    CloudDestinationInput { label: label.into(), target, conflict: Conflict::KeepBoth }
}

fn webdav(folder: &str) -> Target {
    Target::WebDav { endpoint: testing::DAV_ENDPOINT.into(), folder: folder.into(), private_network: false }
}

fn dav_password(p: &str) -> CloudSecretInput {
    CloudSecretInput::WebDavPassword { username: testing::DAV_USER.into(), password: p.into() }
}

fn s3() -> (Target, CloudSecretInput) {
    (
        Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: "exports/".into(), path_style: true },
        CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
    )
}

async fn status(core: &VoltGetCore, id: u32) -> Option<CloudConnection> {
    core.cloud_connections().await.into_iter().find(|c| c.destination == id)
}

async fn wait_status(core: &VoltGetCore, id: u32, what: &str, ok: impl Fn(&CloudConnection) -> bool) -> CloudConnection {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(c) = status(core, id).await.filter(|c| ok(c)) {
            return c;
        }
        assert!(Instant::now() < deadline, "{what}: {:?}", status(core, id).await);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_provider_is_listed_with_how_it_connects() {
    let dir = scratch("list");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &slow(&fake)).await;
    let list = core.cloud_providers();
    let kinds: Vec<ProviderKind> = list.iter().map(|p| p.provider).collect();
    assert_eq!(kinds, ProviderKind::ALL.to_vec(), "ten providers, and MEGA shown as not shipped");
    let how = |p: ProviderKind| list.iter().find(|x| x.provider == p).unwrap().sign_in;
    assert_eq!(how(ProviderKind::Nextcloud), SignInKind::ServerLogin);
    assert_eq!(how(ProviderKind::WebDav), SignInKind::UserPassword);
    assert_eq!(how(ProviderKind::MediaFire), SignInKind::EmailPassword);
    assert_eq!(how(ProviderKind::Box), SignInKind::PasteCode);
    assert_eq!(how(ProviderKind::PCloud), SignInKind::PasteCode);
    assert_eq!(how(ProviderKind::Mega), SignInKind::Unavailable);
    core.shutdown().await.unwrap();
    // A build without the registrations says so, rather than offering them.
    let dir = scratch("list-bare");
    let mut cfg = CoreConfig::new(dir.0.join("state"), dir.0.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    let bare = VoltGetCore::start(cfg).await.unwrap();
    for p in [ProviderKind::Box, ProviderKind::PCloud, ProviderKind::MediaFire, ProviderKind::GoogleDrive] {
        let info = bare.cloud_providers().into_iter().find(|x| x.provider == p).unwrap();
        assert_eq!(info.sign_in, SignInKind::Unavailable, "{p}");
        assert!(info.note.is_some(), "{p}: says why");
    }
    bare.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saved_is_not_connected_until_checked_and_a_restart_checks_again() {
    let dir = scratch("restart");
    let fake = Arc::new(FakeCloud::new());
    let t = slow(&fake);
    let core = start(&dir.0, &t).await;
    let mut events = core.subscribe_events();
    let id = core.add_cloud_destination(None, input("NAS", webdav("VoltGet")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    let c = status(&core, id).await.unwrap();
    assert_eq!(c.state, ConnectionState::Connected, "checked with the server when it was added: {c:?}");
    assert_eq!(c.access, Some(Access::WillBeCreated), "the folder is made by the first export, not by the test");
    assert_eq!(c.account.as_deref(), Some(testing::DAV_USER));
    assert!(fake.with_ext(|e| e.dav_dirs.len() == 2), "the test made nothing");
    let mut saw = false;
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
        if matches!(ev, CoreEvent::CloudConnection(ref c) if c.destination == id && c.state == ConnectionState::Connected) {
            saw = true;
        }
    }
    assert!(saw, "the shells were told");
    let verified = c.verified_unix;
    core.shutdown().await.unwrap();

    // Restart: the saved destination is not taken as connected.
    let core = start(&dir.0, &t).await;
    let c = status(&core, id).await.unwrap();
    assert_eq!(c.state, ConnectionState::Unverified, "{c:?}");
    assert_eq!(c.verified_unix, verified, "when it was last verified is kept");
    assert!(c.access.is_none() && c.checked_unix.is_none());
    // The Cloud page opening checks what is unverified, once.
    let before = t.sent.load(Ordering::SeqCst);
    assert_eq!(core.refresh_cloud_connections().await, 1);
    wait_status(&core, id, "checked again", |c| c.state == ConnectionState::Connected).await;
    let after = t.sent.load(Ordering::SeqCst);
    assert!(after > before);
    // Fresh now: asking again does not ask the server again.
    assert_eq!(core.refresh_cloud_connections().await, 0);
    assert_eq!(t.sent.load(Ordering::SeqCst), after);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_credentials_ask_for_a_sign_in_and_an_outage_keeps_the_account() {
    let dir = scratch("refused");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &slow(&fake)).await;
    let id = core.add_cloud_destination(None, input("NAS", webdav("VoltGet")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    let secrets = std::fs::read(dir.0.join("state").join("cloud-secrets.json")).unwrap();

    // The server is down: Offline, the account kept exactly, back-off set.
    fake.state.lock().unwrap().offline_after = Some(0);
    let c = core.test_cloud_destination(id).await.unwrap();
    assert_eq!(c.state, ConnectionState::Offline, "{c:?}");
    assert!(c.retry_unix.is_some(), "not checked again on its own at once");
    assert_eq!(c.account.as_deref(), Some(testing::DAV_USER), "what was known is kept");
    assert_eq!(std::fs::read(dir.0.join("state").join("cloud-secrets.json")).unwrap(), secrets, "an outage changes no credentials");
    assert_eq!(core.refresh_cloud_connections().await, 0, "backing off");
    assert_eq!(core.cloud_destinations().await[0].attention, None, "an outage is not a refused sign-in");

    // Back up, but the password was changed at the server: AuthRequired.
    fake.state.lock().unwrap().offline_after = None;
    fake.with_ext(|e| e.dav_revoked = true);
    let c = core.test_cloud_destination(id).await.unwrap();
    assert_eq!(c.state, ConnectionState::AuthRequired);
    assert_eq!(c.error.as_ref().map(|e| e.code.as_str()), Some("auth_required"));
    assert_eq!(core.cloud_destinations().await[0].attention, Some(CloudAttention::SignInAgain));
    assert!(!format!("{c:?}").contains(testing::DAV_PASSWORD), "no secret in a status");

    // A new password: connected again, and the sign-in request answered.
    fake.with_ext(|e| e.dav_revoked = false);
    core.add_cloud_destination(Some(id), input("NAS", webdav("VoltGet")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    assert_eq!(status(&core, id).await.unwrap().state, ConnectionState::Connected);
    assert_eq!(core.cloud_destinations().await[0].attention, None);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_check_at_a_time_and_a_check_counts_only_for_what_it_checked() {
    let dir = scratch("races");
    let fake = Arc::new(FakeCloud::new());
    let t = slow(&fake);
    let core = Arc::new(start(&dir.0, &t).await);
    let id = core.add_cloud_destination(None, input("NAS", webdav("VoltGet")), dav_password(testing::DAV_PASSWORD)).await.unwrap();

    // Two asks at once share one check.
    t.delay_ms.store(150, Ordering::SeqCst);
    let before = t.sent.load(Ordering::SeqCst);
    let (a, b) = tokio::join!(core.test_cloud_destination(id), core.test_cloud_destination(id));
    assert_eq!(a.unwrap().state, ConnectionState::Connected);
    assert_eq!(b.unwrap().state, ConnectionState::Connected);
    let one_check = t.sent.load(Ordering::SeqCst) - before;
    let before = t.sent.load(Ordering::SeqCst);
    core.test_cloud_destination(id).await.unwrap();
    assert_eq!(t.sent.load(Ordering::SeqCst) - before, one_check, "two asks cost one check");

    // Edited while a check of the old place runs: the old answer is dropped
    // and the new place is what is shown.
    fake.with_ext(|e| {
        e.dav_dirs.insert("dav.fake/dav/ReadOnly/".into());
        e.dav_read_only.insert("dav.fake/dav/ReadOnly/".into());
    });
    let racing = {
        let core = core.clone();
        tokio::spawn(async move { core.test_cloud_destination(id).await })
    };
    tokio::time::sleep(Duration::from_millis(60)).await;
    core.update_cloud_destination(id, input("NAS", webdav("ReadOnly"))).await.unwrap();
    let _ = racing.await;
    let c = wait_status(&core, id, "the new place checked", |c| matches!(c.state, ConnectionState::Limited)).await;
    assert!(matches!(c.access, Some(Access::Unavailable { .. })), "connected account, unusable place: {c:?}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(status(&core, id).await.unwrap().state, ConnectionState::Limited, "no stale answer replaced it");

    // Cancelled: back to what it was.
    let racing = {
        let core = core.clone();
        tokio::spawn(async move { core.test_cloud_destination(id).await })
    };
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(core.cancel_cloud_test(id).await);
    let c = racing.await.unwrap().unwrap();
    assert_eq!(c.state, ConnectionState::Limited, "{c:?}");

    // Removed while a check runs: nothing about it comes back.
    let racing = {
        let core = core.clone();
        tokio::spawn(async move { core.test_cloud_destination(id).await })
    };
    tokio::time::sleep(Duration::from_millis(40)).await;
    core.remove_cloud_destination(id).await.unwrap();
    let _ = racing.await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(status(&core, id).await.is_none(), "a removed destination has no status");
    assert!(core.cloud_connections().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_form_is_tested_before_saving_and_saved_without_sending_the_password_again() {
    let dir = scratch("form");
    let fake = Arc::new(FakeCloud::new());
    let t = slow(&fake);
    let core = start(&dir.0, &t).await;
    // A wrong password: said, with what to do; nothing saved.
    let r = core.test_cloud_connection(input("NAS", webdav("VoltGet")), dav_password("wrong")).await.unwrap();
    assert_eq!(r.connection.state, ConnectionState::AuthRequired);
    assert!(r.handle.is_none());
    assert!(core.cloud_destinations().await.is_empty());
    // The right one: a handle that saves it.
    let r = core.test_cloud_connection(input("NAS", webdav("VoltGet")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    assert_eq!(r.connection.state, ConnectionState::Connected);
    let handle = r.handle.unwrap();
    // A form changed after its test is tested again.
    assert!(core.add_cloud_destination(None, input("NAS", webdav("Other")), CloudSecretInput::Tested { handle }).await.is_err());
    let r = core.test_cloud_connection(input("NAS", webdav("VoltGet")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    let before = t.sent.load(Ordering::SeqCst);
    let id = core.add_cloud_destination(None, input("NAS", webdav("VoltGet")), CloudSecretInput::Tested { handle: r.handle.unwrap() }).await.unwrap();
    assert_eq!(t.sent.load(Ordering::SeqCst), before, "saved from the test, nothing sent again");
    assert_eq!(status(&core, id).await.unwrap().state, ConnectionState::Connected);
    // A handle is used once.
    assert!(core.add_cloud_destination(None, input("NAS", webdav("VoltGet")), CloudSecretInput::Tested { handle: r.handle.unwrap() }).await.is_err());
    core.shutdown().await.unwrap();
}

async fn finished_download(core: &VoltGetCore, origin: &TestOrigin, name: &str) -> voltget_app_api::DownloadId {
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some(name.into());
    let id = core.create_download(req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while core.get_download(id).await.unwrap().summary.state != DownloadState::Completed {
        assert!(Instant::now() < deadline, "the download never completed");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_export_shows_the_connection_and_a_test_never_exports() {
    let dir = scratch("export");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &slow(&fake)).await;
    let (target, keys) = s3();
    let s3_id = core.add_cloud_destination(None, input("Bucket", target), keys).await.unwrap();
    let dav_id = core.add_cloud_destination(None, input("NAS", webdav("VoltGet")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    // Several providers, each its own status.
    assert_eq!(status(&core, s3_id).await.unwrap().state, ConnectionState::Connected);
    assert_eq!(status(&core, dav_id).await.unwrap().state, ConnectionState::Connected);
    core.test_cloud_destination(dav_id).await.unwrap();
    assert!(fake.files().is_empty(), "a connection test exported nothing");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(700_000))).await.unwrap();
    let id = finished_download(&core, &origin, "report.bin").await;
    let seq = core.export_download(id, dav_id, false).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let d = core.get_download(id).await.unwrap();
        let e = d.summary.exports.iter().find(|e| e.seq == seq).unwrap().clone();
        if e.state == ExportState::Completed {
            break;
        }
        assert!(Instant::now() < deadline && !matches!(e.state, ExportState::Failed), "{e:?}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let c = wait_status(&core, dav_id, "the export showed it", |c| c.access == Some(Access::Writable)).await;
    assert_eq!(c.state, ConnectionState::Connected, "an accepted file shows write access");
    assert_eq!(fake.files().len(), 1);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nextcloud_signs_in_in_the_browser_and_learns_the_accounts_user_id() {
    let dir = scratch("nextcloud");
    let fake = Arc::new(FakeCloud::new());
    fake.with_ext(|e| e.nc_login_pending = 1);
    let core = start(&dir.0, &slow(&fake)).await;
    let target = Target::Nextcloud { server: testing::NC_SERVER.into(), folder: "VoltGet".into(), private_network: false };
    let CloudSignInStart::Browser { handle, login_url } = core.begin_cloud_sign_in(input("Home cloud", target), None).await.unwrap() else { panic!("a browser sign-in") };
    assert!(login_url.starts_with("https://nc.fake/"));
    assert_eq!(core.cloud_sign_in_page(handle).await.as_deref(), Some(login_url.as_str()));
    let deadline = Instant::now() + Duration::from_secs(20);
    let id = loop {
        match core.cloud_sign_in_state(handle).await {
            Some(CloudSignInState::Connected { destination }) => break destination,
            Some(CloudSignInState::Waiting) => {}
            other => panic!("{other:?}"),
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let c = status(&core, id).await.unwrap();
    assert_eq!(c.state, ConnectionState::Connected);
    assert_eq!(c.account.as_deref(), Some(testing::NC_LOGIN));
    // Removing it deletes the app password VoltGet's sign-in made.
    core.remove_cloud_destination(id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fake.state.lock().unwrap().revocations.contains(&"nextcloud") {
        assert!(Instant::now() < deadline, "the app password was not deleted");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn box_and_pcloud_sign_in_by_pasted_code_and_mediafire_by_password_once() {
    let dir = scratch("signins");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &slow(&fake)).await;
    // Box: the token service's page shows `state:code`.
    let CloudSignInStart::PasteCode { handle, authorize_url } = core.begin_cloud_sign_in(input("Work Box", Target::Box { folder: "VoltGet".into() }), None).await.unwrap() else { panic!() };
    assert!(authorize_url.contains("redirect_uri=https%3A%2F%2Ftokens.fake%2Fbox%2Fcallback"), "{authorize_url}");
    assert!(!authorize_url.contains("secret"));
    let state = authorize_url.split("state=").nth(1).unwrap().split('&').next().unwrap();
    let state = urlencoding::decode(state).unwrap().into_owned();
    assert!(core.finish_cloud_sign_in(handle, "forged:good-code").await.is_err(), "another sign-in's code");
    let box_id = core.finish_cloud_sign_in(handle, &format!("{state}:good-code")).await.unwrap();
    assert_eq!(status(&core, box_id).await.unwrap().state, ConnectionState::Connected);
    // pCloud: the code alone; the region comes with the token.
    let CloudSignInStart::PasteCode { handle, .. } = core.begin_cloud_sign_in(input("pCloud", Target::PCloud { folder: "VoltGet".into() }), None).await.unwrap() else { panic!() };
    let pc_id = core.finish_cloud_sign_in(handle, "good-code").await.unwrap();
    let c = status(&core, pc_id).await.unwrap();
    assert_eq!((c.state, c.server.as_deref()), (ConnectionState::Connected, Some("Europe")));
    // MediaFire: the password goes to MediaFire once; a wrong one is refused.
    let mf = || input("MediaFire", Target::MediaFire { folder: "VoltGet".into() });
    let wrong = core.add_cloud_destination(None, mf(), CloudSecretInput::MediaFirePassword { email: testing::MF_EMAIL.into(), password: "nope".into() }).await;
    assert!(wrong.is_err() && !format!("{wrong:?}").contains("nope"));
    let mf_id = core.add_cloud_destination(None, mf(), CloudSecretInput::MediaFirePassword { email: testing::MF_EMAIL.into(), password: testing::MF_PASSWORD.into() }).await.unwrap();
    assert_eq!(status(&core, mf_id).await.unwrap().state, ConnectionState::Connected);
    // Its key turns with each call: a later test still signs correctly.
    for _ in 0..3 {
        assert_eq!(core.test_cloud_destination(mf_id).await.unwrap().state, ConnectionState::Connected, "the turned key was kept");
    }
    let secrets = String::from_utf8(std::fs::read(dir.0.join("state").join("cloud-secrets.json")).unwrap()).unwrap();
    assert!(!secrets.contains(testing::MF_PASSWORD) && !secrets.contains("good-code"), "sealed, and no password kept");
    assert!(fake.state.lock().unwrap().leaks.is_empty(), "no client secret ever sent by VoltGet");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_webdav_server_cannot_be_moved_to_another_host_with_the_same_password() {
    let dir = scratch("move-host");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &slow(&fake)).await;
    let id = core.add_cloud_destination(None, input("NAS", webdav("VoltGet")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    let elsewhere = Target::WebDav { endpoint: "https://evil.example/dav".into(), folder: "VoltGet".into(), private_network: false };
    let r = core.update_cloud_destination(id, input("NAS", elsewhere)).await;
    assert!(r.is_err(), "the password stays with the server it was given for");
    // Another folder on the same server is fine.
    core.update_cloud_destination(id, input("NAS", webdav("Exports"))).await.unwrap();
    core.shutdown().await.unwrap();
}

// ── A WebDAV address that sends VoltGet elsewhere (RC2 issue 08) ─────────

fn dav_at(endpoint: &str) -> Target {
    Target::WebDav { endpoint: endpoint.into(), folder: "VoltGet".into(), private_network: false }
}

fn nc_password() -> CloudSecretInput {
    CloudSecretInput::WebDavPassword { username: testing::NC_LOGIN.into(), password: testing::NC_APP_PASSWORD.into() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tested_form_takes_the_address_the_server_shows_and_saves_only_that() {
    let dir = scratch("adopt");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &slow(&fake)).await;
    // A Nextcloud's own address typed into the generic WebDAV form.
    let r = core.test_cloud_connection(input("Home", dav_at("https://nc.fake/")), nc_password()).await.unwrap();
    assert_eq!(r.connection.state, ConnectionState::Connected, "{:?}", r.connection.error);
    let found = "https://nc.fake/remote.php/dav/files/ana/";
    assert_eq!(r.endpoint.as_deref(), Some(found), "the address tested is named");
    assert!(fake.with_ext(|x| x.log.iter().filter(|(_, url, _)| url.ends_with("/status.php")).all(|(_, _, signed)| !signed)), "status.php is asked with no credentials");
    // The handle is for what was tested: the form as typed is tested again.
    assert!(core.add_cloud_destination(None, input("Home", dav_at("https://nc.fake/")), CloudSecretInput::Tested { handle: r.handle.unwrap() }).await.is_err());
    let r = core.test_cloud_connection(input("Home", dav_at("https://nc.fake/")), nc_password()).await.unwrap();
    let id = core.add_cloud_destination(None, input("Home", dav_at(found)), CloudSecretInput::Tested { handle: r.handle.unwrap() }).await.unwrap();
    let saved = core.cloud_destinations().await.into_iter().find(|d| d.id == id).unwrap();
    assert_eq!(saved.target, dav_at(found));
    // A same-origin canonical redirect, the same way.
    fake.with_ext(|x| {
        x.redirects.insert("dav.fake/old/".into(), (308, "https://dav.fake/dav/".into()));
    });
    let r = core.test_cloud_connection(input("NAS", dav_at("https://dav.fake/old")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    assert_eq!((r.connection.state, r.endpoint.as_deref()), (ConnectionState::Connected, Some("https://dav.fake/dav/")));
    // Another origin: refused, named, never adopted, and nothing sent there.
    fake.with_ext(|x| {
        x.redirects.insert("dav.fake/moved/".into(), (301, "https://evil.fake/dav/?sig=SECRET".into()));
    });
    let r = core.test_cloud_connection(input("NAS", dav_at("https://dav.fake/moved")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    assert_eq!((r.connection.state, r.handle, r.endpoint.as_deref()), (ConnectionState::Limited, None, None));
    let m = r.connection.error.unwrap().message;
    assert!(m.contains("https://evil.fake") && m.contains("/dav/") && !m.contains("SECRET"), "{m}");
    let refused = core.add_cloud_destination(None, input("NAS", dav_at("https://dav.fake/moved")), dav_password(testing::DAV_PASSWORD)).await.unwrap_err().to_string();
    assert!(refused.contains("https://evil.fake") && refused.contains("/dav/") && !refused.contains("SECRET"), "{refused}");
    assert!(fake.with_ext(|x| !x.log.iter().any(|(_, url, _)| url.contains("evil.fake"))), "the other origin is never contacted");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_without_a_test_a_new_form_is_saved_as_its_test_would_find_it() {
    let dir = scratch("adopt-finish");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &slow(&fake)).await;
    // A Nextcloud's own address in the generic WebDAV form, Finish pressed
    // with no test: saved as this account's WebDAV folder, never as /login.
    // The user is told the address it was saved at, as a test names it.
    let done = core.connect_cloud_destination(None, input("Home", dav_at("https://nc.fake/")), nc_password()).await.unwrap();
    let id = done.id;
    assert_eq!(done.endpoint.as_deref(), Some("https://nc.fake/remote.php/dav/files/ana/"));
    let saved = core.cloud_destinations().await.into_iter().find(|d| d.id == id).unwrap();
    assert_eq!(saved.target, dav_at("https://nc.fake/remote.php/dav/files/ana/"));
    assert!(fake.with_ext(|x| x.log.iter().filter(|(_, url, _)| url.ends_with("/status.php")).all(|(_, _, signed)| !signed)), "status.php is asked with no credentials");
    // Saved at the address typed: nothing to tell.
    let plain = core.connect_cloud_destination(None, input("NAS", dav_at("https://dav.fake/dav/")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    assert_eq!(plain.endpoint, None);
    core.remove_cloud_destination(plain.id).await.unwrap();
    // A same-origin https canonical redirect: saved at the address it names.
    fake.with_ext(|x| {
        x.redirects.insert("dav.fake/old/".into(), (308, "https://dav.fake/dav/".into()));
    });
    let done = core.connect_cloud_destination(None, input("NAS", dav_at("https://dav.fake/old")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    let id = done.id;
    assert_eq!(done.endpoint.as_deref(), Some("https://dav.fake/dav/"), "the adopted address is named");
    let saved = core.cloud_destinations().await.into_iter().find(|d| d.id == id).unwrap();
    assert_eq!(saved.target, dav_at("https://dav.fake/dav/"));
    // Plain http and another origin are named, refused and never contacted.
    fake.with_ext(|x| {
        x.redirects.insert("dav.fake/plain/".into(), (301, "http://dav.fake/dav/".into()));
        x.redirects.insert("dav.fake/away/".into(), (302, "https://evil.fake/dav/".into()));
    });
    for typed in ["https://dav.fake/plain", "https://dav.fake/away"] {
        let before = core.cloud_destinations().await.len();
        let refused = core.add_cloud_destination(None, input("NAS", dav_at(typed)), dav_password(testing::DAV_PASSWORD)).await.unwrap_err().to_string();
        assert!(refused.contains("/dav/"), "{typed}: {refused}");
        assert_eq!(core.cloud_destinations().await.len(), before, "{typed}: nothing saved");
    }
    assert!(fake.with_ext(|x| !x.log.iter().any(|(_, url, _)| url.contains("evil.fake") || url.starts_with("http://"))), "no other origin and no plain http");
    // A reconnect keeps the record's address: nothing adopted for a saved one.
    fake.with_ext(|x| {
        x.redirects.insert("dav.fake/dav/".into(), (301, "/dav2/".into()));
        x.dav_dirs.insert("dav.fake/dav2/".into());
    });
    assert!(core.add_cloud_destination(Some(id), input("NAS", dav_at("https://dav.fake/dav/")), dav_password(testing::DAV_PASSWORD)).await.is_err());
    let kept = core.cloud_destinations().await.into_iter().find(|d| d.id == id).unwrap();
    assert_eq!(kept.target, dav_at("https://dav.fake/dav/"), "a saved record is never rewritten");
    assert!(fake.with_ext(|x| !x.log.iter().any(|(_, url, _)| url.starts_with("https://dav.fake/dav2/"))), "a reconnect follows no redirect");
    // A new form (no id) holding a saved destination's place is checked as
    // it is, like a reconnect: no redirect followed, nothing adopted, and no
    // second record at the address the redirect names (review, batch 2).
    let before = core.cloud_destinations().await;
    assert!(core.connect_cloud_destination(None, input("NAS again", dav_at("https://dav.fake/dav/")), dav_password(testing::DAV_PASSWORD)).await.is_err());
    assert_eq!(core.cloud_destinations().await, before, "nothing saved or rewritten");
    assert!(fake.with_ext(|x| !x.log.iter().any(|(_, url, _)| url.starts_with("https://dav.fake/dav2/"))), "a saved destination's place follows no redirect");
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nextcloud_address_copied_from_the_browser_is_used_as_the_servers_own() {
    let dir = scratch("nc-browser");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &slow(&fake)).await;
    let pasted = Target::Nextcloud { server: "https://nc.fake/index.php/apps/files/?dir=/".into(), folder: "VoltGet".into(), private_network: false };
    assert_eq!(core.check_cloud_destination(&input("Home", pasted.clone())), None, "the form is not refused for it");
    let r = core.test_cloud_connection(input("Home", pasted.clone()), nc_password()).await.unwrap();
    assert_eq!((r.connection.state, r.endpoint.as_deref()), (ConnectionState::Connected, Some(testing::NC_SERVER)));
    // Finished without a test: saved with the server's own address.
    let id = core.add_cloud_destination(None, input("Home", pasted), nc_password()).await.unwrap();
    let saved = core.cloud_destinations().await.into_iter().find(|d| d.id == id).unwrap();
    assert_eq!(saved.target, Target::Nextcloud { server: testing::NC_SERVER.into(), folder: "VoltGet".into(), private_network: false });
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_saved_destination_keeps_its_address_whatever_its_server_answers() {
    let dir = scratch("stored-kept");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &slow(&fake)).await;
    let id = core.add_cloud_destination(None, input("NAS", webdav("VoltGet")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    let nc = Target::Nextcloud { server: "https://nc.fake/".into(), folder: "VoltGet".into(), private_network: false };
    let nc_id = core.add_cloud_destination(None, input("Home", nc.clone()), nc_password()).await.unwrap();
    let before = core.cloud_destinations().await;
    assert_eq!(before.iter().find(|d| d.id == nc_id).unwrap().target, nc, "an address that works is saved as typed");
    // The server now sends VoltGet elsewhere, on the same origin.
    fake.with_ext(|x| {
        x.redirects.insert("dav.fake/dav/".into(), (301, "/dav2/".into()));
    });
    let c = core.test_cloud_destination(id).await.unwrap();
    assert_eq!(c.state, ConnectionState::Limited);
    let m = c.error.unwrap().message;
    assert!(m.contains("the path /dav2/ on https://dav.fake;"), "named: {m}");
    // A reconnect's form holds the saved place: tested as it is, nothing adopted.
    fake.with_ext(|x| {
        x.dav_dirs.insert("dav.fake/dav2/".into());
    });
    let r = core.test_cloud_connection(input("NAS", webdav("VoltGet")), dav_password(testing::DAV_PASSWORD)).await.unwrap();
    assert_eq!((r.connection.state, r.handle, r.endpoint.as_deref()), (ConnectionState::Limited, None, None), "a saved address is never replaced");
    // Checked again, renamed, connected again: the record is as it was saved.
    let _ = core.test_cloud_destination(nc_id).await.unwrap();
    core.update_cloud_destination(id, input("NAS renamed", webdav("VoltGet"))).await.unwrap();
    core.add_cloud_destination(Some(nc_id), input("Home", nc.clone()), nc_password()).await.unwrap();
    let after = core.cloud_destinations().await;
    for d in &before {
        let now = after.iter().find(|x| x.id == d.id).unwrap();
        assert_eq!(now.target, d.target, "destination {} keeps its address", d.id);
    }
    assert!(fake.with_ext(|x| !x.log.iter().any(|(_, url, _)| url.starts_with("https://dav.fake/dav2/"))), "a saved destination follows no redirect");
    core.shutdown().await.unwrap();
}
