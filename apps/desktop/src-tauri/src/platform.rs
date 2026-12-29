// SPDX-License-Identifier: AGPL-3.0-only
//! The download intelligence platform's commands (A+B Stage B): rules,
//! tags and filters, search, duplicates, the journal, analytics, advice,
//! sources, providers, the Security Center, the local API, and moving
//! state in and out (export, import, backup, restore).
//!
//! Files cross only through system dialogs, as in `native`: the renderer
//! can ask for a dialog, never name a path. A file picked for an import or a
//! restore is remembered here, and the follow-up call acts on that file and
//! no other.

use std::sync::{Arc, Mutex};

use serde::Serialize;
use serde_json::Value;
use tauri::{Runtime, State, WebviewWindow};
use voltget_app_api::organize::{GroupBy, SearchQuery, TagInfo};
use voltget_app_api::rules::RuleInput;
use voltget_app_api::{CreateDownloadRequest, DownloadId, VoltGetCore};

use crate::bridge::BridgeError;
use crate::AppCore;

type Res<T> = Result<T, BridgeError>;

fn err(kind: &'static str, message: impl Into<String>) -> BridgeError {
    BridgeError { kind, message: message.into() }
}

fn core(state: &State<'_, AppCore>) -> Arc<VoltGetCore> {
    state.0.clone()
}

/// The largest export or backup read back in.
const MAX_DOCUMENT: u64 = 256 * 1024 * 1024;

/// Files the user picked, waiting for the follow-up call. The bytes that
/// were shown are the bytes applied: the file is not read a second time, so
/// it cannot be swapped between the preview and the import or restore.
#[derive(Default)]
pub struct Picked {
    import: Mutex<Option<Vec<u8>>>,
    restore: Mutex<Option<Vec<u8>>>,
}

// ── rules ──────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn rules(state: State<'_, AppCore>) -> Res<Vec<voltget_app_api::rules::Rule>> {
    Ok(core(&state).rules().await)
}

#[tauri::command]
pub async fn add_rule(state: State<'_, AppCore>, rule: RuleInput) -> Res<u32> {
    Ok(core(&state).add_rule(rule).await?)
}

#[tauri::command]
pub async fn update_rule(state: State<'_, AppCore>, id: u32, rule: RuleInput) -> Res<()> {
    Ok(core(&state).update_rule(id, rule).await?)
}

#[tauri::command]
pub async fn remove_rule(state: State<'_, AppCore>, id: u32) -> Res<()> {
    Ok(core(&state).remove_rule(id).await?)
}

/// The rule tester: what the rules would do. Nothing is created.
#[tauri::command]
pub async fn test_rules(state: State<'_, AppCore>, sample: CreateDownloadRequest) -> Res<voltget_app_api::rules::RuleOutcome> {
    Ok(core(&state).test_rules(sample).await)
}

// ── organisation ───────────────────────────────────────────────────────────

#[tauri::command]
pub async fn set_tags(state: State<'_, AppCore>, ids: Vec<u64>, add: Vec<String>, remove: Vec<String>) -> Res<()> {
    let ids: Vec<DownloadId> = ids.into_iter().map(DownloadId).collect();
    Ok(core(&state).set_tags(&ids, add, remove).await?)
}

#[tauri::command]
pub async fn organization(state: State<'_, AppCore>) -> Res<voltget_app_api::organize::Organization> {
    Ok(core(&state).organization().await)
}

#[tauri::command]
pub async fn set_tag_info(state: State<'_, AppCore>, info: TagInfo) -> Res<()> {
    Ok(core(&state).set_tag_info(info).await?)
}

#[tauri::command]
pub async fn remove_tag_info(state: State<'_, AppCore>, name: String) -> Res<()> {
    Ok(core(&state).remove_tag_info(&name).await?)
}

#[tauri::command]
pub async fn save_filter(state: State<'_, AppCore>, id: Option<u32>, name: String, query: SearchQuery, group_by: Option<GroupBy>) -> Res<u32> {
    Ok(core(&state).save_filter(id, &name, query, group_by).await?)
}

#[tauri::command]
pub async fn remove_filter(state: State<'_, AppCore>, id: u32) -> Res<()> {
    Ok(core(&state).remove_filter(id).await?)
}

#[tauri::command]
pub async fn search_downloads(state: State<'_, AppCore>, query: SearchQuery, group_by: Option<GroupBy>) -> Res<voltget_app_api::SearchResult> {
    Ok(core(&state).search(query, group_by).await?)
}

#[tauri::command]
pub async fn duplicates_of(state: State<'_, AppCore>, url: String, file_name: Option<String>, size: Option<u64>) -> Res<Vec<voltget_app_api::organize::DuplicateMatch>> {
    Ok(core(&state).duplicates_of(&url, file_name.as_deref(), size, None).await)
}

// ── journal, analytics, advice, security ───────────────────────────────────

#[tauri::command]
pub async fn journal(state: State<'_, AppCore>, query: voltget_app_api::journal::JournalQuery) -> Res<Vec<voltget_app_api::journal::JournalEvent>> {
    Ok(core(&state).journal(query).await)
}

#[tauri::command]
pub async fn journal_stats(state: State<'_, AppCore>) -> Res<voltget_app_api::journal::JournalStats> {
    Ok(core(&state).journal_stats().await)
}

#[tauri::command]
pub async fn set_journal_retention(state: State<'_, AppCore>, retention: voltget_app_api::journal::Retention) -> Res<()> {
    Ok(core(&state).set_journal_retention(retention).await?)
}

#[tauri::command]
pub async fn analytics(state: State<'_, AppCore>, days: u32) -> Res<voltget_app_api::analytics::Summary> {
    Ok(core(&state).analytics(days).await)
}

#[tauri::command]
pub async fn download_advice(state: State<'_, AppCore>, id: u64) -> Res<voltget_app_api::advice::Advice> {
    Ok(core(&state).advice(DownloadId(id)).await?)
}

#[tauri::command]
pub async fn security_overview(state: State<'_, AppCore>) -> Res<voltget_app_api::security::SecurityOverview> {
    Ok(core(&state).security_overview().await)
}

// ── sources ────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn add_source(state: State<'_, AppCore>, id: u64, url: String) -> Res<u32> {
    Ok(core(&state).add_source(DownloadId(id), &url).await?)
}

#[tauri::command]
pub async fn remove_source(state: State<'_, AppCore>, id: u64, source: u32) -> Res<()> {
    Ok(core(&state).remove_source(DownloadId(id), source).await?)
}

#[tauri::command]
pub async fn check_sources(state: State<'_, AppCore>, id: u64) -> Res<voltget_app_api::sources::Sources> {
    Ok(core(&state).check_sources(DownloadId(id)).await?)
}

#[tauri::command]
pub async fn use_source(state: State<'_, AppCore>, id: u64, source: u32, restart: bool) -> Res<()> {
    Ok(core(&state).use_source(DownloadId(id), source, restart).await?)
}

// ── providers and the local API ────────────────────────────────────────────

#[tauri::command]
pub async fn providers(state: State<'_, AppCore>) -> Res<Vec<voltget_app_api::providers::ProviderDescriptor>> {
    Ok(core(&state).providers().await)
}

#[tauri::command]
pub async fn set_provider_enabled(state: State<'_, AppCore>, id: String, enabled: bool) -> Res<()> {
    Ok(core(&state).set_provider_enabled(&id, enabled).await?)
}

/// Where installed providers live, opened in Explorer. Created if absent.
#[tauri::command]
pub async fn open_providers_folder(state: State<'_, AppCore>) -> Res<()> {
    let dir = core(&state).providers_folder();
    std::fs::create_dir_all(&dir).map_err(|e| err("io", e.to_string()))?;
    tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(|e| err("open", e.to_string()))
}

#[derive(Serialize)]
pub struct LocalApiStatus {
    enabled: bool,
    listening: bool,
    pipe: String,
}

#[tauri::command]
pub async fn local_api_status(state: State<'_, AppCore>) -> Res<LocalApiStatus> {
    let c = core(&state);
    Ok(LocalApiStatus {
        enabled: !c.settings().await.local_api_disabled,
        listening: c.local_api_listening(),
        pipe: voltget_local_api_pipe(),
    })
}

fn voltget_local_api_pipe() -> String {
    voltget_browser::pipe::pipe_name_for("api").unwrap_or_default()
}

#[tauri::command]
pub async fn set_local_api_enabled(state: State<'_, AppCore>, enabled: bool) -> Res<()> {
    Ok(core(&state).set_local_api_enabled(enabled).await?)
}

// ── export, import, backup, restore ────────────────────────────────────────

fn read_bounded(path: &std::path::Path) -> Res<Vec<u8>> {
    let len = std::fs::metadata(path).map_err(|e| err("io", e.to_string()))?.len();
    if len > MAX_DOCUMENT {
        return Err(err("too_large", "the file is larger than 256 MB"));
    }
    std::fs::read(path).map_err(|e| err("io", e.to_string()))
}

/// Save an export where the user chooses. `false` when they cancelled.
#[tauri::command]
pub async fn export_downloads<R: Runtime>(window: WebviewWindow<R>, state: State<'_, AppCore>) -> Res<bool> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_file_name("voltget-export.json")
        .add_filter("VoltGet export", &["json"])
        .save_file()
        .await
    else {
        return Ok(false);
    };
    let doc = core(&state).export().await;
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| err("io", e.to_string()))?;
    std::fs::write(file.path(), bytes).map_err(|e| err("io", e.to_string()))?;
    Ok(true)
}

/// Save a diagnostics bundle where the user chooses (ENG-093): settings,
/// downloads and the end of the log, with every secret, login, URL path and
/// query, account name and the user folder taken out
/// (`voltget_app_api::diagnostics`). VoltGet sends it nowhere. `false` when
/// they cancelled.
#[tauri::command]
pub async fn export_diagnostics<R: Runtime>(window: WebviewWindow<R>, state: State<'_, AppCore>) -> Res<bool> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_file_name("voltget-diagnostics.json")
        .add_filter("VoltGet diagnostics", &["json"])
        .save_file()
        .await
    else {
        return Ok(false);
    };
    let log_dir = crate::log_dir();
    let doc = core(&state).diagnostics_bundle(log_dir.as_deref()).await;
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| err("io", e.to_string()))?;
    std::fs::write(file.path(), bytes).map_err(|e| err("io", e.to_string()))?;
    Ok(true)
}

/// Pick an export and say what importing it would add. Nothing is added.
#[tauri::command]
pub async fn pick_import<R: Runtime>(window: WebviewWindow<R>, state: State<'_, AppCore>, picked: State<'_, Picked>) -> Res<Option<voltget_app_api::portable::ImportPlan>> {
    let Some(file) = rfd::AsyncFileDialog::new().set_parent(&window).add_filter("VoltGet export", &["json"]).pick_file().await else {
        return Ok(None);
    };
    let bytes = read_bounded(file.path())?;
    let plan = core(&state).plan_import(&bytes).await?;
    *picked.import.lock().unwrap() = Some(bytes);
    Ok(Some(plan))
}

/// Pick an IDM download list (`.ef2`, IDM's Tasks › Export) and say what
/// importing it would add (ENG-076). Nothing is added.
#[tauri::command]
pub async fn pick_import_idm<R: Runtime>(window: WebviewWindow<R>, state: State<'_, AppCore>, picked: State<'_, Picked>) -> Res<Option<voltget_app_api::ef2::Ef2Plan>> {
    let Some(file) = rfd::AsyncFileDialog::new().set_parent(&window).add_filter("IDM download list", &["ef2"]).pick_file().await else {
        return Ok(None);
    };
    let bytes = read_bounded(file.path())?;
    let plan = core(&state).plan_import_idm(&bytes).await?;
    *picked.import.lock().unwrap() = Some(bytes);
    Ok(Some(plan))
}

/// Import the list picked by `pick_import_idm`; its saved logins and
/// cookies only when `with_credentials`.
#[tauri::command]
pub async fn import_idm_picked(state: State<'_, AppCore>, picked: State<'_, Picked>, with_credentials: bool) -> Res<voltget_app_api::ImportReport> {
    let bytes = picked.import.lock().unwrap().take().ok_or_else(|| err("invalid_request", "no list was picked"))?;
    Ok(core(&state).import_idm(&bytes, with_credentials).await?)
}

/// Import the export picked by `pick_import`.
#[tauri::command]
pub async fn import_picked(state: State<'_, AppCore>, picked: State<'_, Picked>) -> Res<voltget_app_api::ImportReport> {
    let bytes = picked.import.lock().unwrap().take().ok_or_else(|| err("invalid_request", "no export was picked"))?;
    Ok(core(&state).import(&bytes).await?)
}

/// Save a backup where the user chooses. The UI settings go in it too.
#[tauri::command]
pub async fn create_backup<R: Runtime>(
    window: WebviewWindow<R>,
    state: State<'_, AppCore>,
    prefs: State<'_, crate::prefs::AppPrefs>,
    include_credentials: bool,
) -> Res<bool> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_file_name("voltget-backup.json")
        .add_filter("VoltGet backup", &["json"])
        .save_file()
        .await
    else {
        return Ok(false);
    };
    let ui = Value::Object(prefs.0.get());
    let bytes = core(&state).backup(include_credentials, ui).await?;
    std::fs::write(file.path(), bytes).map_err(|e| err("io", e.to_string()))?;
    Ok(true)
}

/// Pick a backup and say what restoring it would change. Nothing changes.
#[tauri::command]
pub async fn pick_restore<R: Runtime>(window: WebviewWindow<R>, state: State<'_, AppCore>, picked: State<'_, Picked>) -> Res<Option<voltget_app_api::portable::RestorePlan>> {
    let Some(file) = rfd::AsyncFileDialog::new().set_parent(&window).add_filter("VoltGet backup", &["json"]).pick_file().await else {
        return Ok(None);
    };
    let bytes = read_bounded(file.path())?;
    let plan = core(&state).plan_restore(&bytes).await?;
    *picked.restore.lock().unwrap() = Some(bytes);
    Ok(Some(plan))
}

/// Stage the backup picked by `pick_restore`: it replaces the current
/// state when VoltGet next starts, after that state is copied aside.
#[tauri::command]
pub async fn stage_picked_restore(state: State<'_, AppCore>, picked: State<'_, Picked>) -> Res<voltget_app_api::portable::RestorePlan> {
    let bytes = picked.restore.lock().unwrap().take().ok_or_else(|| err("invalid_request", "no backup was picked"))?;
    Ok(core(&state).stage_restore(&bytes).await?)
}

#[tauri::command]
pub fn restore_applied(state: State<'_, AppCore>) -> Option<voltget_app_api::portable::RestoreApplied> {
    core(&state).restore_applied()
}
