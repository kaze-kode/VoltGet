// SPDX-License-Identifier: AGPL-3.0-only
//! Cloud Export maturity for V1 (Phase 5): the upload limit shared by every
//! export, "Storage full" clearing after a success (GUI-101), editing a
//! destination's place without signing in again (GUI-100), whose account an
//! OAuth destination is, giving a grant back on removal (GUI-110), the rules
//! a removal affects (GUI-104), field-level checks (GUI-105), sign-ins ended
//! with their window (GUI-106) and the export notification event (GUI-099).
//!
//! Every provider here is `voltget_cloud::testing::FakeCloud`, in memory: it
//! models each API, it is not the provider. Real-provider validation is
//! external and pending.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::cloud::{CloudApps, CloudAttention, CloudDestinationInput, CloudSecretInput, CloudSignInStart, CloudSignInState, ExportState};
use voltget_app_api::rules::{Action, Condition, RuleInput};
use voltget_app_api::{CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore};
use voltget_cloud::testing::{self, FakeCloud};
use voltget_cloud::{Conflict, OAuthClient, Target};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(967),
        ipv6_if_index: 967,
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
    let d = std::env::temp_dir().join(format!("voltget-cloud-v1-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Dir(d)
}

async fn start(dir: &Path, fake: &Arc<FakeCloud>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.network_probe = Some(Arc::new(|| true));
    let client = OAuthClient { client_id: testing::CLIENT_ID.into(), client_secret: None };
    cfg.cloud_apps = CloudApps { google: Some(client.clone()), microsoft: Some(client.clone()), dropbox: Some(client), ..Default::default() };
    cfg.cloud_transport = Some(fake.clone());
    cfg.cloud_endpoints = Some(testing::endpoints());
    cfg.cloud_chunk_override = Some(320 * 1024);
    VoltGetCore::start(cfg).await.unwrap()
}

async fn download(core: &VoltGetCore, origin: &TestOrigin, name: &str) -> DownloadId {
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

async fn export_state(core: &VoltGetCore, id: DownloadId, seq: u32, done: impl Fn(ExportState) -> bool) -> voltget_app_api::cloud::ExportSummary {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let d = core.get_download(id).await.unwrap();
        if let Some(e) = d.summary.exports.iter().find(|e| e.seq == seq) {
            if done(e.state) {
                return e.clone();
            }
        }
        assert!(Instant::now() < deadline, "export {seq} stuck: {:?}", d.summary.exports);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn attention(core: &VoltGetCore, dest: u32) -> Option<CloudAttention> {
    core.cloud_destinations().await.into_iter().find(|d| d.id == dest).unwrap().attention
}

fn settled(s: ExportState) -> bool {
    matches!(s, ExportState::Completed | ExportState::Failed | ExportState::QuotaExceeded | ExportState::AuthRequired)
}

fn input(label: &str, target: Target) -> CloudDestinationInput {
    CloudDestinationInput { label: label.into(), target, conflict: Conflict::KeepBoth }
}

fn s3_target(prefix: &str) -> Target {
    Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: prefix.into(), path_style: true }
}

fn s3_keys() -> CloudSecretInput {
    CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None }
}

async fn add_s3(core: &VoltGetCore, label: &str, prefix: &str) -> u32 {
    core.add_cloud_destination(None, input(label, s3_target(prefix)), s3_keys()).await.unwrap()
}

/// A device sign-in (Google, Microsoft), approved by the fake.
async fn device_sign_in(core: &VoltGetCore, label: &str, target: Target) -> u32 {
    let CloudSignInStart::Device { handle, .. } = core.begin_cloud_sign_in(input(label, target), None).await.unwrap() else { panic!("a device sign-in") };
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match core.cloud_sign_in_state(handle).await.unwrap() {
            CloudSignInState::Connected { destination } => return destination,
            CloudSignInState::Waiting => {}
            other => panic!("{label}: {other:?}"),
        }
        assert!(Instant::now() < deadline, "{label}: never connected");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn dropbox_sign_in(core: &VoltGetCore, label: &str) -> u32 {
    let CloudSignInStart::PasteCode { handle, .. } = core.begin_cloud_sign_in(input(label, Target::Dropbox { folder: "VoltGet".into() }), None).await.unwrap() else { panic!("a code sign-in") };
    core.finish_cloud_sign_in(handle, "good-code").await.unwrap()
}

/// The limit is "shared by all of them". Before, each export kept to it
/// alone, so two at once sent at twice it: two 1.5 MB files under 1 MB/s
/// went in about half a second instead of two.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_exports_at_once_share_one_upload_limit() {
    let dir = scratch("pace");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1_500_000))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let a = add_s3(&core, "A", "a").await;
    let b = add_s3(&core, "B", "b").await;
    let id = download(&core, &origin, "paced.bin").await;
    core.set_cloud_settings(Some(2), Some(1_000_000)).await.unwrap();
    let began = Instant::now();
    let sa = core.export_download(id, a, false).await.unwrap();
    let sb = core.export_download(id, b, false).await.unwrap();
    let ea = export_state(&core, id, sa, settled).await;
    let eb = export_state(&core, id, sb, settled).await;
    let took = began.elapsed();
    assert_eq!((ea.state, eb.state), (ExportState::Completed, ExportState::Completed), "{ea:?} {eb:?}");
    // 3 MB at 1 MB/s with one second of credit: at least two seconds.
    assert!(took >= Duration::from_millis(1_800), "two exports together kept to one limit: {took:?}");
    assert!(took < Duration::from_secs(15), "{took:?}");
    core.shutdown().await.unwrap();
}

/// "Storage full" stays until something says otherwise: a verified export
/// to that destination does (GUI-101). Each outcome is announced once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn storage_full_clears_after_a_verified_export_and_each_outcome_is_announced() {
    let dir = scratch("full");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(400_000))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let mut events = core.subscribe_events();
    let dest = device_sign_in(&core, "Drive", Target::GoogleDrive { folder: "VoltGet".into() }).await;
    let id = download(&core, &origin, "full.bin").await;
    fake.state.lock().unwrap().full = true;
    let seq = core.export_download(id, dest, false).await.unwrap();
    let e = export_state(&core, id, seq, settled).await;
    assert_eq!(e.state, ExportState::QuotaExceeded, "{e:?}");
    assert_eq!(attention(&core, dest).await, Some(CloudAttention::StorageFull));

    fake.state.lock().unwrap().full = false;
    core.retry_export(id, seq).await.unwrap();
    let e = export_state(&core, id, seq, |s| s == ExportState::Completed || s == ExportState::Failed).await;
    assert_eq!(e.state, ExportState::Completed, "{e:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while attention(&core, dest).await.is_some() {
        assert!(Instant::now() < deadline, "Storage full never cleared");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // One ExportEnded per outcome: room ran out, then it was verified.
    let mut ended = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while ended.len() < 2 && Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Ok(CoreEvent::ExportEnded(x))) => ended.push(x),
            Ok(Ok(_)) | Err(_) => {}
            Ok(Err(e)) => panic!("{e}"),
        }
    }
    assert_eq!(ended.iter().map(|x| x.state).collect::<Vec<_>>(), vec![ExportState::QuotaExceeded, ExportState::Completed]);
    assert!(ended.iter().all(|x| x.id == id && x.seq == seq && x.label == "Drive"));
    assert_eq!(ended[1].remote_name.as_deref(), Some("full.bin"));
    assert_eq!(ended[0].error.as_ref().map(|x| x.code.as_str()), Some("quota_exceeded"));
    core.shutdown().await.unwrap();
}

/// GUI-100: a signed-in Google destination renamed and moved to another
/// folder on the same session: no request at all (no sign-in, no token), the
/// same account and the same tokens; the next export goes to the new folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signed_in_destination_is_renamed_and_moved_without_signing_in_again() {
    let dir = scratch("rename-move");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(200_000))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let dest = device_sign_in(&core, "Drive", Target::GoogleDrive { folder: "VoltGet".into() }).await;
    let before = core.cloud_destinations().await.into_iter().find(|d| d.id == dest).unwrap();
    let (requests, access, refresh) = {
        let s = fake.state.lock().unwrap();
        (s.requests, s.access_token.clone(), s.refresh_token.clone())
    };
    core.update_cloud_destination(dest, input("Team Drive", Target::GoogleDrive { folder: "VoltGet/Team".into() })).await.unwrap();
    {
        let s = fake.state.lock().unwrap();
        assert_eq!(s.requests, requests, "renaming and moving asked the provider something");
        assert_eq!((s.access_token.as_str(), s.refresh_token.as_str()), (access.as_str(), refresh.as_str()));
        assert!(s.revocations.is_empty());
    }
    let after = core.cloud_destinations().await.into_iter().find(|d| d.id == dest).unwrap();
    assert_eq!((after.label.as_str(), after.account.clone()), ("Team Drive", before.account.clone()));
    assert_eq!(core.cloud_destinations().await.len(), 1, "no second destination");

    let id = download(&core, &origin, "moved.bin").await;
    let seq = core.export_download(id, dest, false).await.unwrap();
    let e = export_state(&core, id, seq, settled).await;
    assert_eq!(e.state, ExportState::Completed, "{e:?}");
    // Drive keeps a file under its folder's id: the folder the id names.
    let folder = {
        let s = fake.state.lock().unwrap();
        let id = s.files.iter().find(|f| f.name == "moved.bin").map(|f| f.path.clone());
        id.and_then(|id| s.folders.iter().find(|(fid, _)| *fid == id).map(|(_, name)| name.clone()))
    };
    assert_eq!(folder.as_deref(), Some("VoltGet/Team"), "the export went to the new folder");
    assert_eq!(fake.state.lock().unwrap().refresh_token, refresh, "no new sign-in");
    core.shutdown().await.unwrap();
}

/// GUI-100: a destination's place changes without signing in again. The
/// keys are checked at the new place first; an export that failed because
/// the old place could not be used goes again, to the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_destination_moves_without_signing_in_again_and_its_failed_export_goes_to_the_new_place() {
    let dir = scratch("edit");
    let fake = Arc::new(FakeCloud::new());
    let body = Behaviour::pseudo_random(700_000);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let dest = add_s3(&core, "Backups", "old").await;
    let id = download(&core, &origin, "moved.bin").await;
    // The old place cannot be used.
    fake.fault("?uploads", 404, "<?xml version=\"1.0\"?><Error><Code>NoSuchBucket</Code></Error>");
    let seq = core.export_download(id, dest, false).await.unwrap();
    let e = export_state(&core, id, seq, settled).await;
    assert_eq!(e.state, ExportState::Failed, "{e:?}");
    assert_eq!(e.error.as_ref().map(|x| x.code.as_str()), Some("invalid_destination"));

    // A place the keys cannot use is refused, and nothing changes.
    let nowhere = Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "no-such-bucket".into(), prefix: String::new(), path_style: true };
    assert!(core.update_cloud_destination(dest, input("Backups", nowhere)).await.is_err());
    assert_eq!(core.cloud_destinations().await[0].target, s3_target("old"));
    // A provider is kept.
    assert!(core.update_cloud_destination(dest, input("Backups", Target::Dropbox { folder: "x".into() })).await.is_err());
    // SEC-16: another endpoint is another server: refused before the stored
    // keys reach it, and nothing is sent anywhere.
    let before = fake.state.lock().unwrap().requests;
    let elsewhere = Target::S3 { endpoint: "https://s3.fake".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: "old".into(), path_style: true };
    let refused = core.update_cloud_destination(dest, input("Backups", elsewhere)).await.unwrap_err();
    assert!(refused.to_string().contains("another server needs its own sign-in"), "{refused}");
    assert_eq!(fake.state.lock().unwrap().requests, before, "the stored keys went nowhere");
    assert_eq!(core.cloud_destinations().await[0].target, s3_target("old"));

    // Rename and move: the same account, no new keys.
    core.update_cloud_destination(dest, input("Archive", s3_target("new"))).await.unwrap();
    let d = core.cloud_destinations().await.into_iter().find(|d| d.id == dest).unwrap();
    assert_eq!((d.label.as_str(), &d.target), ("Archive", &s3_target("new")));
    assert!(d.account.is_some(), "the account stays");
    let e = export_state(&core, id, seq, |s| s == ExportState::Completed).await;
    assert_eq!(e.committed, body.len() as u64);
    let files = fake.files();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(files[0].path.contains("new/") && !files[0].path.contains("old/"), "at the new place: {}", files[0].path);
    assert!(files[0].bytes == body.as_ref());
    core.shutdown().await.unwrap();
}

/// An OAuth destination says whose account it is; removing one gives its
/// grant back where the provider offers that, but not while another
/// destination is signed in to the same account (GUI-110).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oauth_destinations_name_their_account_and_removal_gives_the_grant_back() {
    let dir = scratch("account");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &fake).await;
    let g1 = device_sign_in(&core, "Drive", Target::GoogleDrive { folder: "VoltGet".into() }).await;
    let g2 = device_sign_in(&core, "Drive 2", Target::GoogleDrive { folder: "Other".into() }).await;
    let od = device_sign_in(&core, "OneDrive", Target::OneDrive { folder: "VoltGet".into() }).await;
    let db = dropbox_sign_in(&core, "Dropbox").await;
    let account = |id: u32, all: &[voltget_app_api::cloud::CloudDestination]| all.iter().find(|d| d.id == id).unwrap().account.clone();
    let all = core.cloud_destinations().await;
    assert_eq!(account(g1, &all).as_deref(), Some("ana@example.org"));
    assert_eq!(account(od, &all).as_deref(), Some("Ana Example"), "the drive owner's display name: Graph gives no email here");
    assert_eq!(account(db, &all).as_deref(), Some("ana@example.org"));

    let revocations = || fake.state.lock().unwrap().revocations.clone();
    // Another destination holds the same Google account: Google would end
    // its grant too, so nothing is revoked.
    core.remove_cloud_destination(g1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(revocations().is_empty(), "{:?}", revocations());
    core.remove_cloud_destination(g2).await.unwrap();
    core.remove_cloud_destination(db).await.unwrap();
    // Microsoft offers a public client no revocation: the user removes it.
    core.remove_cloud_destination(od).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while revocations().len() < 2 {
        assert!(Instant::now() < deadline, "{:?}", revocations());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut r = revocations();
    r.sort_unstable();
    assert_eq!(r, vec!["dropbox", "google_drive"]);
    let facts = |p| core.cloud_providers().into_iter().find(|i| i.provider == p).unwrap().facts.unwrap().on_remove;
    assert_eq!(facts(voltget_cloud::ProviderKind::OneDrive), voltget_cloud::OnRemove::RemoveAppAtProvider);
    core.shutdown().await.unwrap();
}

/// GUI-104: the Remove dialog can name the rules that export there; after a
/// removal the rule is listed as pointing nowhere, a download it matches
/// says why it was not exported, and Retry is refused rather than failing
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removed_destination_names_its_rules_and_never_fails_silently() {
    let dir = scratch("rules");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(200_000))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let dest = add_s3(&core, "Backups", "").await;
    let other = add_s3(&core, "Other", "o").await;
    let rule = core
        .add_rule(RuleInput {
            name: "Back up .bin files".into(),
            enabled: true,
            priority: 1,
            match_all: true,
            conditions: vec![Condition::Extension { values: vec!["bin".into()] }],
            actions: vec![Action::ExportTo { destination: dest, delete_local: false }],
            stop: false,
        })
        .await
        .unwrap();
    let uses = core.cloud_destination_rules(dest).await;
    assert_eq!(uses.len(), 1);
    assert_eq!((uses[0].rule, uses[0].name.as_str(), uses[0].enabled), (rule, "Back up .bin files", true));
    assert!(core.cloud_destination_rules(other).await.is_empty());
    assert!(core.cloud_rules_without_destination().await.is_empty());

    core.remove_cloud_destination(dest).await.unwrap();
    let orphans = core.cloud_rules_without_destination().await;
    assert_eq!(orphans.len(), 1);
    assert_eq!((orphans[0].rule, orphans[0].destination), (rule, dest));

    let id = download(&core, &origin, "after.bin").await;
    let e = export_state(&core, id, 1, settled).await;
    assert_eq!(e.state, ExportState::Failed);
    assert_eq!(e.error.as_ref().map(|x| x.code.as_str()), Some("destination_removed"), "{e:?}");
    let refused = core.retry_export(id, 1).await.unwrap_err().to_string();
    assert!(refused.contains("removed"), "{refused}");
    assert!(fake.files().is_empty());
    core.shutdown().await.unwrap();
}

/// A rule, or an export a download still lists, names its destination by number. The number of a removed one is
/// not given to the next account: the rule would send, and delete, files there without anyone having said so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_destination_never_takes_over_a_removed_ones_rules_or_exports() {
    let dir = scratch("reuse");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(200_000))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let rule_for = |destination: u32| RuleInput {
        name: "Back up .bin files".into(),
        enabled: true,
        priority: 1,
        match_all: true,
        conditions: vec![Condition::Extension { values: vec!["bin".into()] }],
        actions: vec![Action::ExportTo { destination, delete_local: false }],
        stop: false,
    };
    // named by a rule
    let first = add_s3(&core, "Work", "").await;
    let rule = core.add_rule(rule_for(first)).await.unwrap();
    let id = download(&core, &origin, "before.bin").await;
    assert_eq!(export_state(&core, id, 1, settled).await.state, ExportState::Completed);
    core.remove_cloud_destination(first).await.unwrap();
    let second = add_s3(&core, "Someone else's", "other").await;
    assert_ne!(second, first, "the rule still names the first");
    assert!(core.cloud_destination_rules(second).await.is_empty());
    // named only by the download's own list of exports
    core.remove_rule(rule).await.unwrap();
    core.remove_cloud_destination(second).await.unwrap();
    let third = add_s3(&core, "Third", "third").await;
    assert_ne!(third, first, "the download's export still names the first");
    core.shutdown().await.unwrap();
}

/// GUI-105: what the Core would refuse, with the field it is in, before
/// anything is saved or sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_destination_form_is_checked_field_by_field_without_saving() {
    let dir = scratch("check");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &fake).await;
    let field = |i: CloudDestinationInput| core.check_cloud_destination(&i).map(|x| x.field);
    let bucket = |b: &str| Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: b.into(), prefix: String::new(), path_style: true };
    assert_eq!(field(input("Backups", bucket("Not_A_Bucket"))).as_deref(), Some("bucket"));
    assert_eq!(field(input("", bucket("voltget-test"))).as_deref(), Some("label"));
    assert_eq!(field(input("Chat", Target::Telegram { chat_id: "nope".into(), api_base: None })).as_deref(), Some("chat_id"));
    assert_eq!(field(CloudDestinationInput { label: "Chat".into(), target: Target::Telegram { chat_id: "42".into(), api_base: None }, conflict: Conflict::Fail }).as_deref(), Some("conflict"));
    assert_eq!(field(input("Backups", bucket("voltget-test"))), None);
    assert!(core.cloud_destinations().await.is_empty(), "nothing saved");
    assert_eq!(fake.state.lock().unwrap().requests, 0, "no provider asked");
    core.shutdown().await.unwrap();
}

/// GUI-106: closing the window that shows a sign-in ends it; a device code
/// entered afterwards connects nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sign_ins_end_with_their_window_and_connect_nothing_after() {
    let dir = scratch("signin");
    let fake = Arc::new(FakeCloud::new());
    fake.state.lock().unwrap().device_pending_polls = 2;
    let core = start(&dir.0, &fake).await;
    let CloudSignInStart::Device { handle: a, .. } = core.begin_cloud_sign_in(input("Drive", Target::GoogleDrive { folder: "V".into() }), None).await.unwrap() else { panic!() };
    let CloudSignInStart::PasteCode { handle: b, .. } = core.begin_cloud_sign_in(input("Dropbox", Target::Dropbox { folder: "V".into() }), None).await.unwrap() else { panic!() };
    assert_eq!(core.cancel_all_cloud_sign_ins().await, 2);
    assert_eq!(core.cloud_sign_in_state(a).await, None);
    assert!(core.finish_cloud_sign_in(b, "good-code").await.is_err(), "a code pasted after the window closed");
    // The device poll would have been approved by now (two pending polls,
    // one second apart): nothing was connected.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(core.cloud_destinations().await.is_empty());
    core.shutdown().await.unwrap();
}
