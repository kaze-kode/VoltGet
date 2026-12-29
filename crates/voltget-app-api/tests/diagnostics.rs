// SPDX-License-Identifier: AGPL-3.0-only
//! ENG-093: the diagnostics bundle a user saves with a problem report holds
//! no secret-named field, no signed query parameter, no login and no
//! account name, from a Core set up the way a real one is.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use voltget_app_api::cloud::{CloudApps, CloudDestinationInput, CloudSecretInput};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, InterfaceSource, VoltGetCore};
use voltget_cloud::testing::{self, FakeCloud};
use voltget_cloud::{Conflict, Target};

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn start(dir: &Path, fake: &Arc<FakeCloud>) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![]);
    cfg.schedule_ticks = false;
    cfg.cloud_apps = CloudApps::default();
    cfg.cloud_transport = Some(fake.clone());
    cfg.cloud_endpoints = Some(testing::endpoints());
    VoltGetCore::start(cfg).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bundle_holds_no_secret_signed_query_login_or_account() {
    let dir = Dir(std::env::temp_dir().join(format!("voltget-diagnostics-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let fake = Arc::new(FakeCloud::new());
    let core = start(&dir.0, &fake).await;

    // A signed link with a login written into it, added but not started.
    let mut req = CreateDownloadRequest::new("https://user:LOGINSECRET@cdn.example/v/file.mp4?X-Amz-Signature=SIGSECRET&X-Amz-Credential=CREDSECRET&token=TOKSECRET&id=7", "");
    req.start_immediately = false;
    req.referer = Some("https://site.example/watch?session=REFSECRET".into());
    core.create_download(req).await.unwrap();
    // Destinations whose secrets are sealed, with account names.
    let input = |label: &str, target| CloudDestinationInput { label: label.into(), target, conflict: Conflict::KeepBoth };
    core.add_cloud_destination(
        None,
        input("Bucket", Target::S3 { endpoint: "https://s3.fake.amazonaws.com".into(), region: "us-east-1".into(), bucket: "voltget-test".into(), prefix: String::new(), path_style: true }),
        CloudSecretInput::S3Keys { access_key_id: testing::ACCESS_KEY.into(), secret_access_key: testing::SECRET_KEY.into(), session_token: None },
    )
    .await
    .unwrap();
    core.add_cloud_destination(None, input("Chat", Target::Telegram { chat_id: "-1001234567890".into(), api_base: None }), CloudSecretInput::BotToken { token: testing::BOT_TOKEN.into() }).await.unwrap();

    // A log as the shell writes it, with what a careless line could hold.
    let logs = dir.0.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(
        logs.join("voltget-20261016.log"),
        "{\"level\":\"INFO\",\"message\":\"probe https://cdn.example/v/file.mp4?token=LOGTOKSECRET\",\"cookie\":\"sid=LOGCOOKIESECRET\"}\nnot json: Authorization: Bearer ya29.LOGBEARERSECRET\n",
    )
    .unwrap();

    let bundle = core.diagnostics_bundle(Some(&logs)).await;
    let text = serde_json::to_string(&bundle).unwrap();
    for secret in [
        "LOGINSECRET",
        "SIGSECRET",
        "CREDSECRET",
        "TOKSECRET",
        "REFSECRET",
        "LOGTOKSECRET",
        "LOGCOOKIESECRET",
        "LOGBEARERSECRET",
        testing::SECRET_KEY,
        testing::BOT_TOKEN,
        "X-Amz-Signature",
        "user:",
    ] {
        assert!(!text.contains(secret), "{secret} is in the bundle");
    }
    // It is still useful: which hosts, how many downloads, which scanner,
    // the log's lines.
    assert_eq!(bundle["kind"], "voltget-diagnostics");
    assert!(text.contains("cdn.example"));
    assert_eq!(bundle["downloads"].as_array().unwrap().len(), 1);
    assert_eq!(bundle["log"].as_array().unwrap().len(), 2);
    assert!(bundle["settings"]["cloud"]["destinations"].as_array().unwrap().iter().all(|d| d["account"] == "<person>" || d.get("account").is_none()));
    core.shutdown().await.unwrap();
}

/// A-10: the user's own folder is taken out, as the text beside the button
/// says. Its name is the user's name, on Linux (`/home/name`) as on Windows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bundle_does_not_hold_the_users_own_folder() {
    let (var, mark) = if cfg!(windows) { ("USERPROFILE", "%USERPROFILE%") } else { ("HOME", "$HOME") };
    let home = std::env::var(var).unwrap_or_else(|_| panic!("{var} is set where the tests run"));
    let home = home.trim_end_matches(['/', '\\']);
    assert!(home.len() > 3, "{var} names a folder: {home:?}");
    let dir = Dir(std::env::temp_dir().join(format!("voltget-diagnostics-home-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(dir.0.join("downloads")).unwrap();
    let core = start(&dir.0, &Arc::new(FakeCloud::new())).await;

    let film = Path::new(home).join("Downloads").join("film.mkv");
    let logs = dir.0.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let line = serde_json::json!({ "level": "INFO", "message": format!("saved {}", film.display()), "path": film });
    std::fs::write(logs.join("voltget-20261016.log"), format!("{line}\nnot json: {}\n", film.display())).unwrap();

    let bundle = core.diagnostics_bundle(Some(&logs)).await;
    let shown = Path::new(mark).join("Downloads").join("film.mkv").display().to_string();
    assert_eq!(bundle["log"][0]["path"], shown);
    assert_eq!(bundle["log"][0]["message"], format!("saved {shown}"));
    assert_eq!(bundle["log"][1], format!("not json: {shown}"));
    core.shutdown().await.unwrap();
}
