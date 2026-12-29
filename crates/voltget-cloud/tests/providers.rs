// SPDX-License-Identifier: AGPL-3.0-only
//! Nextcloud, generic WebDAV, MediaFire, Box and pCloud, end to end against
//! their fakes (`testing`), and Test Connection (`connect`) for all ten
//! providers: valid, refused, expired, refreshed, offline, the place there,
//! to be made, or not usable. The fakes model each documented API; they are
//! not the providers, and nothing here is real-provider validation.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use voltget_cloud::connect::{self, Access};
use voltget_cloud::http::RetryPolicy;
use voltget_cloud::testing::{self, FakeCloud};
use voltget_cloud::upload::Phase;
use voltget_cloud::{mediafire, oauth, pcloud, webdav, CloudError, Conflict, Credentials, Export, LocalIdentity, OAuthClient, Progress, Target, UploadSession};

struct File(PathBuf);
impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn file(tag: &str, len: usize) -> (File, Vec<u8>) {
    let bytes: Vec<u8> = (0..len).map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 11) as u8).collect();
    let p = std::env::temp_dir().join(format!("voltget-providers-{tag}-{}.bin", std::process::id()));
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
    fn first(&self) -> (u64, UploadSession) {
        self.committed.lock().unwrap().first().cloned().unwrap_or_default()
    }
}

const KIB: u64 = 1024;
const NAME: &str = "Résumé 2026 – final.bin";

fn target(kind: &str) -> Target {
    match kind {
        "nextcloud" => Target::Nextcloud { server: testing::NC_SERVER.into(), folder: "VoltGet/Exports".into(), private_network: false },
        "webdav" => Target::WebDav { endpoint: testing::DAV_ENDPOINT.into(), folder: "VoltGet".into(), private_network: false },
        "mediafire" => Target::MediaFire { folder: "VoltGet/Exports".into() },
        "box" => Target::Box { folder: "VoltGet/Exports".into() },
        _ => Target::PCloud { folder: "VoltGet/Exports".into() },
    }
}

fn creds(kind: &str, fake: &FakeCloud) -> Credentials {
    match kind {
        "nextcloud" => fake.nextcloud_creds(),
        "webdav" => fake.webdav_creds(),
        "mediafire" => fake.mediafire_creds(),
        "box" => fake.oauth(),
        _ => fake.pcloud_creds(),
    }
}

fn export(kind: &str, fake: &FakeCloud, f: &File, session: UploadSession, committed: u64) -> Export {
    let identity = LocalIdentity::of(&f.0, None).unwrap();
    let mut e = Export::new(target(kind), creds(kind, fake), f.0.clone(), NAME.into(), identity, session, committed, Arc::new(AtomicBool::new(false)));
    e.endpoints = testing::endpoints();
    e.retry = RetryPolicy { attempts: 3, base_delay: Duration::from_millis(5), max_delay: Duration::from_millis(20), max_retry_after: Duration::from_secs(5) };
    if kind == "nextcloud" {
        e.chunk_override = Some(256 * KIB);
    }
    e
}

const NEW: [&str; 5] = ["nextcloud", "webdav", "mediafire", "box", "pcloud"];

#[tokio::test]
async fn every_new_provider_uploads_and_checks_the_file_as_it_promises() {
    for kind in NEW {
        let fake = FakeCloud::new();
        let (f, bytes) = file(&format!("all-{kind}"), 1_300_000);
        let seen = Seen::default();
        let v = export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &seen).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
        let stored = fake.files();
        assert_eq!(stored.len(), 1, "{kind}: one file");
        assert!(stored[0].bytes == bytes, "{kind}: the provider holds exactly the file");
        assert_eq!(stored[0].name, NAME, "{kind}: under its own name");
        assert_eq!(v.remote.size, bytes.len() as u64);
        let expect = match kind {
            "mediafire" => Some("sha256"),
            "box" | "pcloud" => Some("sha1"),
            // WebDAV servers vouch for the size only.
            _ => None,
        };
        assert_eq!(v.remote.checked_by.as_deref(), expect, "{kind}");
        assert_eq!(seen.last().0, bytes.len() as u64, "{kind}: all of it accepted");
        assert_eq!(seen.last().1, UploadSession::None, "{kind}: nothing left to continue");
        assert!(fake.state.lock().unwrap().leaks.is_empty(), "{kind}: {:?}", fake.state.lock().unwrap().leaks);
    }
}

#[tokio::test]
async fn a_checksum_or_size_that_does_not_match_is_never_done() {
    for kind in NEW {
        for lie in ["size", "hash"] {
            if lie == "hash" && matches!(kind, "nextcloud" | "webdav") {
                continue;
            }
            let fake = FakeCloud::new();
            {
                let mut s = fake.state.lock().unwrap();
                if lie == "size" {
                    s.lie_size = true;
                } else {
                    s.lie_hash = true;
                }
            }
            let (f, _) = file(&format!("lie-{kind}-{lie}"), 300_000);
            let r = export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await;
            assert!(matches!(r, Err(CloudError::Mismatch(_))), "{kind} {lie}: {r:?}");
        }
    }
}

// ── Nextcloud and WebDAV ────────────────────────────────────────────────

#[tokio::test]
async fn nextcloud_continues_a_chunked_upload_from_the_chunks_it_holds() {
    let fake = FakeCloud::new();
    let (f, bytes) = file("nc-resume", 1_300_000);
    // The connection drops after the folders and two chunks.
    fake.state.lock().unwrap().offline_after = Some(9);
    let seen = Seen::default();
    let r = export("nextcloud", &fake, &f, UploadSession::None, 0).run(&fake, &seen).await;
    assert!(matches!(r, Err(CloudError::Temporary(_))), "{r:?}");
    let (done, session) = seen.last();
    assert!(done > 0 && done < bytes.len() as u64, "part of it was accepted: {done}");
    assert!(matches!(session, UploadSession::Nextcloud { .. }), "{session:?}");
    fake.state.lock().unwrap().offline_after = None;
    let again = Seen::default();
    export("nextcloud", &fake, &f, session, done).run(&fake, &again).await.unwrap();
    assert!(again.first().0 >= done, "went on from the chunks the server had ({} < {done})", again.first().0);
    assert!(fake.files()[0].bytes == bytes);
    assert!(fake.with_ext(|e| e.nc_uploads.is_empty()), "the upload's chunks are gone once assembled");
}

#[tokio::test]
async fn nextcloud_starts_again_when_its_chunks_expired() {
    let fake = FakeCloud::new();
    let (f, bytes) = file("nc-expired", 900_000);
    fake.state.lock().unwrap().offline_after = Some(8);
    let seen = Seen::default();
    let _ = export("nextcloud", &fake, &f, UploadSession::None, 0).run(&fake, &seen).await;
    let (done, session) = seen.last();
    fake.state.lock().unwrap().offline_after = None;
    // A day passes: the server removed the upload folder.
    fake.with_ext(|e| e.nc_uploads.clear());
    let again = Seen::default();
    export("nextcloud", &fake, &f, session, done).run(&fake, &again).await.unwrap();
    assert!(fake.files()[0].bytes == bytes);
}

#[tokio::test]
async fn an_existing_file_is_never_replaced_keep_both_numbers_and_fail_stops() {
    for kind in NEW {
        let fake = FakeCloud::new();
        let (f, _) = file(&format!("dup-{kind}"), 200_000);
        export(kind, &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.unwrap();
        let first = fake.files()[0].bytes.clone();
        // The same name again, keep both.
        let (g, other) = file(&format!("dup2-{kind}"), 150_000);
        let mut e = export(kind, &fake, &g, UploadSession::None, 0);
        e.conflict = Conflict::KeepBoth;
        let v = e.run(&fake, &Seen::default()).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert_eq!(v.remote.name, "Résumé 2026 – final (2).bin", "{kind}");
        let files = fake.files();
        assert!(files.iter().any(|x| x.name == NAME && x.bytes == first), "{kind}: the first file is untouched");
        assert!(files.iter().any(|x| x.name == v.remote.name && x.bytes == other), "{kind}");
        // Fail.
        let mut e = export(kind, &fake, &g, UploadSession::None, 0);
        e.conflict = Conflict::Fail;
        assert_eq!(e.run(&fake, &Seen::default()).await.err(), Some(CloudError::AlreadyExists), "{kind}");
        if kind == "webdav" {
            assert!(fake.with_ext(|x| !x.dav_files.keys().any(|k| k.ends_with(".part"))), "no temporary file is left behind");
        }
    }
}

#[tokio::test]
async fn webdav_refusals_say_what_to_do() {
    // A changed password.
    let fake = FakeCloud::new();
    let (f, _) = file("dav-refused", 100_000);
    fake.with_ext(|e| e.dav_revoked = true);
    assert_eq!(export("webdav", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.err(), Some(CloudError::AuthRequired));
    // A folder this account may only read.
    let fake = FakeCloud::new();
    fake.with_ext(|e| {
        e.dav_dirs.insert("dav.fake/dav/VoltGet/".into());
        e.dav_read_only.insert("dav.fake/dav/VoltGet/".into());
    });
    let r = export("webdav", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await;
    assert!(matches!(r, Err(CloudError::InvalidDestination(_))), "{r:?}");
    // Full.
    let fake = FakeCloud::new();
    fake.with_ext(|e| e.dav_full = true);
    assert_eq!(export("webdav", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.err(), Some(CloudError::QuotaExceeded));
    // A server without MOVE: said, and the temporary file removed.
    let fake = FakeCloud::new();
    fake.with_ext(|e| e.dav_no_move = true);
    let r = export("webdav", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await;
    assert!(matches!(r, Err(CloudError::Permanent(_))), "{r:?}");
}

#[tokio::test]
async fn a_generic_webdav_upload_starts_again_and_removes_what_was_left() {
    let fake = FakeCloud::new();
    let (f, bytes) = file("dav-restart", 400_000);
    // A temporary file from an interrupted attempt.
    let left = format!("{}/VoltGet/.voltget-0000000000000001.part", testing::DAV_ENDPOINT);
    fake.with_ext(|e| {
        e.dav_dirs.insert("dav.fake/dav/VoltGet/".into());
        e.dav_files.insert("dav.fake/dav/VoltGet/.voltget-0000000000000001.part".into(), vec![1, 2, 3]);
    });
    let seen = Seen::default();
    export("webdav", &fake, &f, UploadSession::WebDav { temp_url: left }, 123).run(&fake, &seen).await.unwrap();
    assert_eq!(seen.first().0, 0, "a generic server's upload is never said to continue");
    assert!(fake.with_ext(|e| !e.dav_files.keys().any(|k| k.ends_with(".part"))), "the earlier attempt's file is gone");
    assert!(fake.files()[0].bytes == bytes);
}

#[tokio::test]
async fn nextcloud_login_flow_makes_an_app_password_in_the_browser() {
    let fake = FakeCloud::new();
    fake.with_ext(|e| e.nc_login_pending = 2);
    let flow = webdav::login_start(&fake, "https://nc.fake/").await.unwrap();
    assert!(flow.login.starts_with("https://nc.fake/"));
    assert!(!format!("{flow:?}").contains("poll-secret"), "the poll token is never shown");
    assert_eq!(webdav::login_poll(&fake, "https://nc.fake", &flow).await.unwrap(), webdav::LoginPoll::Pending);
    assert_eq!(webdav::login_poll(&fake, "https://nc.fake", &flow).await.unwrap(), webdav::LoginPoll::Pending);
    let webdav::LoginPoll::Done(c) = webdav::login_poll(&fake, "https://nc.fake", &flow).await.unwrap() else { panic!("not signed in") };
    assert_eq!(c, fake.nextcloud_creds(), "an app password made for VoltGet, marked as VoltGet's own");
    // A server that names a poll address elsewhere is not followed.
    let fake = FakeCloud::new();
    fake.with_ext(|e| e.nc_login_foreign = true);
    assert!(webdav::login_start(&fake, "https://nc.fake").await.is_err());
    // Plain HTTP never.
    assert!(webdav::login_start(&fake, "http://nc.fake").await.is_err());
}

#[tokio::test]
async fn removing_a_nextcloud_destination_deletes_only_the_app_password_voltget_made() {
    let fake = FakeCloud::new();
    assert!(webdav::revoke_app_password(&fake, testing::NC_SERVER, &fake.nextcloud_creds()).await.unwrap());
    assert_eq!(fake.state.lock().unwrap().revocations, vec!["nextcloud"]);
    let typed = Credentials::WebDav { username: "ana@example.org".into(), password: "typed".into(), user_id: None, issued: false };
    assert!(!webdav::revoke_app_password(&fake, testing::NC_SERVER, &typed).await.unwrap(), "a password the user typed is theirs");
}

// ── MediaFire ────────────────────────────────────────────────────────────

#[tokio::test]
async fn mediafire_signs_in_once_and_keeps_its_turning_key() {
    let fake = FakeCloud::new();
    let app = mediafire::MediaFireApp { application_id: testing::MF_APP.into(), api_key: None };
    let c = mediafire::sign_in(&fake, testing::MF_BASE, &app, testing::MF_EMAIL, testing::MF_PASSWORD).await.unwrap();
    assert_eq!(c, fake.mediafire_creds());
    let wrong = mediafire::sign_in(&fake, testing::MF_BASE, &app, testing::MF_EMAIL, "nope").await;
    assert!(matches!(wrong, Err(CloudError::Permanent(ref m)) if !m.contains("nope")), "{wrong:?}");
    // An export over many calls: the key turns every second call; the one
    // the export reports last is the server's.
    let (f, _) = file("mf-key", 700_000);
    let seen = Seen::default();
    export("mediafire", &fake, &f, UploadSession::None, 0).run(&fake, &seen).await.unwrap();
    assert_eq!(seen.creds.lock().unwrap().clone(), Some(fake.mediafire_creds()), "the turned key was kept");
}

#[tokio::test]
async fn mediafire_recovers_a_key_turned_by_an_answer_that_never_arrived() {
    let fake = FakeCloud::new();
    let stale = fake.mediafire_creds();
    // The server turned the key; the answer that said so was lost.
    fake.with_ext(|e| e.mf_key = mediafire::next_key(e.mf_key));
    let (f, bytes) = file("mf-lost", 200_000);
    let mut e = export("mediafire", &fake, &f, UploadSession::None, 0);
    e.credentials = stale;
    e.run(&fake, &Seen::default()).await.unwrap();
    assert!(fake.files()[0].bytes == bytes);
}

#[tokio::test]
async fn mediafire_goes_on_from_the_units_it_holds_and_sends_nothing_it_has() {
    let fake = FakeCloud::new();
    let (f, bytes) = file("mf-resume", 700_000);
    fake.state.lock().unwrap().offline_after = Some(9);
    let seen = Seen::default();
    let r = export("mediafire", &fake, &f, UploadSession::None, 0).run(&fake, &seen).await;
    assert!(r.is_err());
    let sent_first = fake.received("mediafire");
    assert!(sent_first > 0 && sent_first < bytes.len() as u64);
    fake.state.lock().unwrap().offline_after = None;
    let mut e = export("mediafire", &fake, &f, seen.last().1, seen.last().0);
    e.credentials = seen.creds.lock().unwrap().clone().unwrap_or_else(|| fake.mediafire_creds());
    e.run(&fake, &Seen::default()).await.unwrap();
    assert_eq!(fake.received("mediafire"), bytes.len() as u64, "each unit was sent once");
    assert!(fake.files()[0].bytes == bytes);
    // The same content again is made from what MediaFire has: no bytes go.
    let (g, _) = file("mf-resume", 700_000);
    let mut e = export("mediafire", &fake, &g, UploadSession::None, 0);
    e.credentials = fake.mediafire_creds();
    e.conflict = Conflict::KeepBoth;
    e.run(&fake, &Seen::default()).await.unwrap();
    assert_eq!(fake.received("mediafire"), bytes.len() as u64, "instant: nothing sent again");
    assert_eq!(fake.files().len(), 2);
}

#[tokio::test]
async fn mediafire_full_or_a_lost_session_says_so() {
    let fake = FakeCloud::new();
    fake.with_ext(|e| e.mf_full = true);
    let (f, _) = file("mf-full", 100_000);
    assert_eq!(export("mediafire", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.err(), Some(CloudError::QuotaExceeded));
    let fake = FakeCloud::new();
    let e = export("mediafire", &fake, &f, UploadSession::None, 0);
    // The session ended at MediaFire (expired, or the password changed).
    fake.with_ext(|e| e.mf_token = "another-session".into());
    assert_eq!(e.run(&fake, &Seen::default()).await.err(), Some(CloudError::AuthRequired));
}

// ── Box ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn box_uploads_a_large_file_in_parts_and_continues_a_session() {
    let fake = FakeCloud::new();
    fake.with_ext(|e| e.box_part = 4 * 1024 * 1024);
    let (f, bytes) = file("box-big", 20_000_100);
    fake.state.lock().unwrap().offline_after = Some(12);
    let seen = Seen::default();
    let r = export("box", &fake, &f, UploadSession::None, 0).run(&fake, &seen).await;
    assert!(r.is_err());
    let (done, session) = seen.last();
    assert!(matches!(session, UploadSession::Box { .. }) && done > 0, "{session:?} {done}");
    let sent = fake.received("box");
    fake.state.lock().unwrap().offline_after = None;
    let v = export("box", &fake, &f, session, done).run(&fake, &Seen::default()).await.unwrap();
    assert_eq!(v.remote.checked_by.as_deref(), Some("sha1"));
    assert!(fake.received("box") - sent <= bytes.len() as u64 - done + 4 * 1024 * 1024, "only what Box lacked was sent again");
    assert!(fake.files()[0].bytes == bytes);
}

#[tokio::test]
async fn box_refreshes_through_the_token_service_and_never_holds_a_secret() {
    let fake = FakeCloud::new();
    let (f, _) = file("box-refresh", 100_000);
    let mut e = export("box", &fake, &f, UploadSession::None, 0);
    // The token the export holds stops working.
    fake.expire_access();
    let seen = Seen::default();
    e.retry.attempts = 1;
    e.run(&fake, &seen).await.unwrap();
    assert!(seen.creds.lock().unwrap().is_some(), "the refreshed token was handed back to be sealed");
    assert!(fake.state.lock().unwrap().leaks.is_empty(), "VoltGet sent no client secret");
    // A grant the user ended: connect again.
    let e = export("box", &fake, &f, UploadSession::None, 0);
    fake.state.lock().unwrap().revoked = true;
    fake.expire_access();
    let r = e.run(&fake, &Seen::default()).await;
    assert_eq!(r.err(), Some(CloudError::AuthRequired));
}

#[tokio::test]
async fn box_and_pcloud_sign_in_through_the_token_service() {
    let fake = FakeCloud::new();
    let e = testing::endpoints();
    let client = OAuthClient { client_id: "cid".into(), client_secret: None };
    let state = oauth::new_state();
    let pasted = format!("{state}:good-code");
    let code = oauth::pasted_code(&pasted, &state, true).unwrap();
    let v = oauth::exchange_with_service(&fake, &e.box_oauth, &client, code, Some("https://tokens.fake/box/callback")).await.unwrap();
    let c = oauth::credentials_from(&v, client.clone()).unwrap();
    assert!(matches!(c, Credentials::OAuth { refresh_token: Some(_), expires_unix, .. } if expires_unix > 0));
    assert!(oauth::pasted_code("forged:good-code", &state, true).is_err(), "another sign-in's code is refused before it is used");
    // pCloud: the region named by the answer, or found by asking.
    for named in [true, false] {
        for region in [0usize, 1] {
            let fake = FakeCloud::new();
            fake.with_ext(|x| {
                x.pc_region = region;
                x.pc_name_region = named;
            });
            let v = oauth::exchange_with_service(&fake, &e.pcloud_oauth, &client, "good-code", None).await.unwrap();
            let c = pcloud::credentials_from(&fake, &e.pcloud_hosts, &v).await.unwrap();
            assert_eq!(c, fake.pcloud_creds(), "named {named}, region {region}");
        }
    }
    assert!(fake.state.lock().unwrap().leaks.is_empty());
}

// ── pCloud ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn pcloud_sends_its_token_only_to_its_own_region() {
    let fake = FakeCloud::new();
    let (f, _) = file("pc-region", 100_000);
    let mut e = export("pcloud", &fake, &f, UploadSession::None, 0);
    e.credentials = Credentials::PCloud { access_token: testing::PC_TOKEN.into(), api_host: "https://api.evil.example".into() };
    let before = fake.state.lock().unwrap().requests;
    assert_eq!(e.run(&fake, &Seen::default()).await.err(), Some(CloudError::AuthRequired));
    assert_eq!(fake.state.lock().unwrap().requests, before, "nothing was sent");
    // The other region's host does not know the token.
    let mut e = export("pcloud", &fake, &f, UploadSession::None, 0);
    e.credentials = Credentials::PCloud { access_token: testing::PC_TOKEN.into(), api_host: "https://pcus.fake".into() };
    assert_eq!(e.run(&fake, &Seen::default()).await.err(), Some(CloudError::AuthRequired));
    fake.with_ext(|x| x.pc_full = true);
    assert_eq!(export("pcloud", &fake, &f, UploadSession::None, 0).run(&fake, &Seen::default()).await.err(), Some(CloudError::QuotaExceeded));
}

// ── Test Connection, all ten ────────────────────────────────────────────

fn all_targets() -> Vec<(&'static str, Target)> {
    vec![
        ("drive", Target::GoogleDrive { folder: "VoltGet".into() }),
        ("onedrive", Target::OneDrive { folder: "VoltGet/Exports".into() }),
        ("dropbox", Target::Dropbox { folder: "VoltGet".into() }),
        ("s3", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: "exports/".into(), path_style: true }),
        ("telegram", Target::Telegram { chat_id: "-1001234567890".into(), api_base: None }),
        ("nextcloud", target("nextcloud")),
        ("mediafire", target("mediafire")),
        ("box", target("box")),
        ("webdav", target("webdav")),
        ("pcloud", target("pcloud")),
    ]
}

fn all_creds(kind: &str, fake: &FakeCloud) -> Credentials {
    match kind {
        "s3" => Credentials::S3 { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
        "telegram" => Credentials::Telegram { bot_token: testing::BOT_TOKEN.into() },
        "drive" | "onedrive" | "dropbox" => fake.oauth(),
        k => creds(k, fake),
    }
}

#[tokio::test]
async fn test_connection_names_the_account_for_every_provider_and_writes_nothing() {
    for (kind, t) in all_targets() {
        let fake = FakeCloud::new();
        let e = testing::endpoints();
        let r = connect::check(&fake, &e, &t, &all_creds(kind, &fake)).await.unwrap_or_else(|err| panic!("{kind}: {err}"));
        assert!(r.account.is_some(), "{kind}: the account is named");
        assert!(!matches!(r.access, Access::Unavailable { .. }), "{kind}: {:?}", r.access);
        assert!(fake.files().is_empty(), "{kind}: nothing uploaded");
        let s = fake.state.lock().unwrap();
        assert!(s.folders.is_empty() && s.ext.mf_folders.is_empty() && s.ext.box_folders.is_empty() && s.ext.pc_folders.is_empty(), "{kind}: no folder made");
        assert_eq!(s.ext.dav_dirs.len(), 2, "{kind}: no WebDAV folder made");
    }
}

#[tokio::test]
async fn test_connection_tells_a_refused_account_from_an_unreachable_one() {
    for (kind, t) in all_targets() {
        let e = testing::endpoints();
        // Refused.
        let fake = FakeCloud::new();
        let bad = match kind {
            "s3" => Credentials::S3 { access_key_id: "AKIAWRONG".into(), secret_access_key: "wrong".into(), session_token: None },
            "telegram" => Credentials::Telegram { bot_token: "1:wrong".into() },
            "nextcloud" | "webdav" => Credentials::WebDav { username: "ana".into(), password: "wrong".into(), user_id: None, issued: false },
            "mediafire" => Credentials::MediaFire { session_token: "expired".into(), secret_key: 1, time: "1".into() },
            "pcloud" => Credentials::PCloud { access_token: "wrong".into(), api_host: "https://pceu.fake".into() },
            _ => Credentials::OAuth { access_token: "wrong".into(), refresh_token: None, expires_unix: 0, client: OAuthClient { client_id: testing::CLIENT_ID.into(), client_secret: None } },
        };
        let r = connect::check(&fake, &e, &t, &bad).await;
        assert_eq!(r.err(), Some(CloudError::AuthRequired), "{kind}: refused credentials");
        // Unreachable: the saved account stays as it was, and it says so.
        let fake = FakeCloud::new();
        fake.state.lock().unwrap().offline_after = Some(0);
        let r = connect::check(&fake, &e, &t, &all_creds(kind, &fake)).await;
        assert!(r.as_ref().is_err_and(CloudError::is_transient), "{kind}: {r:?}");
    }
}

#[tokio::test]
async fn an_expired_token_is_refreshed_and_handed_back_and_a_revoked_one_is_not() {
    for (kind, t) in all_targets().into_iter().filter(|(k, _)| matches!(*k, "drive" | "onedrive" | "dropbox" | "box")) {
        let fake = FakeCloud::new();
        let e = testing::endpoints();
        let mut c = fake.oauth();
        if let Credentials::OAuth { expires_unix, .. } = &mut c {
            *expires_unix = 1;
        }
        fake.expire_access();
        let r = connect::check(&fake, &e, &t, &c).await.unwrap_or_else(|err| panic!("{kind}: {err}"));
        let now = fake.oauth();
        let Credentials::OAuth { access_token: current, .. } = &now else { unreachable!() };
        assert!(matches!(&r.renewed, Some(Credentials::OAuth { access_token, expires_unix, .. }) if access_token == current && *expires_unix > 1), "{kind}: the refreshed token comes back to be sealed");
        // Refused by the provider without being past its life: refreshed once.
        fake.expire_access();
        let r = connect::check(&fake, &e, &t, &r.renewed.clone().unwrap()).await.unwrap();
        assert!(r.renewed.is_some(), "{kind}: refreshed after a refusal");
        // The grant was ended at the provider.
        let held = fake.oauth();
        fake.state.lock().unwrap().revoked = true;
        fake.expire_access();
        assert_eq!(connect::check(&fake, &e, &t, &held).await.err(), Some(CloudError::AuthRequired), "{kind}");
    }
}

#[tokio::test]
async fn test_connection_tells_the_place_apart_from_the_account() {
    let e = testing::endpoints();
    // Nextcloud: a read-only folder; the account's user id learned.
    let fake = FakeCloud::new();
    fake.with_ext(|x| {
        x.dav_dirs.insert("nc.fake/remote.php/dav/files/ana/VoltGet/".into());
        x.dav_dirs.insert("nc.fake/remote.php/dav/files/ana/VoltGet/Exports/".into());
        x.dav_read_only.insert("nc.fake/remote.php/dav/files/ana/VoltGet/Exports/".into());
    });
    let r = connect::check(&fake, &e, &target("nextcloud"), &fake.nextcloud_creds()).await.unwrap();
    assert!(matches!(r.access, Access::Unavailable { .. }), "{:?}", r.access);
    assert!(matches!(&r.renewed, Some(Credentials::WebDav { user_id: Some(id), .. }) if id == testing::NC_USER_ID), "the files' user id is learned");
    assert_eq!(r.server.as_deref(), Some("nc.fake"));
    // A writable folder that is there.
    fake.with_ext(|x| x.dav_read_only.clear());
    let r = connect::check(&fake, &e, &target("nextcloud"), &fake.nextcloud_creds()).await.unwrap();
    assert_eq!(r.access, Access::Writable);
    // WebDAV: not there yet; a server that reports no privileges says nothing either way.
    let fake = FakeCloud::new();
    assert_eq!(connect::check(&fake, &e, &target("webdav"), &fake.webdav_creds()).await.unwrap().access, Access::WillBeCreated);
    fake.with_ext(|x| {
        x.dav_dirs.insert("dav.fake/dav/VoltGet/".into());
        x.dav_no_privileges = true;
    });
    assert_eq!(connect::check(&fake, &e, &target("webdav"), &fake.webdav_creds()).await.unwrap().access, Access::Exists, "export permission not shown");
    // Telegram: the bot was removed from the chat.
    let fake = FakeCloud::new();
    fake.state.lock().unwrap().tg_bot_left = true;
    let tg = Target::Telegram { chat_id: "-1001234567890".into(), api_base: None };
    let r = connect::check(&fake, &e, &tg, &Credentials::Telegram { bot_token: testing::BOT_TOKEN.into() }).await.unwrap();
    assert!(matches!(r.access, Access::Unavailable { .. }), "the bot works; the chat does not");
    let other = Target::Telegram { chat_id: "-100999".into(), api_base: None };
    assert!(matches!(connect::check(&fake, &e, &other, &Credentials::Telegram { bot_token: testing::BOT_TOKEN.into() }).await.unwrap().access, Access::Unavailable { .. }));
    // S3: keys that may write but not look names up.
    let fake = FakeCloud::new();
    fake.state.lock().unwrap().s3_deny_list = true;
    let s3 = all_targets().into_iter().find(|(k, _)| *k == "s3").unwrap().1;
    let r = connect::check(&fake, &e, &s3, &all_creds("s3", &fake)).await.unwrap();
    assert!(matches!(r.access, Access::Unavailable { .. }), "limited permissions, said: {:?}", r.access);
    // Box: a read-only folder.
    let fake = FakeCloud::new();
    fake.with_ext(|x| {
        x.box_folders.insert("5".into(), ("0".into(), "VoltGet".into()));
        x.box_folders.insert("6".into(), ("5".into(), "Exports".into()));
        x.box_read_only.insert("6".into());
    });
    assert!(matches!(connect::check(&fake, &e, &target("box"), &fake.oauth()).await.unwrap().access, Access::Unavailable { .. }));
    // pCloud: the region is said.
    let fake = FakeCloud::new();
    assert_eq!(connect::check(&fake, &e, &target("pcloud"), &fake.pcloud_creds()).await.unwrap().server.as_deref(), Some("Europe"));
    // MediaFire: the turned key comes back.
    let fake = FakeCloud::new();
    fake.with_ext(|x| x.mf_rotate_every = 1);
    let r = connect::check(&fake, &e, &target("mediafire"), &fake.mediafire_creds()).await;
    let r = r.unwrap();
    assert_eq!(r.renewed, Some(fake.mediafire_creds()));
}

// ── A new form's WebDAV address: redirects and Nextcloud (RC2 issue 08) ──

fn dav_at(endpoint: &str) -> Target {
    Target::WebDav { endpoint: endpoint.into(), folder: "VoltGet".into(), private_network: false }
}

fn nc_password() -> Credentials {
    Credentials::WebDav { username: testing::NC_LOGIN.into(), password: testing::NC_APP_PASSWORD.into(), user_id: None, issued: false }
}

fn hosts_asked(fake: &FakeCloud) -> Vec<String> {
    fake.with_ext(|x| x.log.iter().map(|(_, url, _)| url.split("://").nth(1).unwrap_or("").split('/').next().unwrap_or("").to_string()).collect())
}

#[tokio::test]
async fn a_same_origin_redirect_is_tested_in_place_of_a_new_address_and_named_for_a_saved_one() {
    let e = testing::endpoints();
    let fake = FakeCloud::new();
    fake.with_ext(|x| {
        x.redirects.insert("dav.fake/old/".into(), (301, "/dav/".into()));
    });
    let typed = dav_at("https://dav.fake/old");
    let found = connect::check_new(&fake, &e, &typed, &fake.webdav_creds()).await.unwrap();
    assert_eq!(found.adopted, Some(dav_at("https://dav.fake/dav/")), "the canonical address, tested in full");
    assert_eq!(found.report.access, Access::WillBeCreated);
    assert_eq!(found.report.account.as_deref(), Some(testing::DAV_USER));
    // The address it went on to was asked with the password, at the same origin only.
    assert!(fake.with_ext(|x| x.log.iter().any(|(m, url, signed)| *m == voltget_cloud::Method::Propfind && url == "https://dav.fake/dav/" && *signed)));
    assert!(hosts_asked(&fake).iter().all(|h| h == "dav.fake"), "{:?}", hosts_asked(&fake));
    // A saved destination is checked as it is: the redirect is named, not followed.
    let fake = FakeCloud::new();
    fake.with_ext(|x| {
        x.redirects.insert("dav.fake/old/".into(), (301, "/dav/".into()));
    });
    let Err(CloudError::InvalidDestination(m)) = connect::check(&fake, &e, &typed, &fake.webdav_creds()).await else { panic!("a saved address is not changed") };
    let m = voltget_cloud::redact(&m);
    assert!(m.contains("the path /dav/ on https://dav.fake;") && m.contains("enter that address instead"), "{m}");
    assert!(fake.with_ext(|x| !x.log.iter().any(|(_, url, _)| url.starts_with("https://dav.fake/dav/"))), "nothing sent to where it pointed");
    // A fully working address is never replaced.
    let fake = FakeCloud::new();
    let found = connect::check_new(&fake, &e, &target("webdav"), &fake.webdav_creds()).await.unwrap();
    assert_eq!(found.adopted, None);
}

#[tokio::test]
async fn a_redirect_to_another_origin_or_to_plain_http_is_refused_named_and_never_contacted() {
    let e = testing::endpoints();
    for (to, says) in [("https://evil.fake/dav/?token=SECRET#frag", "another server, the path /dav/ on https://evil.fake;"), ("https://dav.fake:8443/dav/", "another server, the path /dav/ on https://dav.fake:8443;"), ("http://dav.fake/dav/", "the path /dav/ on http://dav.fake, which is not https://")] {
        let fake = FakeCloud::new();
        fake.with_ext(|x| {
            x.redirects.insert("dav.fake/dav/".into(), (302, to.into()));
        });
        let r = connect::check_new(&fake, &e, &target("webdav"), &fake.webdav_creds()).await;
        let Err(CloudError::InvalidDestination(m)) = r else { panic!("{to}: {r:?}") };
        let m = voltget_cloud::redact(&m);
        assert!(m.contains(says), "{to}: {m}");
        assert!(!m.contains("SECRET") && !m.contains("frag") && !m.contains("token"), "{to}: {m}");
        let asked = fake.with_ext(|x| x.log.clone());
        assert!(asked.iter().all(|(_, url, _)| url.starts_with("https://dav.fake/")), "{to}: only the typed origin was asked: {asked:?}");
        // Basic went only to the typed origin; the Nextcloud probe carried none.
        assert!(asked.iter().filter(|(_, url, _)| url.ends_with("/status.php")).all(|(_, _, signed)| !signed), "{to}");
    }
}

#[tokio::test]
async fn a_nextcloud_address_in_the_webdav_form_finds_the_accounts_webdav_folder() {
    let e = testing::endpoints();
    for typed in ["https://nc.fake", "https://nc.fake/", "https://nc.fake/index.php/apps/files/"] {
        let fake = FakeCloud::new();
        let found = connect::check_new(&fake, &e, &dav_at(typed), &nc_password()).await.unwrap_or_else(|err| panic!("{typed}: {err}"));
        assert_eq!(found.adopted, Some(dav_at("https://nc.fake/remote.php/dav/files/ana/")), "{typed}");
        assert_eq!(found.report.access, Access::WillBeCreated, "{typed}");
        let log = fake.with_ext(|x| x.log.clone());
        let probes: Vec<_> = log.iter().filter(|(_, url, _)| url.ends_with("/status.php")).collect();
        assert_eq!(probes.len(), 1, "{typed}: one status.php probe");
        assert!(probes.iter().all(|(m, url, signed)| *m == voltget_cloud::Method::Get && url == "https://nc.fake/status.php" && !signed), "{typed}: asked with no credentials: {probes:?}");
        assert!(log.iter().all(|(_, url, _)| url.starts_with("https://nc.fake/")), "{typed}: the typed origin only");
    }
    // A wrong password is said as one, not hidden behind the redirect.
    let fake = FakeCloud::new();
    let wrong = Credentials::WebDav { username: testing::NC_LOGIN.into(), password: "wrong".into(), user_id: None, issued: false };
    assert_eq!(connect::check_new(&fake, &e, &dav_at("https://nc.fake"), &wrong).await.err(), Some(CloudError::AuthRequired));
    // A saved destination is not rediscovered: its address stays as saved.
    let fake = FakeCloud::new();
    let r = connect::check(&fake, &e, &dav_at("https://nc.fake"), &nc_password()).await;
    assert!(matches!(&r, Err(CloudError::InvalidDestination(m)) if m.contains("the path /login on https://nc.fake")), "{r:?}");
    assert!(fake.with_ext(|x| !x.log.iter().any(|(_, url, _)| url.ends_with("/status.php"))), "no discovery for a saved destination");
    // A server that is not a Nextcloud: its own refusal stands.
    let fake = FakeCloud::new();
    fake.with_ext(|x| {
        x.redirects.insert("dav.fake/dav/".into(), (302, "/elsewhere/".into()));
        x.redirects.insert("dav.fake/elsewhere/".into(), (302, "/dav/".into()));
    });
    let r = connect::check_new(&fake, &e, &target("webdav"), &fake.webdav_creds()).await;
    assert!(matches!(&r, Err(CloudError::InvalidDestination(_))), "a redirect loop ends: {r:?}");
    assert!(fake.with_ext(|x| x.log.len()) < 20, "bounded");
}

#[test]
fn a_report_never_shows_credentials() {
    let r = connect::Report { account: Some("ana".into()), server: None, access: Access::Exists, quota: None, renewed: Some(Credentials::WebDav { username: "ana".into(), password: "SECRET".into(), user_id: None, issued: true }) };
    assert!(!format!("{r:?}").contains("SECRET"));
}

// Audit run 3 (lead slint-shellops-open_url-raw-server-login-url). Written to fail on 88384489 and pass once fixed.
/// The sign-in page a Nextcloud server names is handed to Windows' shell to
/// open. A page whose text could break out of the browser's command line
/// (a quote, a space, a control character) or has no host is never handed
/// on; an ordinary page, query and all, is.
#[tokio::test]
async fn a_nextcloud_sign_in_page_that_could_break_a_command_line_is_never_handed_on() {
    let safe = |u: &str| {
        let rest = u.strip_prefix("https://").unwrap_or("");
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        !host.is_empty() && u.chars().all(|c| c.is_ascii_graphic() && !"\"<>\\^`{|}".contains(c))
    };
    for page in [
        "https://nc.fake/login/v2/flow/abc\" --new-window file:///C:/x",
        "https://nc.fake/login/v2/flow/abc --evil",
        "https://nc.fake/login/v2/flow/abc\t-x",
        "https://nc.fake/login/v2/flow/abc\r\n-x",
        "https://nc.fake/login/v2/flow/abc\u{0}-x",
        "https://nc.fake/login/v2/flow/abc\u{202E}x",
        "https:///login/v2/flow/abc",
    ] {
        let fake = FakeCloud::new();
        fake.with_ext(|e| e.nc_login_page = Some(page.into()));
        if let Ok(flow) = webdav::login_start(&fake, "https://nc.fake").await {
            assert!(safe(&flow.login), "handed on as the sign-in page: {:?}", flow.login);
        }
    }
    let fake = FakeCloud::new();
    fake.with_ext(|e| e.nc_login_page = Some("https://nc.fake/index.php/login/v2/flow/abc?user=a%20b".into()));
    assert_eq!(webdav::login_start(&fake, "https://nc.fake").await.unwrap().login, "https://nc.fake/index.php/login/v2/flow/abc?user=a%20b");
}
