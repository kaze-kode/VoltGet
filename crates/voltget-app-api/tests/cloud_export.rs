// SPDX-License-Identifier: AGPL-3.0-only
//! Cloud Export through the Core (MASTER PROMPT 2, Phase D): destinations
//! connected by key, by device sign-in and by pasted code; a completed
//! download exported to each provider and verified there; the local copy
//! removed only after a verified export, and kept when the provider's record
//! does not match; a rule's export; secrets never in the job store; an
//! interrupted export resumed from its sealed session after a restart.
//!
//! Every provider here is `voltget_cloud::testing::FakeCloud`, in memory: it
//! models each API, it is not the provider. Real-provider validation is
//! external and pending.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_app_api::cloud::{CloudApps, CloudAttention, CloudDestinationInput, CloudProvider, CloudSecretInput, CloudSignInStart, CloudSignInState, ExportState, LocalKept};
use voltget_app_api::rules::{Action, Condition, RuleInput};
use voltget_app_api::{ArchivePolicy, ArchiveSettings, ArchiveState, CompletionAction, CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore};
use voltget_archive::testing::{FakeEngine, Item, Script};
use voltget_cloud::testing::{self, FakeCloud};
use voltget_cloud::{Conflict, OAuthClient, Target};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(966),
        ipv6_if_index: 966,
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
    let d = std::env::temp_dir().join(format!("voltget-cloud-export-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Dir(d)
}

async fn start(dir: &Path, fake: &Arc<FakeCloud>) -> VoltGetCore {
    VoltGetCore::start(config(dir, fake)).await.unwrap()
}

fn config(dir: &Path, fake: &Arc<FakeCloud>) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.network_probe = Some(Arc::new(|| true));
    let client = OAuthClient { client_id: testing::CLIENT_ID.into(), client_secret: None };
    cfg.cloud_apps = CloudApps { google: Some(client.clone()), microsoft: Some(client.clone()), dropbox: Some(client), ..Default::default() };
    cfg.cloud_transport = Some(fake.clone());
    cfg.cloud_endpoints = Some(testing::endpoints());
    cfg.cloud_chunk_override = Some(320 * 1024);
    cfg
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

/// Wait for export `seq` of `id` to reach a state `done` accepts.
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

fn input(label: &str, target: Target) -> CloudDestinationInput {
    CloudDestinationInput { label: label.into(), target, conflict: Conflict::KeepBoth }
}

/// Every kind of destination, connected the way a user would.
async fn connect_all(core: &VoltGetCore) -> Vec<(&'static str, u32)> {
    let s3 = core
        .add_cloud_destination(
            None,
            input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: "exports".into(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    let telegram = core
        .add_cloud_destination(None, input("Channel", Target::Telegram { chat_id: "-1001234567890".into(), api_base: None }), CloudSecretInput::BotToken { token: testing::BOT_TOKEN.into() })
        .await
        .unwrap();
    let mut out = vec![("s3", s3), ("telegram", telegram)];
    for (name, target) in [("google_drive", Target::GoogleDrive { folder: "VoltGet".into() }), ("one_drive", Target::OneDrive { folder: "VoltGet".into() })] {
        let CloudSignInStart::Device { handle, user_code, .. } = core.begin_cloud_sign_in(input(name, target), None).await.unwrap() else { panic!("a device sign-in") };
        assert_eq!(user_code, "WDJB-MJHT");
        let deadline = Instant::now() + Duration::from_secs(20);
        let id = loop {
            match core.cloud_sign_in_state(handle).await.unwrap() {
                CloudSignInState::Connected { destination } => break destination,
                CloudSignInState::Waiting => {}
                other => panic!("{name}: {other:?}"),
            }
            assert!(Instant::now() < deadline, "{name}: never connected");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        out.push((if name == "google_drive" { "google_drive" } else { "one_drive" }, id));
    }
    let CloudSignInStart::PasteCode { handle, authorize_url } = core.begin_cloud_sign_in(input("Dropbox", Target::Dropbox { folder: "VoltGet".into() }), None).await.unwrap() else { panic!("a code sign-in") };
    assert!(authorize_url.contains("code_challenge="));
    assert!(core.finish_cloud_sign_in(handle, "bad-code").await.is_err());
    let dropbox = core.finish_cloud_sign_in(handle, "good-code").await.unwrap();
    out.push(("dropbox", dropbox));
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_is_exported_to_every_provider_and_verified_there() {
    let dir = scratch("all");
    let fake = Arc::new(FakeCloud::new());
    let body = Behaviour::pseudo_random(1_100_000);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let destinations = connect_all(&core).await;
    assert_eq!(core.cloud_destinations().await.len(), 5);
    let id = download(&core, &origin, "report.bin").await;
    let before = core.get_download(id).await.unwrap().summary;
    for (_, dest) in &destinations {
        let seq = core.export_download(id, *dest, false).await.unwrap();
        let e = export_state(&core, id, seq, |s| s == ExportState::Completed || s == ExportState::Failed).await;
        assert_eq!(e.state, ExportState::Completed, "{e:?}");
        assert_eq!(e.committed, body.len() as u64);
    }
    let stored = fake.files();
    for (provider, _) in &destinations {
        let f = stored.iter().find(|f| f.provider == *provider).unwrap_or_else(|| panic!("nothing at {provider}"));
        assert!(f.bytes == body.as_ref(), "{provider}: the file as downloaded");
    }
    // The download itself is untouched by its exports.
    let after = core.get_download(id).await.unwrap().summary;
    assert_eq!((after.state, after.downloaded_bytes, after.total_bytes), (before.state, before.downloaded_bytes, before.total_bytes));
    assert!(Path::new(&after.destination).is_file(), "the local file stays");

    // Nothing secret reached the job store; the secrets file holds only
    // sealed blobs.
    core.shutdown().await.unwrap();
    let store = std::fs::read_to_string(dir.0.join("state").join("voltget-jobs.json")).unwrap();
    let secrets = std::fs::read_to_string(dir.0.join("state").join("cloud-secrets.json")).unwrap();
    for needle in [testing::BOT_TOKEN, testing::SECRET_KEY, "rt-1", "at-10", "upload.graph.fake", "upload_id="] {
        assert!(!store.contains(needle), "the job store holds {needle:?}");
        assert!(!secrets.contains(needle), "the secrets file holds {needle:?} in the clear");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_local_copy_goes_only_after_a_verified_export() {
    let dir = scratch("delete");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(700_000))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let dest = core
        .add_cloud_destination(None, input("Channel", Target::Telegram { chat_id: "-1001234567890".into(), api_base: None }), CloudSecretInput::BotToken { token: testing::BOT_TOKEN.into() })
        .await
        .unwrap();

    // The provider reports another size: not verified, so the file stays.
    let kept = download(&core, &origin, "kept.bin").await;
    fake.state.lock().unwrap().lie_size = true;
    let seq = core.export_download(kept, dest, true).await.unwrap();
    let e = export_state(&core, kept, seq, |s| s == ExportState::Failed || s == ExportState::Completed).await;
    assert_eq!((e.state, e.error.as_ref().map(|x| x.code.as_str())), (ExportState::Failed, Some("mismatch")));
    assert!(!e.local_removed);
    assert!(Path::new(&core.get_download(kept).await.unwrap().summary.destination).is_file(), "an unverified export never removes the local copy");

    // Telegram vouches for the size only: the export is done, and the user's
    // copy stays, saying why.
    fake.state.lock().unwrap().lie_size = false;
    let sized = download(&core, &origin, "sized.bin").await;
    let seq = core.export_download(sized, dest, true).await.unwrap();
    let e = export_state(&core, sized, seq, |s| s == ExportState::Completed || s == ExportState::Failed).await;
    assert_eq!((e.state, e.checked_by.as_deref(), e.local_kept), (ExportState::Completed, None, Some(LocalKept::SizeOnly)));
    assert!(!e.local_removed);
    assert!(Path::new(&core.get_download(sized).await.unwrap().summary.destination).is_file(), "a size match never removes the local copy");

    // MEGA is deferred: refused with the reason, whichever way it is asked.
    let mega = input("MEGA", Target::Mega { folder: "VoltGet".into() });
    let refused = core.add_cloud_destination(None, mega.clone(), CloudSecretInput::BotToken { token: testing::BOT_TOKEN.into() }).await.unwrap_err();
    assert!(refused.to_string().contains("MEGA is not available"), "{refused}");
    assert!(core.begin_cloud_sign_in(mega, None).await.unwrap_err().to_string().contains("MEGA is not available"));

    // SEC-12: a self-hosted S3-compatible server (any endpoint but Amazon's)
    // may store a part without checking its SHA-256. Its upload is checked
    // by size only, so the only local copy is kept, even when asked to go.
    let minio = core
        .add_cloud_destination(
            None,
            input("MinIO", Target::S3 { endpoint: "https://s3.fake".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: "exports".into(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    let kept = download(&core, &origin, "kept-on-minio.bin").await;
    let seq = core.export_download(kept, minio, true).await.unwrap();
    let e = export_state(&core, kept, seq, |s| s == ExportState::Completed || s == ExportState::Failed).await;
    assert_eq!((e.state, e.checked_by.as_deref(), e.local_kept), (ExportState::Completed, None, Some(LocalKept::SizeOnly)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let d = core.get_download(kept).await.unwrap();
    assert!(!d.summary.exports[0].local_removed);
    assert!(Path::new(&d.summary.destination).exists(), "a size check alone never deletes the only local copy");

    // Verified by content (Amazon S3 checks every part's SHA-256): removed, as asked.
    let bucket = core
        .add_cloud_destination(
            None,
            input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: "exports".into(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    let gone = download(&core, &origin, "gone.bin").await;
    let seq = core.export_download(gone, bucket, true).await.unwrap();
    let e = export_state(&core, gone, seq, |s| s == ExportState::Completed || s == ExportState::Failed).await;
    assert_eq!((e.state, e.checked_by.as_deref()), (ExportState::Completed, Some("s3_part_sha256")));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !core.get_download(gone).await.unwrap().summary.exports[0].local_removed {
        assert!(Instant::now() < deadline, "never removed");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(!Path::new(&core.get_download(gone).await.unwrap().summary.destination).exists());
    core.shutdown().await.unwrap();
}

/// Two exports of one download, the first verified by content and asked to
/// remove the local copy: the copy stays until the second has sent it, and
/// goes after (O-CLD-D1). Before, the first removed it while the second was
/// still waiting, and the second failed with nothing to send.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_local_copy_waits_for_every_export_of_the_download() {
    let dir = scratch("two-exports");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(700_000))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    // One export at a time, in the order asked: the second is still waiting
    // when the first is verified.
    core.set_cloud_settings(Some(1), None).await.unwrap();
    let bucket = core
        .add_cloud_destination(
            None,
            input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: "exports".into(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    let channel = core
        .add_cloud_destination(None, input("Channel", Target::Telegram { chat_id: "-1001234567890".into(), api_base: None }), CloudSecretInput::BotToken { token: testing::BOT_TOKEN.into() })
        .await
        .unwrap();
    let id = download(&core, &origin, "both.bin").await;
    let path = PathBuf::from(core.get_download(id).await.unwrap().summary.destination);
    let first = core.export_download(id, bucket, true).await.unwrap();
    let second = core.export_download(id, channel, false).await.unwrap();
    let e = export_state(&core, id, first, |s| s.is_finished()).await;
    assert_eq!((e.state, e.checked_by.as_deref()), (ExportState::Completed, Some("s3_part_sha256")));
    let e = export_state(&core, id, second, |s| s.is_finished()).await;
    assert_eq!(e.state, ExportState::Completed, "the second export lost its file: {:?}", e.error);
    // Both sent: now it goes, as the first asked.
    let deadline = Instant::now() + Duration::from_secs(10);
    while path.exists() {
        assert!(Instant::now() < deadline, "the local copy was never removed");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let exports = core.get_download(id).await.unwrap().summary.exports;
    assert!(exports.iter().find(|e| e.seq == first).unwrap().local_removed);
    core.shutdown().await.unwrap();
}

/// A verified export asked to remove the local copy waits for the
/// download's malware scan to settle (O-CLD-D2): a manual export is not held
/// for the scan, and removed the file the scan was still reading.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_verified_export_never_removes_a_file_whose_scan_has_not_settled() {
    use voltget_scan::testing::{FakeScanner, Step};
    let dir = scratch("scan-first");
    let fake = Arc::new(FakeCloud::new());
    let mut cfg = config(&dir.0, &fake);
    let scanner = FakeScanner::always(voltget_scan::Verdict::Clean);
    scanner.otherwise(Step::after(voltget_scan::Verdict::Clean, Duration::from_secs(4)));
    cfg.scanner = Some(Arc::new(scanner));
    let core = VoltGetCore::start(cfg).await.unwrap();
    // Scanning is the user's choice and off until they turn it on (26ffad2):
    // with it off nothing is queued and there is no scan to wait for.
    core.set_scan_settings(voltget_app_api::ScanSettings { enabled: true, ..voltget_app_api::ScanSettings::default() }).await.unwrap();
    let bucket = core
        .add_cloud_destination(
            None,
            input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: String::new(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    let path = dir.0.join("downloads").join("scanned.bin");
    std::fs::write(&path, vec![5u8; 300_000]).unwrap();
    let id = core.complete_for_test(&path).await;
    let seq = core.export_download(id, bucket, true).await.unwrap();
    let e = export_state(&core, id, seq, |s| s.is_finished()).await;
    assert_eq!((e.state, e.checked_by.as_deref()), (ExportState::Completed, Some("s3_part_sha256")));
    let scanning = core.get_download(id).await.unwrap().summary.scan.map(|s| s.state);
    assert!(matches!(scanning, Some(voltget_app_api::ScanState::Queued | voltget_app_api::ScanState::Scanning)), "the scan finished first: {scanning:?}");
    assert!(path.is_file(), "removed while its scan was still running");
    // The scan clears it: now it goes, as asked.
    let deadline = Instant::now() + Duration::from_secs(20);
    while path.exists() {
        assert!(Instant::now() < deadline, "never removed after the scan: {:?}", core.get_download(id).await.unwrap().summary.exports);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rule_exports_what_it_matches_once_it_completes() {
    let dir = scratch("rule");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(300_000))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let dest = core
        .add_cloud_destination(
            None,
            input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: String::new(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    core.add_rule(RuleInput {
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
    let id = download(&core, &origin, "backup.bin").await;
    let e = export_state(&core, id, 1, |s| s == ExportState::Completed || s == ExportState::Failed).await;
    assert_eq!(e.state, ExportState::Completed, "{e:?}");
    assert_eq!(fake.files().len(), 1);
    // A pipeline run again (a start that found it cut off after the export
    // was made) does not export it twice (MP3 Phase L, IR-3).
    core.rerun_completion_pipeline_for_test(id).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(core.get_download(id).await.unwrap().summary.exports.len(), 1);
    assert_eq!(fake.files().len(), 1);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_export_resumes_from_its_sealed_session_after_a_restart() {
    let dir = scratch("restart");
    let fake = Arc::new(FakeCloud::new());
    let body = Behaviour::pseudo_random(2_000_000);
    let origin = TestOrigin::start(Behaviour::serving(body.clone())).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let dest = core
        .add_cloud_destination(
            None,
            input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: String::new(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    let id = download(&core, &origin, "big.bin").await;
    // The network goes after a few parts: the export waits to try again.
    {
        let mut s = fake.state.lock().unwrap();
        s.offline_after = Some(s.requests + 4);
    }
    let seq = core.export_download(id, dest, false).await.unwrap();
    let e = export_state(&core, id, seq, |s| s == ExportState::Retrying || s == ExportState::Failed).await;
    assert_eq!(e.state, ExportState::Retrying);
    assert!(e.committed > 0 && e.committed < body.len() as u64, "part way: {}", e.committed);
    let sent_before = fake.received("s3");
    core.shutdown().await.unwrap();

    fake.state.lock().unwrap().offline_after = None;
    let core = start(&dir.0, &fake).await;
    core.retry_export(id, seq).await.unwrap();
    let e2 = export_state(&core, id, seq, |s| s == ExportState::Completed || s == ExportState::Failed).await;
    assert_eq!(e2.state, ExportState::Completed, "{e2:?}");
    assert!(fake.files()[0].bytes == body.as_ref());
    let resent = fake.received("s3") - sent_before;
    assert!(resent <= body.len() as u64 - e.committed + 320 * 1024, "sent {resent} to finish from {}", e.committed);
    core.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_s3_export_abandons_its_upload_so_the_bucket_keeps_no_parts() {
    let dir = scratch("abort");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(2_000_000))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let bucket = || input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: String::new(), path_style: true });
    let keys = || CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None };
    let dest = core.add_cloud_destination(None, bucket(), keys()).await.unwrap();
    let interrupted = |name: &'static str, dest: u32| {
        let (core, fake, origin) = (&core, &fake, &origin);
        async move {
            let id = download(core, origin, name).await;
            {
                let mut s = fake.state.lock().unwrap();
                s.offline_after = Some(s.requests + 4);
            }
            let seq = core.export_download(id, dest, false).await.unwrap();
            let e = export_state(core, id, seq, |s| s == ExportState::Retrying || s == ExportState::Failed).await;
            assert_eq!(e.state, ExportState::Retrying);
            assert!(e.committed > 0, "some parts are in the bucket");
            fake.state.lock().unwrap().offline_after = None;
            (id, seq)
        }
    };
    let wait_aborted = |n: u32| {
        let fake = fake.clone();
        async move {
            let deadline = Instant::now() + Duration::from_secs(10);
            while fake.state.lock().unwrap().aborted < n {
                assert!(Instant::now() < deadline, "the multipart upload was never abandoned");
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }
    };

    // Cancelled by the user while it waits to try again.
    let (id, seq) = interrupted("cancelled.bin", dest).await;
    core.cancel_export(id, seq).await.unwrap();
    wait_aborted(1).await;
    assert_eq!(core.get_download(id).await.unwrap().summary.exports[0].state, ExportState::Cancelled);

    // Its destination removed.
    let (_, _) = interrupted("removed.bin", dest).await;
    core.remove_cloud_destination(dest).await.unwrap();
    wait_aborted(2).await;

    // Stopped by a shutdown instead: kept, to go on next time.
    let dest = core.add_cloud_destination(None, bucket(), keys()).await.unwrap();
    let (_, _) = interrupted("kept.bin", dest).await;
    core.shutdown().await.unwrap();
    assert_eq!(fake.state.lock().unwrap().aborted, 2, "a shutdown never abandons an upload");
    assert!(fake.files().is_empty());
}

/// Cloud Export V2 (MASTER PROMPT 3, Phase K): keys are checked before
/// they are kept and a refusal says why; temporary S3 credentials (STS)
/// export and, once expired, ask for new keys; a chat cannot be told to
/// fail on a taken name; the providers say what they are.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connecting_says_what_is_wrong_and_temporary_keys_work_until_they_expire() {
    let dir = scratch("v2-connect");
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &fake).await;
    let bucket = |b: &str| input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: b.into(), prefix: String::new(), path_style: true });
    let keys = |token: Option<&str>| CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: token.map(String::from) };

    let err = core.add_cloud_destination(None, bucket("no-such-bucket"), keys(None)).await.unwrap_err();
    assert!(err.to_string().contains("does not exist"), "{err}");
    // GUI-095: wrong keys are refused with what is wrong, and the secret is
    // not in the answer.
    let wrong = CloudSecretInput::S3Keys { access_key_id: "AKIAOTHER".into(), secret_access_key: "wrong-secret-7f2e".into(), session_token: None };
    let err = core.add_cloud_destination(None, bucket("voltget-test"), wrong).await.unwrap_err().to_string();
    assert!(err.contains("did not accept these keys"), "{err}");
    assert!(!err.contains("wrong-secret-7f2e"), "{err}");
    assert!(core.cloud_destinations().await.is_empty(), "nothing refused is kept");

    // Temporary credentials: the token is required, sealed, and never shown.
    const TOKEN: &str = "FwoGZXIvYXdzEFAKEsessiontoken";
    fake.state.lock().unwrap().s3_session_token = Some(TOKEN.into());
    assert!(core.add_cloud_destination(None, bucket("voltget-test"), keys(None)).await.is_err(), "a temporary key without its token");
    let dest = core.add_cloud_destination(None, bucket("voltget-test"), keys(Some(TOKEN))).await.unwrap();
    assert!(!serde_json::to_string(&core.cloud_destinations().await).unwrap().contains(TOKEN), "settings hold no secret");
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(700_000))).await.unwrap();
    let id = download(&core, &origin, "sts.bin").await;
    let seq = core.export_download(id, dest, false).await.unwrap();
    let e = export_state(&core, id, seq, |s| s.is_finished()).await;
    assert_eq!(e.state, ExportState::Completed, "{:?}", e.error);
    assert_eq!(e.checked_by.as_deref(), Some("s3_part_sha256"));

    // The token runs out: the export waits for new keys, and says so.
    fake.state.lock().unwrap().s3_token_expired = true;
    let id2 = download(&core, &origin, "sts-expired.bin").await;
    let seq2 = core.export_download(id2, dest, false).await.unwrap();
    let e = export_state(&core, id2, seq2, |s| s == ExportState::AuthRequired || s.is_finished()).await;
    assert_eq!(e.state, ExportState::AuthRequired);
    assert_eq!(core.cloud_destinations().await.iter().find(|d| d.id == dest).and_then(|d| d.attention), Some(CloudAttention::SignInAgain));

    // A chat keeps every message: "fail if the name is taken" is refused.
    let mut chat = input("Channel", Target::Telegram { chat_id: "-1001234567890".into(), api_base: None });
    chat.conflict = Conflict::Fail;
    assert!(core.add_cloud_destination(None, chat, CloudSecretInput::BotToken { token: testing::BOT_TOKEN.into() }).await.is_err());

    // What each provider is, from the Core.
    let providers = core.cloud_providers();
    let find = |p: CloudProvider| providers.iter().find(|i| i.provider == p).cloned().unwrap();
    assert_eq!(find(CloudProvider::Telegram).facts.unwrap().class, voltget_cloud::ProviderClass::ChatDelivery);
    assert!(find(CloudProvider::S3).presets.iter().any(|p| p.id == "cloudflare_r2"));
    assert!(find(CloudProvider::GoogleDrive).presets.is_empty());
    assert!(!find(CloudProvider::Mega).facts.unwrap().shipped, "listed, not shipped");
    core.shutdown().await.unwrap();
}

/// A verified export that asks for the local copy to go leaves an archive
/// an extraction is still reading, says so, and removes it once the
/// extraction is done (MP3 Phase L, IR-2).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_local_copy_of_an_archive_waits_for_its_extraction() {
    let dir = scratch("extracting");
    let fake = Arc::new(FakeCloud::new());
    let mut cfg = config(&dir.0, &fake);
    // Long enough for the export to finish while it runs.
    cfg.archive_engine = Some(Arc::new(FakeEngine::new(Script { steps: 100, step_ms: 50, ..Script::ok() })));
    cfg.scanner = Some(Arc::new(voltget_scan::testing::FakeScanner::always(voltget_scan::Verdict::Clean)));
    let core = VoltGetCore::start(cfg).await.unwrap();
    core.set_archive_settings(ArchiveSettings { policy: ArchivePolicy::Auto, concurrency: 1, ..Default::default() }).await.unwrap();
    let bucket = core
        .add_cloud_destination(
            None,
            input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: String::new(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    let path = dir.0.join("downloads").join("bundle.zip");
    std::fs::write(&path, voltget_archive::testing::zip(&[Item::file("a.txt", b"inside")])).unwrap();
    let id = core.complete_for_test(&path).await;
    let archive = |want: ArchiveState| {
        let core = &core;
        async move {
            let deadline = Instant::now() + Duration::from_secs(30);
            while core.get_download(id).await.unwrap().summary.archive.map(|a| a.state) != Some(want) {
                assert!(Instant::now() < deadline, "never {want:?}: {:?}", core.get_download(id).await.unwrap().summary.archive);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    archive(ArchiveState::Extracting).await;

    let seq = core.export_download(id, bucket, true).await.unwrap();
    let e = export_state(&core, id, seq, |s| s == ExportState::Completed || s == ExportState::Failed).await;
    assert_eq!((e.state, e.local_kept, e.local_removed), (ExportState::Completed, Some(LocalKept::Extracting), false));
    assert_eq!(core.get_download(id).await.unwrap().summary.archive.map(|a| a.state), Some(ArchiveState::Extracting), "the export finished first");
    assert!(path.is_file(), "removed while the extraction was reading it");

    archive(ArchiveState::Complete).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !core.get_download(id).await.unwrap().summary.exports[0].local_removed {
        assert!(Instant::now() < deadline, "never removed: {:?}", core.get_download(id).await.unwrap().summary.exports);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(core.get_download(id).await.unwrap().summary.exports[0].local_kept, None);
    assert!(!path.exists());
    core.shutdown().await.unwrap();
}

/// "When everything has finished" waits for a finished download's export:
/// a shutdown armed for it must not cut off an upload that is retrying
/// (MP3 Phase L, IR-1). It fires once the export is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_completion_action_waits_for_a_finished_downloads_export() {
    let dir = scratch("completion");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(300_000))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let dest = core
        .add_cloud_destination(
            None,
            input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: String::new(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    // Planned by a rule, so the export exists from the moment the download completes.
    core.add_rule(RuleInput {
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
    // The cloud cannot be reached: the export will wait to try again.
    {
        let mut s = fake.state.lock().unwrap();
        s.offline_after = Some(s.requests);
    }
    // Firing disarms the action, so whether it is still armed says whether it fired.
    core.set_completion_action(CompletionAction::Shutdown).await.unwrap();
    let id = download(&core, &origin, "backup.bin").await;
    export_state(&core, id, 1, |s| s == ExportState::Retrying).await;

    // Finished, its export retrying: not "everything has finished", however
    // often that is asked.
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        core.check_all_finished().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(core.completion_action(), CompletionAction::Shutdown, "fired while the export was still to do");

    // The cloud is back and the export finishes: now it fires.
    fake.state.lock().unwrap().offline_after = None;
    core.retry_export(id, 1).await.unwrap();
    export_state(&core, id, 1, |s| s == ExportState::Completed).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    while core.completion_action() != CompletionAction::None {
        assert!(Instant::now() < deadline, "never fired after the export finished");
        core.check_all_finished().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    core.shutdown().await.unwrap();
}

/// `VOLTGET_RULE_COMPLETIONS` (1,000) downloads that a rule exports: each is
/// exported exactly once, to its own name, and a rule that matches none of
/// them never fires (N-AUT-01).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "N-AUT-01: 1,000 completions (VOLTGET_RULE_COMPLETIONS)"]
async fn a_rule_fires_exactly_once_for_each_of_a_thousand_completions() {
    let n: usize = std::env::var("VOLTGET_RULE_COMPLETIONS").ok().and_then(|v| v.parse().ok()).unwrap_or(1000);
    let dir = scratch("rule-many");
    let fake = Arc::new(FakeCloud::new());
    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(8 * 1024))).await.unwrap();
    let core = start(&dir.0, &fake).await;
    let dest = core
        .add_cloud_destination(
            None,
            input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: String::new(), path_style: true }),
            CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        )
        .await
        .unwrap();
    for (name, ext) in [("Back up .bin files", "bin"), ("Back up .iso files", "iso")] {
        core.add_rule(RuleInput {
            name: name.into(),
            enabled: true,
            priority: 1,
            match_all: true,
            conditions: vec![Condition::Extension { values: vec![ext.into()] }],
            actions: vec![Action::ExportTo { destination: dest, delete_local: false }],
            stop: false,
        })
        .await
        .unwrap();
    }
    let started = Instant::now();
    let mut ids = Vec::new();
    for i in 0..n {
        let mut req = CreateDownloadRequest::new(origin.file_url(), "");
        req.file_name = Some(format!("part-{i:04}.bin"));
        ids.push(core.create_download(req).await.unwrap());
    }
    let deadline = Instant::now() + Duration::from_secs(60 + n as u64);
    loop {
        let all = core.list_downloads().await;
        let done = all.iter().filter(|d| d.state == DownloadState::Completed && d.exports.iter().all(|e| e.state == ExportState::Completed) && !d.exports.is_empty()).count();
        if done == n {
            break;
        }
        let failed: Vec<_> = all.iter().filter(|d| d.state == DownloadState::Failed || d.exports.iter().any(|e| e.state == ExportState::Failed)).map(|d| (d.id, d.state, d.exports.clone())).take(3).collect();
        assert!(failed.is_empty(), "{failed:?}");
        assert!(Instant::now() < deadline, "{done} of {n} exported after {:?}", started.elapsed());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let took = started.elapsed();
    // Settled: nothing more arrives after a pause.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for id in &ids {
        assert_eq!(core.get_download(*id).await.unwrap().summary.exports.len(), 1, "{id:?}");
    }
    let mut names: Vec<String> = fake.files().into_iter().map(|f| f.name).collect();
    assert_eq!(names.len(), n, "one stored file per completion");
    names.sort();
    names.dedup();
    assert_eq!(names.len(), n, "each under its own name");
    eprintln!("N-AUT-01: {n} completions downloaded and exported by rule in {took:?}");
    core.shutdown().await.unwrap();
}
