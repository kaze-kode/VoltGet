// SPDX-License-Identifier: AGPL-3.0-only
//! The application updater, in the shell: where releases come from, when to
//! check, telling the windows, and installing.
//!
//! The logic — sources, the manifest, signatures, staging, the state
//! machine — is `voltget-update`'s, hosted by the Core. The shell decides:
//!
//! * **Configuration.** The release source and the public key are build
//!   inputs (`updater.json`, or `VOLTGET_UPDATER_*` at build time); a build
//!   without both says updates are not set up. A development build may
//!   instead take a local QA server from `VOLTGET_DEV_UPDATE_*`; a release
//!   build contains none of that.
//! * **When.** Nothing polls. One timer sleeps until the next automatic
//!   check is due (the service knows: a day after the last good one, six
//!   hours after a failed one), first letting start-up finish, and is woken
//!   early only when the setting changes.
//! * **Installing.** The staged package is verified once more and held;
//!   VoltGet stops exactly as it does on Exit — downloads paused with their
//!   progress saved, extractions and scans recorded as interrupted, the
//!   clipboard listener unregistered — then starts the installer with the
//!   NSIS update arguments and exits. The installer replaces the app and
//!   starts it again; Autostart and the protocol registrations are repaired
//!   at that launch, as at every launch, and point at the same install
//!   folder. If the installer cannot be started, VoltGet starts itself again
//!   with the update still Ready.
//! * **Busy.** Installing while something runs is the user's choice: now
//!   (everything is paused safely and resumes after the update) or when it
//!   finishes (VoltGet waits until nothing has been running for a few
//!   seconds). A clean shutdown brings running downloads back paused, so the
//!   downloads that were transferring are written down first
//!   (`resume-after-update.json`) and resumed at the next start — the new
//!   version, or this one again if the installer did not take.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

use voltget_app_api::update::{
    AssetPolicy, GitHubReleases, ManifestSource, UpdateService, UpdateSource, UpdateStatus,
};
use voltget_app_api::{ActiveWork, UpdaterConfig};

use crate::bridge::BridgeError;
use crate::AppCore;

/// Every status change, to every window.
pub const EV_UPDATE: &str = "voltget://update";

/// Start-up is left alone this long before the first automatic check.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(60);
/// A recovered staged package is verified this long after start-up.
const RESTORE_AFTER: Duration = Duration::from_secs(5);
/// When an automatic check was due but the updater was busy.
const BUSY_RETRY: Duration = Duration::from_secs(60 * 60);
/// Downloads to resume after an update, written just before installing.
const RESUME_FILE: &str = "resume-after-update.json";
/// A list older than this is from some other occasion and is not acted on.
const RESUME_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// Where the resume list lives: the Core's state folder.
struct ResumeList(PathBuf);

/// Nothing may have run for this long before "when finished" installs.
const IDLE_FOR: Duration = Duration::from_secs(3);

#[derive(Deserialize, Default)]
struct Built {
    #[serde(default)]
    github: String,
    #[serde(default)]
    manifest: String,
    #[serde(default)]
    pubkey: String,
}

/// The release source and key this build was made with.
fn built() -> Built {
    let mut b: Built = serde_json::from_str(include_str!("../updater.json")).unwrap_or_default();
    if let Some(v) = option_env!("VOLTGET_UPDATER_GITHUB") {
        b.github = v.to_string();
    }
    if let Some(v) = option_env!("VOLTGET_UPDATER_MANIFEST") {
        b.manifest = v.to_string();
    }
    if let Some(v) = option_env!("VOLTGET_UPDATER_PUBKEY") {
        b.pubkey = v.to_string();
    }
    b
}

/// A manifest address becomes a source whose packages must live beside it.
fn manifest_source(url: &str) -> Option<ManifestSource> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_string();
    let dir = parsed.path().rsplit_once('/').map(|(d, _)| format!("{d}/")).unwrap_or_else(|| "/".into());
    ManifestSource::new(url, AssetPolicy::https([host], dir)).ok()
}

fn source_of(b: &Built) -> Option<Arc<dyn UpdateSource>> {
    let manifest = b.manifest.trim();
    if !manifest.is_empty() {
        return manifest_source(manifest).map(|s| Arc::new(s) as Arc<dyn UpdateSource>);
    }
    let github = b.github.trim();
    if !github.is_empty() {
        return GitHubReleases::parse(github).ok().map(|s| Arc::new(s) as Arc<dyn UpdateSource>);
    }
    None
}

/// The updater configuration for this run.
pub fn config(current_version: &str) -> UpdaterConfig {
    let b = built();
    let mut cfg = UpdaterConfig::new(current_version);
    cfg.source = source_of(&b);
    cfg.public_key = Some(b.pubkey.trim().to_string()).filter(|k| !k.is_empty());
    #[cfg(debug_assertions)]
    dev_seam(&mut cfg);
    cfg
}

/// Development only: a local QA update server (`qa_update_server`), with
/// its TEST key, and a pretend current version. Plain HTTP is accepted from
/// here and nowhere else. A release build does not contain this function.
#[cfg(debug_assertions)]
fn dev_seam(cfg: &mut UpdaterConfig) {
    if let Ok(url) = std::env::var("VOLTGET_DEV_UPDATE_MANIFEST") {
        match ManifestSource::insecure_for_testing(&url) {
            Ok(s) => cfg.source = Some(Arc::new(s)),
            Err(e) => tracing::warn!(error = %e, "VOLTGET_DEV_UPDATE_MANIFEST ignored"),
        }
    }
    if let Ok(key) = std::env::var("VOLTGET_DEV_UPDATE_PUBKEY") {
        cfg.public_key = Some(key);
    }
    if let Ok(v) = std::env::var("VOLTGET_DEV_UPDATE_VERSION") {
        cfg.current_version = v;
    }
    cfg.tune = Some(|c| {
        if let Some(s) = std::env::var("VOLTGET_DEV_UPDATE_INTERVAL").ok().and_then(|v| v.parse().ok()) {
            c.check_interval = Duration::from_secs(s);
            c.retry_after_failure = Duration::from_secs(s);
        }
    });
}

fn first_check_after() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(s) = std::env::var("VOLTGET_DEV_UPDATE_FIRST_CHECK").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_secs(s);
    }
    FIRST_CHECK_AFTER
}

fn service<R: Runtime>(app: &AppHandle<R>) -> Result<Arc<UpdateService>, BridgeError> {
    app.try_state::<AppCore>()
        .and_then(|c| c.0.updater())
        .ok_or_else(|| BridgeError { kind: "update", message: "this build has no updater".into() })
}

/// Write the downloads to resume after the update. Atomic: a crash while
/// writing leaves the old list or none, never half of one.
fn write_resume_list(path: &Path, ids: &[u64]) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(ids).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, path)
}

/// Read and remove the resume list. Empty when there is none, it is stale,
/// or it is not a list of ids.
fn take_resume_list(path: &Path, max_age: Duration) -> Vec<u64> {
    let fresh = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age <= max_age);
    let ids = if fresh && std::fs::metadata(path).is_ok_and(|m| m.len() <= 64 * 1024) {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<Vec<u64>>(&b).ok()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let _ = std::fs::remove_file(path);
    ids
}

/// Forward status to the windows, recover the last run, and schedule the
/// automatic checks. Called once from setup, with the Core's state folder.
pub fn start<R: Runtime>(app: &AppHandle<R>, state_dir: &Path) {
    let list = state_dir.join(RESUME_FILE);
    // Downloads an update paused on its way out carry on, whatever became
    // of the update itself.
    let ids = take_resume_list(&list, RESUME_MAX_AGE);
    if !ids.is_empty() {
        if let Some(core) = app.try_state::<AppCore>().map(|c| c.0.clone()) {
            tauri::async_runtime::spawn(async move {
                for id in ids {
                    if let Err(e) = core.resume(voltget_app_api::DownloadId(id)).await {
                        tracing::info!(id, error = %e, "a download paused for the update was not resumed");
                    }
                }
            });
        }
    }
    app.manage(ResumeList(list));

    let Ok(svc) = service(app) else { return };

    let mut rx = svc.subscribe();
    let to = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            let status = rx.borrow_and_update().clone();
            let _ = to.emit(EV_UPDATE, &status);
            if rx.changed().await.is_err() {
                return;
            }
        }
    });

    let timer = svc.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(RESTORE_AFTER).await;
        timer.restore().await;
        timer.run_schedule(first_check_after().saturating_sub(RESTORE_AFTER), BUSY_RETRY).await;
    });
}

#[tauri::command]
pub async fn update_status<R: Runtime>(app: AppHandle<R>) -> Result<UpdateStatus, BridgeError> {
    Ok(service(&app)?.status())
}

/// The user's check: its result is shown, whatever it is.
#[tauri::command]
pub async fn update_check<R: Runtime>(app: AppHandle<R>) -> Result<UpdateStatus, BridgeError> {
    Ok(service(&app)?.check(true).await)
}

#[tauri::command]
pub async fn update_download<R: Runtime>(app: AppHandle<R>) -> Result<UpdateStatus, BridgeError> {
    Ok(service(&app)?.download())
}

#[tauri::command]
pub async fn update_cancel<R: Runtime>(app: AppHandle<R>) -> Result<UpdateStatus, BridgeError> {
    Ok(service(&app)?.cancel_download())
}

#[tauri::command]
pub async fn update_later<R: Runtime>(app: AppHandle<R>) -> Result<UpdateStatus, BridgeError> {
    Ok(service(&app)?.later())
}

#[tauri::command]
pub async fn update_set_auto_check<R: Runtime>(app: AppHandle<R>, enabled: bool) -> Result<UpdateStatus, BridgeError> {
    let svc = service(&app)?;
    svc.set_auto_check(enabled);
    Ok(svc.status())
}

#[tauri::command]
pub async fn update_active_work(core: State<'_, AppCore>) -> Result<ActiveWork, BridgeError> {
    Ok(core.0.active_work().await)
}

/// How the user chose to install.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallWhen {
    /// Now: whatever runs is paused safely first.
    Now,
    /// Once nothing has been running for a few seconds.
    WhenIdle,
}

#[tauri::command]
pub async fn update_install<R: Runtime>(app: AppHandle<R>, when: InstallWhen) -> Result<UpdateStatus, BridgeError> {
    let svc = service(&app)?;
    match when {
        InstallWhen::Now => {
            install_now(&app).await?;
            Ok(svc.status())
        }
        InstallWhen::WhenIdle => {
            let status = svc.set_waiting_for_idle(true);
            if status.waiting_for_idle {
                let app = app.clone();
                tauri::async_runtime::spawn(async move { install_when_idle(app).await });
            }
            Ok(status)
        }
    }
}

/// Wait for nothing to be running, then install — unless the user said
/// Later in the meantime.
async fn install_when_idle<R: Runtime>(app: AppHandle<R>) {
    let (Ok(svc), Some(core)) = (service(&app), app.try_state::<AppCore>().map(|c| c.0.clone())) else { return };
    let mut events = core.subscribe_events();
    let mut status = svc.subscribe();
    loop {
        if !svc.status().waiting_for_idle {
            return;
        }
        if core.active_work().await.is_idle() {
            // A queue may start its next download a moment after one ends.
            tokio::time::sleep(IDLE_FOR).await;
            if svc.status().waiting_for_idle && core.active_work().await.is_idle() {
                if let Err(e) = install_now(&app).await {
                    tracing::warn!(error = %e.message, "the update could not be installed");
                }
                return;
            }
        }
        tokio::select! {
            r = events.recv() => {
                if matches!(r, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                    return;
                }
            }
            r = status.changed() => {
                if r.is_err() {
                    return;
                }
            }
        }
    }
}

/// Verify, stop VoltGet cleanly, start the installer, exit.
async fn install_now<R: Runtime>(app: &AppHandle<R>) -> Result<(), BridgeError> {
    let svc = service(app)?;
    // Verified again and held open: this is the file the installer runs.
    let verifier = svc.clone();
    let package = tauri::async_runtime::spawn_blocking(move || verifier.prepare_install())
        .await
        .map_err(|e| BridgeError { kind: "update_verify", message: e.to_string() })?
        .map_err(|e| BridgeError { kind: "update_verify", message: format!("{:?}", e.code) })?;
    tracing::info!(version = %package.version, "installing the update");

    // What is transferring now carries on after the update.
    if let (Some(core), Some(list)) = (app.try_state::<AppCore>(), app.try_state::<ResumeList>()) {
        let running: Vec<u64> = core.0.list_downloads().await.into_iter().filter(|d| d.state.is_active()).map(|d| d.id.0).collect();
        if !running.is_empty() {
            if let Err(e) = write_resume_list(&list.0, &running) {
                tracing::warn!(error = %e, "could not note the downloads to resume after the update");
            }
        }
    }

    // Exactly what Exit does, in the same order.
    crate::tray::mark_exiting(app);
    if let Some(state) = app.try_state::<crate::window_state::WindowState>() {
        state.save_last();
    }
    crate::clipboard::shutdown(app);
    crate::shutdown_core(app).await;

    match voltget_app_api::update::launch::start_installer(&package) {
        Ok(()) => {
            drop(package);
            app.exit(0);
            Ok(())
        }
        Err(e) => {
            // The Core is already stopped with everything saved. Start
            // VoltGet again: it comes back with the update still Ready.
            svc.install_failed(&e.to_string());
            drop(package);
            app.restart();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_repository_builds_with_no_update_source_and_no_key() {
        // Filled in by the release owner (docs/UPDATER.md). Until then the
        // updater must say it is not set up rather than check anything.
        let b: Built = serde_json::from_str(include_str!("../updater.json")).unwrap();
        assert!(b.github.is_empty() && b.manifest.is_empty() && b.pubkey.is_empty());
        let text = include_str!("../updater.json").to_ascii_lowercase();
        assert!(!text.contains("secret key") && !text.contains("private key:"), "a private key in updater.json");
    }

    #[test]
    fn a_github_or_site_source_is_built_from_the_configuration() {
        let gh = Built { github: "voltget/voltget".into(), ..Default::default() };
        assert_eq!(source_of(&gh).unwrap().kind(), "github");
        let site = Built { manifest: "https://updates.voltget.com/stable/latest.json".into(), ..gh };
        let s = source_of(&site).unwrap();
        assert_eq!(s.kind(), "manifest");
        assert!(s.asset_policy().check("https://updates.voltget.com/stable/VoltGet_2.0.0_x64-setup.exe").is_ok());
        assert!(s.asset_policy().check("https://updates.voltget.com/other/VoltGet_2.0.0_x64-setup.exe").is_err());
        // A plain-HTTP site is not a source.
        assert!(source_of(&Built { manifest: "http://updates.voltget.com/latest.json".into(), ..Default::default() }).is_none());
        assert!(source_of(&Built { github: "not a repo".into(), ..Default::default() }).is_none());
        assert!(source_of(&Built::default()).is_none());
    }

    #[test]
    fn the_app_is_the_release_version_everywhere() {
        // scripts/version.js keeps these in step; this fails the build if
        // someone edits one by hand.
        let app = env!("CARGO_PKG_VERSION");
        assert!(voltget_app_api::update::AppVersion::parse(app).is_ok(), "{app} is not MAJOR.MINOR.PATCH");
        let workspace = include_str!("../../../../Cargo.toml");
        let at = workspace.find("[workspace.package]").unwrap();
        let line = workspace[at..].lines().find(|l| l.starts_with("version")).unwrap();
        assert_eq!(line, format!("version = \"{app}\""), "root Cargo.toml");
        let pkg: serde_json::Value = serde_json::from_str(include_str!("../../package.json")).unwrap();
        assert_eq!(pkg["version"], app, "package.json");
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert!(conf.get("version").is_none(), "tauri.conf.json must take the app crate's version");
        // The extension shipped with this release carries its version.
        let ext: serde_json::Value = serde_json::from_str(include_str!("../../../../extensions/browser/manifest.json")).unwrap();
        assert_eq!(ext["version"], app, "extensions/browser/manifest.json");
    }

    #[test]
    fn the_resume_list_is_read_once_and_only_while_fresh() {
        let dir = std::env::temp_dir().join(format!("voltget-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(RESUME_FILE);
        assert!(take_resume_list(&path, RESUME_MAX_AGE).is_empty(), "no list");
        write_resume_list(&path, &[3, 7]).unwrap();
        assert_eq!(take_resume_list(&path, RESUME_MAX_AGE), vec![3, 7]);
        assert!(!path.exists(), "taken, not left for another start");
        write_resume_list(&path, &[9]).unwrap();
        assert!(take_resume_list(&path, Duration::ZERO).is_empty() || !path.exists());
        assert!(!path.exists(), "a stale list is removed too");
        std::fs::write(&path, b"not json").unwrap();
        assert!(take_resume_list(&path, RESUME_MAX_AGE).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_install_choice_is_one_of_two_words() {
        assert_eq!(serde_json::from_str::<InstallWhen>("\"now\"").unwrap(), InstallWhen::Now);
        assert_eq!(serde_json::from_str::<InstallWhen>("\"when_idle\"").unwrap(), InstallWhen::WhenIdle);
        assert!(serde_json::from_str::<InstallWhen>("\"later\"").is_err());
    }
}
