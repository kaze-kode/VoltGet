// SPDX-License-Identifier: AGPL-3.0-only
//! Exports end to end against the in-memory fakes (`testing`): every
//! provider, the ways an export can be interrupted or refused, and the
//! checks that make "done" mean "verified". Fakes model each API; they are
//! not the providers (real-provider validation is separate).

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_cloud::http::RetryPolicy;
use voltget_cloud::testing::{self, FakeCloud};
use voltget_cloud::upload::Phase;
use voltget_cloud::{CloudError, Conflict, Credentials, Export, LocalIdentity, Progress, Target, UploadSession};

struct File(PathBuf);
impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn file(tag: &str, len: usize) -> (File, Vec<u8>) {
    let bytes: Vec<u8> = (0..len).map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 11) as u8).collect();
    let p = std::env::temp_dir().join(format!("voltget-cloud-{tag}-{}.bin", std::process::id()));
    std::fs::write(&p, &bytes).unwrap();
    (File(p), bytes)
}

#[derive(Default)]
struct Seen {
    phases: Mutex<Vec<Phase>>,
    committed: Mutex<Vec<(u64, UploadSession)>>,
    creds: Mutex<Option<Credentials>>,
}

impl Progress for Seen {
    fn phase(&self, phase: Phase) {
        self.phases.lock().unwrap().push(phase);
    }
    fn committed(&self, bytes: u64, session: &UploadSession) {
        self.committed.lock().unwrap().push((bytes, session.clone()));
    }
    fn credentials(&self, creds: &Credentials) {
        *self.creds.lock().unwrap() = Some(creds.clone());
    }
}

impl Seen {
    fn last(&self) -> (u64, UploadSession) {
        self.committed.lock().unwrap().last().cloned().unwrap_or_default()
    }
}

const KIB: u64 = 1024;
const LEN: usize = 1_300_000;

fn target(kind: &str) -> Target {
    match kind {
        "drive" => Target::GoogleDrive { folder: "VoltGet".into() },
        "onedrive" => Target::OneDrive { folder: "VoltGet/Exports".into() },
        "dropbox" => Target::Dropbox { folder: "VoltGet".into() },
        "s3" => Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: "exports/".into(), path_style: true },
        _ => Target::Telegram { chat_id: "-1001234567890".into(), api_base: None },
    }
}

fn creds(kind: &str, fake: &FakeCloud) -> Credentials {
    match kind {
        "s3" => Credentials::S3 { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        "telegram" => Credentials::Telegram { bot_token: testing::BOT_TOKEN.into() },
        _ => fake.oauth(),
    }
}

/// Chunks small enough that a 1.3 MB file takes several, each a multiple
/// the provider accepts.
fn chunk(kind: &str) -> u64 {
    match kind {
        "drive" => 256 * KIB,
        "onedrive" => 320 * KIB,
        _ => 256 * KIB,
    }
}

fn export(kind: &str, fake: &FakeCloud, f: &File, session: UploadSession, committed: u64) -> Export {
    let identity = LocalIdentity::of(&f.0, None).unwrap();
    let mut e = Export::new(target(kind), creds(kind, fake), f.0.clone(), "report 2026 – final.bin".into(), identity, session, committed, Arc::new(AtomicBool::new(false)));
    e.endpoints = testing::endpoints();
    e.chunk_override = Some(chunk(kind));
    e.retry = RetryPolicy { attempts: 3, base_delay: Duration::from_millis(5), max_delay: Duration::from_millis(20), max_retry_after: Duration::from_secs(5) };
    e
}

const RESUMABLE: [&str; 4] = ["drive", "onedrive", "dropbox", "s3"];
const ALL: [&str; 5] = ["drive", "onedrive", "dropbox", "s3", "telegram"];

#[tokio::test]
async fn every_provider_uploads_and_verifies_the_file() {
    for kind in ALL {
        let fake = FakeCloud::new();
        let (f, bytes) = file(&format!("all-{kind}"), LEN);
        let seen = Seen::default();
        let v = export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &seen).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
        let stored = fake.files();
        assert_eq!(stored.len(), 1, "{kind}: one file");
        assert!(stored[0].bytes == bytes, "{kind}: the provider holds exactly the file");
        assert_eq!(v.remote.size, LEN as u64);
        let expect = match kind {
            "drive" => Some("sha256"),
            "onedrive" => Some("quick_xor"),
            "dropbox" => Some("dropbox_content_hash"),
            "s3" => Some("s3_part_sha256"),
            _ => None,
        };
        assert_eq!(v.remote.checked_by.as_deref(), expect, "{kind}");
        assert_eq!(seen.phases.lock().unwrap().last(), Some(&Phase::Verifying), "{kind}");
        assert!(fake.state.lock().unwrap().leaks.is_empty(), "{kind}: {:?}", fake.state.lock().unwrap().leaks);
    }
}

#[tokio::test]
async fn an_interrupted_export_resumes_without_sending_its_bytes_again() {
    for kind in RESUMABLE {
        let fake = FakeCloud::new();
        let (f, bytes) = file(&format!("resume-{kind}"), LEN);
        // The network goes after a few requests.
        fake.state.lock().unwrap().offline_after = Some(4);
        let seen = Seen::default();
        let first = export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &seen).await;
        assert!(matches!(first, Err(CloudError::Temporary(_))), "{kind}: {first:?}");
        let (at, session) = seen.last();
        assert!(at > 0 && at < LEN as u64, "{kind}: stopped part way, at {at}");
        let sent_before = fake.received(provider(kind));

        fake.state.lock().unwrap().offline_after = None;
        let seen2 = Seen::default();
        export(kind, &fake, &f, session, at).run(&fake, &seen2).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert!(fake.files()[0].bytes == bytes, "{kind}: the file is whole and right");
        let resent = fake.received(provider(kind)) - sent_before;
        assert!(resent <= LEN as u64 - at + chunk(kind), "{kind}: sent {resent} bytes to finish from {at}");
    }
}

fn provider(kind: &str) -> &'static str {
    match kind {
        "drive" => "google_drive",
        "onedrive" => "one_drive",
        "dropbox" => "dropbox",
        "s3" => "s3",
        _ => "telegram",
    }
}

#[tokio::test]
async fn an_expired_token_is_refreshed_once_and_a_revoked_one_asks_to_connect_again() {
    for kind in ["drive", "onedrive", "dropbox"] {
        let fake = FakeCloud::new();
        let (f, _) = file(&format!("refresh-{kind}"), LEN);
        let e = export(kind, &fake, &f, UploadSession::None, 0);
        fake.expire_access();
        let seen = Seen::default();
        e.run(&fake, &seen).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
        let fresh = seen.creds.lock().unwrap().clone().expect("the refreshed credentials are handed back to be sealed");
        let token = |c: &Credentials| match c {
            Credentials::OAuth { access_token, .. } => access_token.clone(),
            _ => String::new(),
        };
        assert_eq!(token(&fresh), token(&fake.oauth()), "{kind}: the token now in force");
        assert!(matches!(fresh, Credentials::OAuth { expires_unix, .. } if expires_unix > 0), "{kind}: with its new life");

        let fake = FakeCloud::new();
        let e = export(kind, &fake, &f, UploadSession::None, 0);
        fake.expire_access();
        fake.state.lock().unwrap().revoked = true;
        assert_eq!(e.run(&fake, &Seen::default()).await.unwrap_err(), CloudError::AuthRequired, "{kind}");
    }
}

#[tokio::test]
async fn a_slow_down_is_waited_out_and_a_long_one_is_not() {
    let fake = FakeCloud::new();
    let (f, _) = file("slow", LEN);
    fake.fault_with(testing::Fault { url_has: "upload_id".into(), status: 429, body: String::new(), headers: vec![("retry-after".into(), "1".into())] });
    let started = Instant::now();
    export("drive", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap();
    assert!(started.elapsed() >= Duration::from_secs(1), "Retry-After was honoured");

    // Telegram's FloodWait, longer than the export will hold a slot for.
    let fake = FakeCloud::new();
    fake.fault("sendDocument", 429, r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 600","parameters":{"retry_after":600}}"#);
    let err = export("telegram", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap_err();
    assert_eq!(err, CloudError::RateLimited { retry_after_secs: Some(600) });
    assert!(err.is_transient(), "retried later by the Core, not now");
}

#[tokio::test]
async fn full_storage_is_said_as_such() {
    for kind in ["drive", "onedrive", "dropbox"] {
        let fake = FakeCloud::new();
        fake.state.lock().unwrap().full = true;
        let (f, _) = file(&format!("full-{kind}"), LEN);
        assert_eq!(export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap_err(), CloudError::QuotaExceeded, "{kind}");
    }
}

#[tokio::test]
async fn a_provider_that_reports_another_size_or_checksum_never_completes_the_export() {
    for kind in ALL {
        let fake = FakeCloud::new();
        fake.state.lock().unwrap().lie_size = true;
        let (f, _) = file(&format!("liesize-{kind}"), LEN);
        assert!(matches!(export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await, Err(CloudError::Mismatch(_))), "{kind}: size");
    }
    for kind in ["drive", "onedrive", "dropbox"] {
        let fake = FakeCloud::new();
        fake.state.lock().unwrap().lie_hash = true;
        let (f, _) = file(&format!("liehash-{kind}"), LEN);
        assert!(matches!(export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await, Err(CloudError::Mismatch(_))), "{kind}: checksum");
    }
}

#[tokio::test]
async fn a_local_file_changed_since_the_export_began_is_never_resumed_into_its_session() {
    for kind in RESUMABLE {
        let fake = FakeCloud::new();
        let (f, _) = file(&format!("changed-{kind}"), LEN);
        fake.state.lock().unwrap().offline_after = Some(4);
        let seen = Seen::default();
        let e = export(kind, &fake, &f, UploadSession::None, 0);
        let identity = e.identity.clone();
        let _ = e.run(&fake, &seen).await;
        let (at, session) = seen.last();
        fake.state.lock().unwrap().offline_after = None;
        // Replaced by a file of the same size.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&f.0, vec![7u8; LEN]).unwrap();
        let mut again = export(kind, &fake, &f, session, at);
        again.identity = identity;
        assert_eq!(again.run(&fake, &Seen::default()).await.unwrap_err(), CloudError::LocalFileChanged, "{kind}");
        assert!(fake.files().is_empty(), "{kind}: nothing finished");
    }
}

#[tokio::test]
async fn telegram_limits_and_refusals_are_its_own() {
    let fake = FakeCloud::new();
    let (big, _) = file("tg-big", 50_000_001);
    let err = export("telegram", &fake, &big, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap_err();
    assert!(matches!(err, CloudError::TooLarge { .. }), "{err:?}");
    assert_eq!(fake.state.lock().unwrap().requests, 0, "refused before anything was sent");
    drop(big);

    let (f, _) = file("tg", 10_000);
    let mut wrong_chat = export("telegram", &fake, &f, UploadSession::None, 0);
    wrong_chat.target = Target::Telegram { chat_id: "-100999".into(), api_base: None };
    assert!(matches!(wrong_chat.run(&fake, &Seen::default()).await, Err(CloudError::InvalidDestination(_))));
    let mut wrong_token = export("telegram", &fake, &f, UploadSession::None, 0);
    wrong_token.credentials = Credentials::Telegram { bot_token: "1:WRONG".into() };
    assert_eq!(wrong_token.run(&fake, &Seen::default()).await.unwrap_err(), CloudError::AuthRequired);
}

#[tokio::test]
async fn s3_never_overwrites_unless_told_and_reports_a_missing_bucket() {
    let fake = FakeCloud::new();
    let (f, _) = file("s3-names", 300_000);
    export("s3", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap();
    let v = export("s3", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap();
    assert_eq!(v.remote.id, "exports/report 2026 – final (2).bin", "keep both: the second gets another key");
    let mut strict = export("s3", &fake, &f, UploadSession::None, 0);
    strict.conflict = Conflict::Fail;
    assert_eq!(strict.run(&fake, &Seen::default()).await.unwrap_err(), CloudError::AlreadyExists);
    assert_eq!(fake.files().len(), 2);

    let mut nowhere = export("s3", &fake, &f, UploadSession::None, 0);
    nowhere.target = Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "no-such-bucket".into(), prefix: String::new(), path_style: true };
    assert!(matches!(nowhere.run(&fake, &Seen::default()).await, Err(CloudError::InvalidDestination(_))));
    let mut bad_key = export("s3", &fake, &f, UploadSession::None, 0);
    bad_key.credentials = Credentials::S3 { access_key_id: "AKIAOTHER".into(), secret_access_key: "x".into(), session_token: None };
    assert_eq!(bad_key.run(&fake, &Seen::default()).await.unwrap_err(), CloudError::AuthRequired);
}

#[tokio::test]
async fn dropbox_keeps_both_names_and_a_cancel_stops_at_once() {
    let fake = FakeCloud::new();
    let (f, _) = file("db-both", 100_000);
    export("dropbox", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap();
    let v = export("dropbox", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap();
    assert_ne!(v.remote.name, "report 2026 – final.bin", "renamed, not overwritten");
    assert!(fake.state.lock().unwrap().leaks.is_empty(), "the header stayed ASCII for a non-ASCII name");

    let e = export("dropbox", &fake, &f, UploadSession::None, 0);
    e.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(e.run(&fake, &Seen::default()).await.unwrap_err(), CloudError::Cancelled);
}

#[tokio::test]
async fn sign_in_flows_give_sealable_credentials() {
    use voltget_cloud::oauth;
    let fake = FakeCloud::new();
    let ep = testing::endpoints();
    let client = voltget_cloud::OAuthClient { client_id: testing::CLIENT_ID.into(), client_secret: None };
    fake.state.lock().unwrap().device_pending_polls = 2;
    let d = oauth::device_start(&fake, &ep.microsoft_oauth, &client).await.unwrap();
    assert_eq!(d.user_code, "WDJB-MJHT");
    assert_eq!(oauth::device_poll(&fake, &ep.microsoft_oauth, &client, &d).await.unwrap(), oauth::DevicePoll::Pending);
    assert_eq!(oauth::device_poll(&fake, &ep.microsoft_oauth, &client, &d).await.unwrap(), oauth::DevicePoll::Pending);
    assert!(matches!(oauth::device_poll(&fake, &ep.microsoft_oauth, &client, &d).await.unwrap(), oauth::DevicePoll::Approved(Credentials::OAuth { .. })));

    let (verifier, challenge) = oauth::pkce();
    let url = oauth::authorize_url(&ep.dropbox_oauth, &client, &challenge).unwrap();
    assert!(url.contains("code_challenge_method=S256") && url.contains("token_access_type=offline"));
    assert!(oauth::exchange_code(&fake, &ep.dropbox_oauth, &client, "bad-code", &verifier).await.is_err());
    assert!(matches!(oauth::exchange_code(&fake, &ep.dropbox_oauth, &client, "good-code", &verifier).await.unwrap(), Credentials::OAuth { .. }));
}

// ── Cloud Export V2: sessions a provider forgot, conflicts, temporary keys ──

#[tokio::test]
async fn a_session_the_provider_forgot_starts_again_and_the_file_arrives_whole() {
    for kind in RESUMABLE {
        let fake = FakeCloud::new();
        let (f, bytes) = file(&format!("forgot-{kind}"), LEN);
        fake.state.lock().unwrap().offline_after = Some(4);
        let seen = Seen::default();
        let _ = export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &seen).await;
        let (at, session) = seen.last();
        assert!(at > 0 && !matches!(session, UploadSession::None), "{kind}: stopped part way with a session");
        // The session expires (or a lifecycle rule aborts the multipart
        // upload) while VoltGet is away.
        fake.state.lock().unwrap().offline_after = None;
        fake.forget_sessions();
        let seen2 = Seen::default();
        let v = export(kind, &fake, &f, session, at).run(&fake, &seen2).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
        let stored = fake.files();
        assert_eq!(stored.len(), 1, "{kind}: one file, not a fragment and a copy");
        assert!(stored[0].bytes == bytes, "{kind}: the file is whole and right");
        assert_eq!(v.remote.size, LEN as u64);
        assert!(v.remote.checked_by.is_some(), "{kind}: checked by content after starting again");
        assert!(seen2.committed.lock().unwrap().iter().any(|(b, _)| *b == 0), "{kind}: the record was told it starts from zero");
    }
}

#[tokio::test]
async fn an_s3_completion_whose_answer_was_lost_is_found_and_vouched_for_by_size_only() {
    let fake = FakeCloud::new();
    let (f, _) = file("s3-lost-answer", LEN);
    let seen = Seen::default();
    export("s3", &fake, &f, UploadSession::None, 0).run(&fake, &seen).await.unwrap();
    // VoltGet stopped after the service completed the upload, before it
    // recorded that: the record still holds every part and the upload id.
    let (at, session) = seen.last();
    assert_eq!(at, LEN as u64);
    let again = export("s3", &fake, &f, session, at).run(&fake, &Seen::default()).await.unwrap();
    assert_eq!(fake.files().len(), 1, "not sent a second time");
    assert_eq!(again.remote.checked_by, None, "the object is there at the right size, but its content was not seen checked: size only");
}

#[tokio::test]
async fn drive_fail_on_a_taken_name_really_fails_and_keep_both_keeps_both() {
    let fake = FakeCloud::new();
    let (f, _) = file("drive-names", 300_000);
    let mut first = export("drive", &fake, &f, UploadSession::None, 0);
    first.conflict = Conflict::Fail;
    first.run(&fake, &Seen::default()).await.expect("a free name is not a conflict");
    let mut strict = export("drive", &fake, &f, UploadSession::None, 0);
    strict.conflict = Conflict::Fail;
    assert_eq!(strict.run(&fake, &Seen::default()).await.unwrap_err(), CloudError::AlreadyExists);
    assert_eq!(fake.files().len(), 1, "nothing was sent for the refused one");
    export("drive", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap();
    let names: Vec<String> = fake.files().iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, ["report 2026 – final.bin", "report 2026 – final.bin"], "Drive keeps both side by side; nothing is overwritten");
}

#[test]
fn only_providers_that_can_fail_on_a_taken_name_say_so() {
    use voltget_cloud::ProviderKind;
    assert!(!ProviderKind::Telegram.honours_conflict_fail(), "a chat keeps every message: there is nothing to fail against");
    for p in [ProviderKind::GoogleDrive, ProviderKind::OneDrive, ProviderKind::Dropbox, ProviderKind::S3] {
        assert!(p.honours_conflict_fail(), "{p}");
    }
}

fn sts(token: &str) -> Credentials {
    Credentials::S3 { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: Some(token.into()) }
}

#[tokio::test]
async fn s3_temporary_credentials_sign_their_token_and_an_expired_one_asks_for_new_keys() {
    const TOKEN: &str = "FwoGZXIvYXdzEFAKE//session+token=";
    let fake = FakeCloud::new();
    fake.state.lock().unwrap().s3_session_token = Some(TOKEN.into());
    let (f, bytes) = file("s3-sts", LEN);

    // Without its token, a temporary key is not a key.
    assert_eq!(export("s3", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap_err(), CloudError::AuthRequired);

    let mut e = export("s3", &fake, &f, UploadSession::None, 0);
    e.credentials = sts(TOKEN);
    let v = e.run(&fake, &Seen::default()).await.unwrap();
    assert_eq!(v.remote.checked_by.as_deref(), Some("s3_part_sha256"));
    assert!(fake.files()[0].bytes == bytes);

    let mut wrong = export("s3", &fake, &f, UploadSession::None, 0);
    wrong.credentials = sts("another-token");
    assert_eq!(wrong.run(&fake, &Seen::default()).await.unwrap_err(), CloudError::AuthRequired);

    fake.state.lock().unwrap().s3_token_expired = true;
    let mut expired = export("s3", &fake, &f, UploadSession::None, 0);
    expired.credentials = sts(TOKEN);
    assert_eq!(expired.run(&fake, &Seen::default()).await.unwrap_err(), CloudError::AuthRequired, "an expired token asks for new keys");
    assert!(!format!("{:?}", sts(TOKEN)).contains("FwoG"), "the token never shows");
}

#[tokio::test]
async fn s3_keys_are_checked_before_they_are_kept_and_each_refusal_says_why() {
    use voltget_cloud::s3::check_access;
    let fake = FakeCloud::new();
    let good = target("s3");
    let keys = creds("s3", &fake);
    check_access(&fake, &good, &keys).await.expect("keys, bucket and region are right");
    assert!(fake.files().is_empty(), "the check writes nothing");

    let bad = Credentials::S3 { access_key_id: "AKIAOTHER".into(), secret_access_key: "x".into(), session_token: None };
    assert_eq!(check_access(&fake, &good, &bad).await.unwrap_err(), CloudError::AuthRequired);

    let nowhere = Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "no-such-bucket".into(), prefix: String::new(), path_style: true };
    assert!(matches!(check_access(&fake, &nowhere, &keys).await, Err(CloudError::InvalidDestination(m)) if m.contains("does not exist")));

    fake.state.lock().unwrap().s3_deny_list = true;
    let err = check_access(&fake, &good, &keys).await.unwrap_err();
    assert!(matches!(&err, CloudError::InvalidDestination(m) if m.contains("s3:ListBucket")), "{err:?}");
    // And an export with such keys could never tell a free name from a taken one.
    let (f, _) = file("s3-nolist", 10_000);
    assert!(matches!(export("s3", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await, Err(CloudError::InvalidDestination(_))));
    fake.state.lock().unwrap().s3_deny_list = false;

    fake.state.lock().unwrap().s3_bucket_region = Some("eu-west-1".into());
    let err = check_access(&fake, &good, &keys).await.unwrap_err();
    assert!(matches!(&err, CloudError::InvalidDestination(m) if m.contains("eu-west-1")), "{err:?}");
    let err = export("s3", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap_err();
    assert!(matches!(&err, CloudError::InvalidDestination(m) if m.contains("eu-west-1")), "an export says which region too: {err:?}");
}

// ── N-CLD-01: interruptions, token expiry and 429s mid-upload ─────────────

/// Progress that does something to the fake the first time the export has
/// committed `at` bytes or more.
struct At<'a> {
    seen: Seen,
    fake: &'a FakeCloud,
    at: Vec<u64>,
    act: fn(&FakeCloud),
    fired: Mutex<usize>,
}

impl<'a> At<'a> {
    fn new(fake: &'a FakeCloud, at: Vec<u64>, act: fn(&FakeCloud)) -> Self {
        Self { seen: Seen::default(), fake, at, act, fired: Mutex::new(0) }
    }
}

impl Progress for At<'_> {
    fn phase(&self, phase: Phase) {
        self.seen.phase(phase);
    }
    fn committed(&self, bytes: u64, session: &UploadSession) {
        self.seen.committed(bytes, session);
        let mut fired = self.fired.lock().unwrap();
        if self.at.get(*fired).is_some_and(|&at| bytes >= at) {
            *fired += 1;
            (self.act)(self.fake);
        }
    }
    fn credentials(&self, creds: &Credentials) {
        self.seen.credentials(creds);
    }
}

fn go_offline(fake: &FakeCloud) {
    let mut s = fake.state.lock().unwrap();
    s.offline_after = Some(s.requests);
}

const BIG: usize = 4 * 1024 * 1024;

/// Cut at 10 %, then at 50 %, then at 90 %, resumed each time from what the
/// provider had accepted: the file arrives whole, what is committed never
/// goes back, and only the chunk in flight at each cut is ever sent twice.
#[tokio::test]
async fn an_export_cut_at_ten_fifty_and_ninety_percent_resumes_each_time_without_resending() {
    for kind in RESUMABLE {
        let fake = FakeCloud::new();
        let (f, bytes) = file(&format!("cut-{kind}"), BIG);
        let (mut session, mut at) = (UploadSession::None, 0u64);
        for pct in [10, 50, 90] {
            let cut = At::new(&fake, vec![BIG as u64 * pct / 100], go_offline);
            let r = export(kind, &fake, &f, session.clone(), at).run(&fake, &cut).await;
            assert!(matches!(r, Err(CloudError::Temporary(_))), "{kind} {pct}%: {r:?}");
            let committed: Vec<u64> = cut.seen.committed.lock().unwrap().iter().map(|c| c.0).collect();
            assert!(committed.windows(2).all(|w| w[0] <= w[1]) && committed.first().is_none_or(|&c| c >= at), "{kind} {pct}%: committed went back: {committed:?} from {at}");
            (at, session) = cut.seen.last();
            assert!(at * 100 >= BIG as u64 * pct && at < BIG as u64, "{kind}: cut at {pct}% stopped at {at}");
            fake.state.lock().unwrap().offline_after = None;
        }
        let seen = Seen::default();
        export(kind, &fake, &f, session, at).run(&fake, &seen).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert!(seen.committed.lock().unwrap().iter().all(|c| c.0 >= at && c.0 <= BIG as u64), "{kind}: the last run went back");
        let stored = fake.files();
        assert_eq!(stored.len(), 1, "{kind}: one file, not one per resume");
        assert!(stored[0].bytes == bytes, "{kind}: the file is whole and right");
        let sent = fake.received(provider(kind));
        let clean = clean_send(kind, &f).await;
        assert!(sent <= clean + 3 * chunk(kind), "{kind}: {sent} bytes sent with three cuts, {clean} without");
    }
}

/// Bytes a provider receives for a clean export of `f`: the file plus the
/// requests around it.
async fn clean_send(kind: &str, f: &File) -> u64 {
    let fake = FakeCloud::new();
    export(kind, &fake, f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap();
    fake.received(provider(kind))
}

/// The access token expires twice part way through. Dropbox asks with it on
/// every chunk: it is refreshed each time, the upload carries on, nothing is
/// sent again beyond the refused chunk, and the token handed back is the one
/// in force. Drive and OneDrive upload to a session address that is its own
/// credential: they finish without needing it. Revoked meanwhile, Dropbox
/// asks to connect again and keeps what was accepted.
#[tokio::test]
async fn a_token_that_expires_mid_upload_is_refreshed_and_the_upload_carries_on() {
    for kind in ["drive", "onedrive", "dropbox"] {
        let fake = FakeCloud::new();
        let (f, bytes) = file(&format!("midexp-{kind}"), BIG);
        let p = At::new(&fake, vec![BIG as u64 / 3, BIG as u64 * 2 / 3], FakeCloud::expire_access);
        export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &p).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert_eq!(*p.fired.lock().unwrap(), 2, "{kind}: expired twice");
        assert!(fake.files()[0].bytes == bytes, "{kind}");
        let sent = fake.received(provider(kind));
        let clean = clean_send(kind, &f).await;
        assert!(sent <= clean + 2 * chunk(kind), "{kind}: {sent} bytes sent, {clean} without expiry");
        let handed = p.seen.creds.lock().unwrap().clone();
        if kind == "dropbox" {
            assert!(matches!((&handed, fake.oauth()), (Some(Credentials::OAuth { access_token: a, .. }), Credentials::OAuth { access_token: b, .. }) if *a == b), "{kind}: the token in force is handed back to be sealed");
        }

        let fake = FakeCloud::new();
        let p = At::new(&fake, vec![BIG as u64 / 2], |f| {
            f.expire_access();
            f.state.lock().unwrap().revoked = true;
        });
        let r = export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &p).await;
        if kind == "dropbox" {
            assert_eq!(r.unwrap_err(), CloudError::AuthRequired, "{kind}");
            assert!(p.seen.last().0 >= BIG as u64 / 2, "{kind}: what was accepted is kept");
        } else {
            r.unwrap_or_else(|e| panic!("{kind}: the session address carries the upload: {e}"));
        }
    }

    // S3 temporary keys expiring mid-upload: new keys are asked for.
    const TOKEN: &str = "FwoGZXIvYXdzEFAKE//session+token=";
    let fake = FakeCloud::new();
    fake.state.lock().unwrap().s3_session_token = Some(TOKEN.into());
    let (f, _) = file("midexp-s3", BIG);
    let p = At::new(&fake, vec![BIG as u64 / 2], |f| f.state.lock().unwrap().s3_token_expired = true);
    let mut e = export("s3", &fake, &f, UploadSession::None, 0);
    e.credentials = sts(TOKEN);
    assert_eq!(e.run(&fake, &p).await.unwrap_err(), CloudError::AuthRequired);
    assert!(p.seen.last().0 >= BIG as u64 / 2);
}

fn slow_down(fake: &FakeCloud) {
    for _ in 0..2 {
        fake.fault_with(testing::Fault { url_has: String::new(), status: 429, body: String::new(), headers: vec![("retry-after".into(), "1".into())] });
    }
}

/// A 429 storm: after every committed chunk, the next two requests are
/// refused with `Retry-After: 1`. Every wait is kept to (the test backoff is
/// 5 ms), and the file arrives whole with no chunk sent twice.
#[tokio::test]
#[ignore = "N-CLD-01 429 storm: about a minute"]
async fn a_storm_of_429s_is_waited_out_one_retry_after_at_a_time() {
    for kind in RESUMABLE {
        let fake = FakeCloud::new();
        let (f, bytes) = file(&format!("storm-{kind}"), BIG);
        let steps: Vec<u64> = (1..BIG as u64 / chunk(kind)).map(|i| i * chunk(kind)).collect();
        let storms = steps.len();
        let mut e = export(kind, &fake, &f, UploadSession::None, 0);
        e.retry.attempts = 3;
        let p = At::new(&fake, steps, slow_down);
        let started = Instant::now();
        e.run(&fake, &p).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
        let fired = *p.fired.lock().unwrap();
        let took = started.elapsed();
        eprintln!("N-CLD-01 {kind}: {fired} storms of two 429s in {took:?}");
        assert!(fired >= storms - 1, "{kind}: {fired} of {storms}");
        assert!(took >= Duration::from_secs(2 * fired as u64), "{kind}: Retry-After was cut short: {took:?} for {fired} storms");
        assert!(fake.files()[0].bytes == bytes, "{kind}");
        assert_eq!(fake.received(provider(kind)), clean_send(kind, &f).await, "{kind}: nothing sent twice");
    }
}

#[tokio::test]
async fn a_retry_after_given_as_a_date_is_waited_out() {
    let fake = FakeCloud::new();
    let (f, _) = file("slow-date", 300_000);
    // Three seconds from now, as an HTTP date (a 503 with it: "come back then").
    let at = voltget_cloud::unix_now() + 3;
    let stamp = voltget_cloud::sigv4::amz_date(at);
    let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"][stamp[4..6].parse::<usize>().unwrap() - 1];
    let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][((at / 86_400) % 7) as usize];
    let date = format!("{weekday}, {} {month} {} {}:{}:{} GMT", &stamp[6..8], &stamp[0..4], &stamp[9..11], &stamp[11..13], &stamp[13..15]);
    assert_eq!(voltget_cloud::http::http_date(&date), Some(at), "{date}");
    fake.fault_with(testing::Fault { url_has: "upload_id".into(), status: 503, body: String::new(), headers: vec![("retry-after".into(), date)] });
    let started = Instant::now();
    export("drive", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(1500), "the date was honoured, not the 5 ms test backoff");
}
