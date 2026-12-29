// SPDX-License-Identifier: AGPL-3.0-only
//! The torrent tools added after the first torrent release (Torrent program
//! S11-S12): sharing out (copy, export), making a torrent, moving and
//! renaming its data, its own limits, the alternative speed, health and the
//! piece map, category rules, RSS feeds. Thin translations, as in `bridge`:
//! every rule is the Core's. The pickers are the shell's, as for `.torrent`
//! files (`torrent`): the renderer has no file system.
//!
//! No address with a secret crosses here unasked: tracker lists come masked
//! from the Core; a magnet link with its passkeys only when the user asked
//! for one (`torrent_link` with `with_secrets`).

use std::sync::Arc;

use tauri::{Runtime, State, WebviewWindow};

use voltget_app_api::categories::TorrentCategoryPolicy;
use voltget_app_api::rss::{RssCheck, RssFeedInput, RssFeedView, RssItemView};
use voltget_app_api::speed_schedule::AltSpeed;
use voltget_app_api::{
    CreateTorrentRequest, DownloadId, ExportedTorrent, IpFilterInfo, TorrentAltSpeedState, TorrentCreation, TorrentEncryption, TorrentHealth,
    TorrentIdentities, TorrentLinkCopy, TorrentPieceMap, VoltGetCore,
};

use crate::bridge::BridgeError;
use crate::AppCore;

type Res<T> = Result<T, BridgeError>;

fn core(state: &State<'_, AppCore>) -> Arc<VoltGetCore> {
    state.0.clone()
}

fn io(e: impl std::fmt::Display) -> BridgeError {
    BridgeError { kind: "io", message: e.to_string() }
}

/// A name the save picker may suggest: what Windows cannot have in a file
/// name replaced, at most 120 characters. Only a suggestion: the user sees it
/// and the Core checks the path chosen.
fn suggested_name(name: &str, fallback: &str) -> String {
    let cleaned: String = name.chars().take(120).map(|c| if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\') || c.is_control() { '_' } else { c }).collect();
    let trimmed = cleaned.trim().trim_end_matches('.').trim();
    if trimmed.is_empty() { fallback.to_string() } else { trimmed.to_string() }
}

// ── sharing out ─────────────────────────────────────────────────────────────

/// A torrent's v1 and v2 identities, for copying.
#[tauri::command]
pub async fn torrent_identities(state: State<'_, AppCore>, id: DownloadId) -> Res<TorrentIdentities> {
    Ok(core(&state).torrent_identities(id).await?)
}

/// A magnet link for it; addresses that may carry a secret only when asked.
#[tauri::command]
pub async fn torrent_link(state: State<'_, AppCore>, id: DownloadId, with_secrets: bool) -> Res<TorrentLinkCopy> {
    Ok(core(&state).torrent_link(id, with_secrets).await?)
}

/// Save its `.torrent` where the user chooses (never over a file: the Core
/// refuses that). `None` if the picker was cancelled.
#[tauri::command]
pub async fn export_torrent_file<R: Runtime>(window: WebviewWindow<R>, state: State<'_, AppCore>, id: DownloadId, name: String) -> Res<Option<ExportedTorrent>> {
    let suggested = format!("{}.torrent", suggested_name(&name, "torrent"));
    let Some(file) = rfd::AsyncFileDialog::new().set_parent(&window).set_file_name(&suggested).add_filter("Torrent", &["torrent"]).save_file().await else {
        return Ok(None);
    };
    let path = file.path().to_string_lossy().into_owned();
    Ok(Some(core(&state).export_torrent(id, path).await?))
}

// ── making a torrent ────────────────────────────────────────────────────────

/// The system picker for one file to share.
#[tauri::command]
pub async fn choose_share_file<R: Runtime>(window: WebviewWindow<R>) -> Option<String> {
    rfd::AsyncFileDialog::new().set_parent(&window).pick_file().await.map(|f| f.path().to_string_lossy().into_owned())
}

/// Where to save a new `.torrent`. `None` if cancelled.
#[tauri::command]
pub async fn choose_torrent_output<R: Runtime>(window: WebviewWindow<R>, name: String) -> Option<String> {
    let suggested = format!("{}.torrent", suggested_name(&name, "shared"));
    rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_file_name(&suggested)
        .add_filter("Torrent", &["torrent"])
        .save_file()
        .await
        .map(|f| f.path().to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn create_torrent(state: State<'_, AppCore>, req: CreateTorrentRequest) -> Res<u64> {
    Ok(core(&state).create_torrent(req).await?)
}

#[tauri::command]
pub async fn torrent_creations(state: State<'_, AppCore>) -> Res<Vec<TorrentCreation>> {
    Ok(core(&state).torrent_creations().await)
}

#[tauri::command]
pub async fn cancel_torrent_creation(state: State<'_, AppCore>, id: u64) -> Res<()> {
    Ok(core(&state).cancel_torrent_creation(id).await?)
}

// ── its data ────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn move_torrent_data(state: State<'_, AppCore>, id: DownloadId, folder: String) -> Res<()> {
    Ok(core(&state).move_torrent_data(id, folder).await?)
}

#[tauri::command]
pub async fn cancel_torrent_move(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).cancel_torrent_move(id).await?)
}

/// Rename file `file` (its index) to `new_path`, below the torrent's folder.
#[tauri::command]
pub async fn rename_torrent_file(state: State<'_, AppCore>, id: DownloadId, file: usize, new_path: String) -> Res<()> {
    Ok(core(&state).rename_torrent_file(id, file, new_path).await?)
}

// ── its own choices ─────────────────────────────────────────────────────────

#[tauri::command]
pub async fn set_torrent_super_seeding(state: State<'_, AppCore>, id: DownloadId, on: bool) -> Res<()> {
    Ok(core(&state).set_torrent_super_seeding(id, on).await?)
}

#[tauri::command]
pub async fn set_torrent_peer_limits(state: State<'_, AppCore>, id: DownloadId, max_connections: Option<u32>, max_uploads: Option<u32>) -> Res<()> {
    Ok(core(&state).set_torrent_peer_limits(id, max_connections, max_uploads).await?)
}

#[tauri::command]
pub async fn torrent_health(state: State<'_, AppCore>, id: DownloadId) -> Res<Option<TorrentHealth>> {
    Ok(core(&state).torrent_health(id).await?)
}

#[tauri::command]
pub async fn torrent_piece_map(state: State<'_, AppCore>, id: DownloadId, cells: u32) -> Res<Option<TorrentPieceMap>> {
    Ok(core(&state).torrent_piece_map(id, cells).await?)
}

// ── every torrent ───────────────────────────────────────────────────────────

#[tauri::command]
pub async fn set_torrent_connection_limits(state: State<'_, AppCore>, connections: Option<u32>, upload_slots: Option<u32>) -> Res<()> {
    Ok(core(&state).set_torrent_connection_limits(connections, upload_slots).await?)
}

#[tauri::command]
pub async fn set_torrent_encryption(state: State<'_, AppCore>, encryption: TorrentEncryption) -> Res<()> {
    Ok(core(&state).set_torrent_encryption(encryption).await?)
}

/// Load an IP filter list (its text) or, with `None`, turn the filter off.
#[tauri::command]
pub async fn set_torrent_ip_filter(state: State<'_, AppCore>, list: Option<String>) -> Res<Option<IpFilterInfo>> {
    Ok(core(&state).set_torrent_ip_filter(list).await?)
}

/// Pick an IP filter file and load it. `None` if cancelled. At most 32 MB
/// is read (a full public block list is a few MB).
#[tauri::command]
pub async fn choose_torrent_ip_filter<R: Runtime>(window: WebviewWindow<R>, state: State<'_, AppCore>) -> Res<Option<IpFilterInfo>> {
    const MAX: u64 = 32 * 1024 * 1024;
    let Some(file) = rfd::AsyncFileDialog::new().set_parent(&window).add_filter("IP filter", &["dat", "p2p", "txt"]).add_filter("*", &["*"]).pick_file().await else {
        return Ok(None);
    };
    let len = std::fs::metadata(file.path()).map_err(io)?.len();
    if len > MAX {
        return Err(BridgeError { kind: "too_large", message: "the file is larger than 32 MB".into() });
    }
    let text = String::from_utf8_lossy(&std::fs::read(file.path()).map_err(io)?).into_owned();
    Ok(core(&state).set_torrent_ip_filter(Some(text)).await?)
}

#[tauri::command]
pub async fn torrent_ip_filter(state: State<'_, AppCore>) -> Res<Option<IpFilterInfo>> {
    Ok(core(&state).torrent_ip_filter().await)
}

#[tauri::command]
pub async fn torrent_alt_speed(state: State<'_, AppCore>) -> Res<TorrentAltSpeedState> {
    Ok(core(&state).torrent_alt_speed().await)
}

#[tauri::command]
pub async fn set_torrent_alt_speed(state: State<'_, AppCore>, alt: AltSpeed) -> Res<()> {
    Ok(core(&state).set_torrent_alt_speed(alt).await?)
}

/// The alternative speed on or off by hand (on a schedule: until its next
/// boundary).
#[tauri::command]
pub async fn switch_torrent_alt_speed(state: State<'_, AppCore>, on: bool) -> Res<()> {
    Ok(core(&state).switch_torrent_alt_speed(on).await?)
}

/// The scheduled download limit (ENG-027): what was chosen, whether it
/// applies now, and when that next changes.
#[tauri::command]
pub async fn limit_schedule(state: State<'_, AppCore>) -> Res<TorrentAltSpeedState> {
    Ok(core(&state).limit_schedule().await)
}

#[tauri::command]
pub async fn set_limit_schedule(state: State<'_, AppCore>, schedule: AltSpeed) -> Res<()> {
    Ok(core(&state).set_limit_schedule(schedule).await?)
}

/// On or off by hand; on a schedule, until its next boundary.
#[tauri::command]
pub async fn switch_limit_schedule(state: State<'_, AppCore>, on: bool) -> Res<()> {
    Ok(core(&state).switch_limit_schedule(on).await?)
}

/// A category's own torrent rules (`None`: none), applied to the torrents
/// already in it too when asked. Never moves anything.
#[tauri::command]
pub async fn set_category_torrent_policy(state: State<'_, AppCore>, id: String, policy: Option<TorrentCategoryPolicy>, apply_to_existing: bool) -> Res<()> {
    Ok(core(&state).set_category_torrent_policy(&id, policy, apply_to_existing).await?)
}

// ── RSS ─────────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn rss_feeds(state: State<'_, AppCore>) -> Res<Vec<RssFeedView>> {
    Ok(core(&state).rss_feeds().await)
}

#[tauri::command]
pub async fn add_rss_feed(state: State<'_, AppCore>, input: RssFeedInput) -> Res<u32> {
    Ok(core(&state).add_rss_feed(input).await?)
}

#[tauri::command]
pub async fn update_rss_feed(state: State<'_, AppCore>, id: u32, input: RssFeedInput) -> Res<()> {
    Ok(core(&state).update_rss_feed(id, input).await?)
}

#[tauri::command]
pub async fn remove_rss_feed(state: State<'_, AppCore>, id: u32) -> Res<()> {
    Ok(core(&state).remove_rss_feed(id).await?)
}

#[tauri::command]
pub async fn check_rss_feed(state: State<'_, AppCore>, id: u32) -> Res<RssCheck> {
    Ok(core(&state).check_rss_feed(id).await?)
}

#[tauri::command]
pub async fn rss_preview(state: State<'_, AppCore>, id: u32) -> Res<Vec<RssItemView>> {
    Ok(core(&state).rss_preview(id).await?)
}

#[tauri::command]
pub async fn add_rss_item(state: State<'_, AppCore>, id: u32, index: usize) -> Res<DownloadId> {
    Ok(core(&state).add_rss_item(id, index).await?)
}
