// SPDX-License-Identifier: AGPL-3.0-only
//! The typed IPC surface, and the event pump.
//!
//! Every command is a thin translation. The DTOs crossing this boundary are
//! the ones `voltget-app-api` froze as contract v2 — no internal engine struct
//! is serialised here just because serde would allow it.

use std::sync::Arc;

use serde::Serialize;
use tauri::ipc::Invoke;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

use voltget_app_api::batch::{BatchPreview, BatchRequest, BatchResult};
use voltget_app_api::categories::{CategoryInput, SubfoldersApplied};
use voltget_app_api::schedule::ScheduleRuleInput;
use voltget_app_api::{
    Acceleration, ArchiveSettings, CoreApiError, ScanSettings, CoreEvent, CoreSnapshot, CreateDownloadRequest, DebridAccount, DebridProvider,
    DestinationPreview, DownloadDetails, DownloadId, DownloadSummary, GlobalSettings, InterfacePolicy, InterfaceStatus, MeteredPolicy,
    Priority, ProbeInfo, ProxyInput, ProxyTest, QueueId, VoltBoostMemory, VoltGetCore, WindowsProxyImport,
};

use crate::AppCore;

/// Tauri event names. One per Core event, same names, so tracing a value from
/// the engine to the screen does not require a translation table.
pub const EV_CREATED: &str = "voltget://download_created";
pub const EV_STATE: &str = "voltget://download_state_changed";
pub const EV_PROGRESS: &str = "voltget://download_progress";
pub const EV_COMPLETED: &str = "voltget://download_completed";
pub const EV_FAILED: &str = "voltget://download_failed";
pub const EV_REMOVED: &str = "voltget://download_removed";
/// Queues, the schedule, categories or settings changed: the frontend re-reads
/// the snapshot. The Core sends no payload with it, so neither does this.
pub const EV_CONFIG: &str = "voltget://configuration_changed";
/// Every download has finished and an action was armed; the countdown
/// itself is `automation::EV_COUNTDOWN`.
pub const EV_ALL_FINISHED: &str = "voltget://all_finished";
/// A data quota passed its warning share or, if it only warns, its limit.
pub const EV_QUOTA_WARNING: &str = "voltget://quota_warning";
pub const EV_MEDIA_PHASE: &str = "voltget://media_phase";
/// A Cloud export was verified, failed, or waits for a sign-in or room.
pub const EV_EXPORT_ENDED: &str = "voltget://export_ended";
/// A Cloud destination's connection status changed.
pub const EV_CLOUD_CONNECTION: &str = "voltget://cloud_connection";
/// A Cloud File Explorer upload changed (`CoreEvent::CloudTransfer`).
pub const EV_CLOUD_TRANSFER: &str = "voltget://cloud_transfer";
/// A queue's or one download's completion action is due (ENG-069); the
/// countdown itself is `automation::EV_COUNTDOWN`, as for `all_finished`.
pub const EV_COMPLETION_DUE: &str = "voltget://completion_due";
/// A `.torrent` the browser handed over finished and goes to the Torrent
/// window (ENG-087).
pub const EV_TORRENT_CAPTURED: &str = "voltget://torrent_captured";
/// Raised when the frontend has missed events and must resynchronise.
pub const EV_DESYNC: &str = "voltget://desync";

/// A command failure, in a shape the frontend can branch on.
#[derive(Debug, Serialize)]
pub struct BridgeError {
    pub kind: &'static str,
    pub message: String,
}

impl From<CoreApiError> for BridgeError {
    fn from(e: CoreApiError) -> Self {
        let kind = match &e {
            CoreApiError::UnknownDownload(_) => "unknown_download",
            CoreApiError::InvalidTransition { .. } => "invalid_transition",
            CoreApiError::InvalidRequest(_) => "invalid_request",
            CoreApiError::Store(_) => "store",
            CoreApiError::Engine(_) => "engine",
            CoreApiError::AwaitingConfirmation(_) => "awaiting_confirmation",
        };
        Self {
            kind,
            message: e.to_string(),
        }
    }
}

type Res<T> = Result<T, BridgeError>;

fn core(state: &State<'_, AppCore>) -> Arc<VoltGetCore> {
    state.0.clone()
}

// ── downloads ──────────────────────────────────────────────────────────────

#[tauri::command]
async fn create_download<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, AppCore>,
    request: CreateDownloadRequest,
) -> Res<DownloadId> {
    // Download Now in Add Download: that window is about to become the
    // download's window (GUI-018); until it has, the download gets no window
    // of its own, even if it completes first (W2-F8, `lifecycle::Adoptions`).
    let adopting = request.start_immediately && crate::windows::is_add(window.label());
    let adoptions = window.try_state::<crate::lifecycle::AppAdoptions>().filter(|_| adopting);
    if let Some(a) = &adoptions {
        a.0.lock().unwrap().begin(window.label());
    }
    // No validation here on purpose. The Core rejects bad schemes and hostile
    // file names at its own boundary, and duplicating those checks in the
    // shell would create a second place for them to drift.
    let created = core(&state).create_download(request).await;
    if let Some(a) = &adoptions {
        a.0.lock().unwrap().end(window.label(), created.as_ref().ok().map(|id| id.0), std::time::Instant::now());
    }
    Ok(created?)
}

#[tauri::command]
async fn start_download(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).start_download(id).await?)
}

#[tauri::command]
async fn pause_download(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).pause(id).await?)
}

#[tauri::command]
async fn resume_download(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).resume(id).await?)
}

#[tauri::command]
async fn cancel_download(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).cancel(id).await?)
}

/// A live capture: stop following the stream and keep what it captured as
/// the file (MP3 Phase J). Refused for anything but a running capture.
#[tauri::command]
async fn stop_capture(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).stop_capture(id).await?)
}

#[tauri::command]
async fn remove_download(
    state: State<'_, AppCore>,
    id: DownloadId,
    delete_file: bool,
) -> Res<()> {
    Ok(core(&state).remove(id, delete_file).await?)
}

/// Refresh Download Address (ENG-045): check a new link for a download, with
/// what the browser sent with it when it came from there. Nothing changes.
#[tauri::command]
async fn refresh_check(state: State<'_, AppCore>, id: DownloadId, url: String, context: Option<voltget_app_api::ProbeContext>) -> Res<voltget_app_api::sources::RefreshCheck> {
    Ok(core(&state).check_refresh(id, &url, context).await?)
}

/// Use the checked link: the same file continues; otherwise only `restart`.
#[tauri::command]
async fn refresh_apply(state: State<'_, AppCore>, id: DownloadId, restart: bool) -> Res<()> {
    Ok(core(&state).apply_refresh(id, restart).await?)
}

/// The Refresh dialog closed without using its link.
#[tauri::command]
async fn refresh_cancel(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    core(&state).cancel_refresh(id);
    Ok(())
}

/// Remove a download from the list so that Undo can bring it back for a
/// short while (GUI-048): its file is not deleted, and its data is kept until
/// then. Removing with the file deleted is `remove_download`, never undoable.
#[tauri::command]
async fn remove_download_undoable(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).remove_undoable(id).await?)
}

/// Undo: bring back a download removed by `remove_download_undoable`, as it
/// was (GUI-048). Refused once the time has passed.
#[tauri::command]
async fn restore_removed_download(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).restore_removed(id).await?)
}

#[tauri::command]
async fn list_downloads(state: State<'_, AppCore>) -> Res<Vec<DownloadSummary>> {
    Ok(core(&state).list_downloads().await)
}

#[tauri::command]
async fn get_download(state: State<'_, AppCore>, id: DownloadId) -> Res<Option<DownloadDetails>> {
    Ok(core(&state).get_download(id).await)
}

/// The authority. A frontend that has missed events calls this and rebuilds.
#[tauri::command]
async fn get_snapshot(state: State<'_, AppCore>) -> Res<CoreSnapshot> {
    Ok(core(&state).snapshot().await)
}

// ── settings and adapters ──────────────────────────────────────────────────

#[tauri::command]
async fn list_interfaces(state: State<'_, AppCore>) -> Res<Vec<InterfaceStatus>> {
    Ok(core(&state).list_interfaces())
}

#[tauri::command]
async fn set_global_limit(state: State<'_, AppCore>, bytes_per_sec: Option<u64>) -> Res<()> {
    Ok(core(&state).set_global_limit(bytes_per_sec).await?)
}

/// Share a finished torrent until the user stops it.
#[tauri::command]
async fn seed_torrent(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).seed_torrent(id).await?)
}

#[tauri::command]
async fn stop_seeding(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).stop_seeding(id).await?)
}

/// Verify a torrent's files from nothing.
#[tauri::command]
async fn recheck_torrent(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).recheck_torrent(id).await?)
}

/// A torrent's own upload cap; applies the next time it starts.
#[tauri::command]
async fn set_torrent_upload_limit(state: State<'_, AppCore>, id: DownloadId, bytes_per_sec: Option<u64>) -> Res<()> {
    Ok(core(&state).set_torrent_upload_limit(id, bytes_per_sec).await?)
}

/// The peers a torrent is connected to now, for Properties › Peers.
#[tauri::command]
async fn torrent_peers(state: State<'_, AppCore>, id: DownloadId) -> Res<Vec<voltget_app_api::TorrentPeer>> {
    Ok(core(&state).torrent_peers(id).await?)
}

/// Each file's priority, one per file shown in Properties › Files.
#[tauri::command]
async fn set_torrent_file_priorities(state: State<'_, AppCore>, id: DownloadId, priorities: Vec<voltget_app_api::FilePriority>) -> Res<()> {
    Ok(core(&state).set_torrent_file_priorities(id, priorities).await?)
}

/// The order a torrent asks for its pieces in.
#[tauri::command]
async fn set_torrent_piece_mode(state: State<'_, AppCore>, id: DownloadId, mode: voltget_app_api::PieceMode) -> Res<()> {
    Ok(core(&state).set_torrent_piece_mode(id, mode).await?)
}

/// A torrent's trackers as the user set them (`None`: back to its own).
#[tauri::command]
async fn set_torrent_trackers(state: State<'_, AppCore>, id: DownloadId, trackers: Option<Vec<String>>) -> Res<()> {
    Ok(core(&state).set_torrent_trackers(id, trackers).await?)
}

/// Announce a running torrent to its trackers now.
#[tauri::command]
async fn reannounce_torrent(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).reannounce_torrent(id).await?)
}

/// The trackers a torrent announces to and how each answered, for
/// Properties › Trackers.
#[tauri::command]
async fn torrent_trackers(state: State<'_, AppCore>, id: DownloadId) -> Res<Vec<voltget_app_api::TorrentTracker>> {
    Ok(core(&state).torrent_trackers(id).await?)
}

/// What a torrent does when it finishes.
#[tauri::command]
async fn set_seeding_policy(state: State<'_, AppCore>, policy: voltget_app_api::SeedPolicy) -> Res<()> {
    Ok(core(&state).set_seeding_policy(policy).await?)
}

/// Ask the router, over UPnP, to forward the torrent port.
#[tauri::command]
async fn set_torrent_port_forwarding(state: State<'_, AppCore>, on: bool) -> Res<()> {
    Ok(core(&state).set_torrent_port_forwarding(on).await?)
}

/// Fix the torrent listening port, or `None` for a new one each start.
#[tauri::command]
async fn set_torrent_listen_port(state: State<'_, AppCore>, port: Option<u16>) -> Res<()> {
    Ok(core(&state).set_torrent_listen_port(port).await?)
}

/// The torrent port in use and what the router said about forwarding it.
#[tauri::command]
async fn torrent_port_status(state: State<'_, AppCore>) -> Res<Option<voltget_app_api::TorrentPortStatus>> {
    Ok(core(&state).torrent_port_status().await)
}

/// Which media helpers can run (the last check).
#[tauri::command]
async fn media_helpers(state: State<'_, AppCore>) -> Res<voltget_app_api::MediaHelpers> {
    Ok(core(&state).media_helpers().await)
}

/// Check the media helpers again (after installing one, say).
#[tauri::command]
async fn refresh_media_helpers(state: State<'_, AppCore>) -> Res<voltget_app_api::MediaHelpers> {
    Ok(core(&state).refresh_media_helpers().await)
}

/// Look for the helpers in a folder the user chose; `None` stops.
#[tauri::command]
async fn set_helpers_dir(state: State<'_, AppCore>, folder: Option<String>) -> Res<voltget_app_api::MediaHelpers> {
    Ok(core(&state).set_helpers_dir(folder).await?)
}

/// The site reader (yt-dlp): installed build, update in use, rollback (Video Intelligence F17).
#[tauri::command]
async fn site_reader_status(state: State<'_, AppCore>) -> Res<voltget_app_api::media_components::SiteReaderStatus> {
    Ok(core(&state).site_reader().await)
}

/// Check VoltGet's release channel for a signed site reader update and install it.
#[tauri::command]
async fn site_reader_update(state: State<'_, AppCore>) -> Res<voltget_app_api::media_components::SiteReaderUpdate> {
    Ok(core(&state).update_site_reader().await?)
}

/// Go back to the site reader used before the last update.
#[tauri::command]
async fn site_reader_roll_back(state: State<'_, AppCore>) -> Res<voltget_app_api::media_components::SiteReaderStatus> {
    Ok(core(&state).roll_back_site_reader().await?)
}

/// The limit on downloads transferring at once across every queue.
#[tauri::command]
async fn set_max_active_downloads(state: State<'_, AppCore>, max: Option<u32>) -> Res<()> {
    Ok(core(&state).set_max_active_downloads(max).await?)
}

#[tauri::command]
async fn set_download_limit(
    state: State<'_, AppCore>,
    id: DownloadId,
    bytes_per_sec: Option<u64>,
) -> Res<()> {
    Ok(core(&state).set_download_limit(id, bytes_per_sec).await?)
}

#[tauri::command]
async fn set_acceleration(state: State<'_, AppCore>, mode: Acceleration) -> Res<()> {
    Ok(core(&state).set_acceleration(mode).await?)
}

#[tauri::command]
async fn set_download_acceleration(
    state: State<'_, AppCore>,
    id: DownloadId,
    mode: Acceleration,
) -> Res<()> {
    Ok(core(&state).set_download_acceleration(id, mode).await?)
}

#[tauri::command]
async fn set_metered_networks(state: State<'_, AppCore>, policy: MeteredPolicy) -> Res<()> {
    Ok(core(&state).set_metered_networks(policy).await?)
}

/// The user's answer, for one download, to "use the metered network too?".
#[tauri::command]
async fn set_download_metered(state: State<'_, AppCore>, id: DownloadId, allow: bool) -> Res<()> {
    Ok(core(&state).set_download_metered(id, allow).await?)
}

/// Forget every completed download; the files stay. Returns how many.
#[tauri::command]
async fn remove_completed(state: State<'_, AppCore>) -> Res<u32> {
    Ok(core(&state).remove_completed().await?)
}

/// The same request as a new download.
#[tauri::command]
async fn download_again(state: State<'_, AppCore>, id: DownloadId) -> Res<DownloadId> {
    Ok(core(&state).download_again(id).await?)
}

/// The download a URL already is, by the Core's duplicate rule.
#[tauri::command]
async fn find_existing(state: State<'_, AppCore>, url: String) -> Res<Option<DownloadId>> {
    Ok(core(&state).find_existing(&url).await)
}

/// Which adapters one download may use (include, exclude, pin). A running
/// download follows within one adapter check.
#[tauri::command]
async fn set_download_interfaces(state: State<'_, AppCore>, id: DownloadId, policy: InterfacePolicy) -> Res<()> {
    Ok(core(&state).set_download_interfaces(id, policy).await?)
}

/// The default adapter policy: which adapters every download may use, and
/// which none may. A default cannot pin.
#[tauri::command]
async fn set_interface_policy(state: State<'_, AppCore>, policy: InterfacePolicy) -> Res<()> {
    Ok(core(&state).set_interface_policy(policy).await?)
}

#[tauri::command]
async fn get_settings(state: State<'_, AppCore>) -> Res<GlobalSettings> {
    Ok(core(&state).settings().await)
}

// ── queues ─────────────────────────────────────────────────────────────────
//
// Each of these is the same thin translation as above: the Core owns what a
// queue is, when a download may start and what a name may contain, and refuses
// what it does not like. Nothing here re-decides any of it.

#[tauri::command]
async fn create_queue(state: State<'_, AppCore>, name: String, max_active: u32) -> Res<QueueId> {
    Ok(core(&state).create_queue(&name, max_active).await?)
}

#[tauri::command]
async fn rename_queue(state: State<'_, AppCore>, id: QueueId, name: String) -> Res<()> {
    Ok(core(&state).rename_queue(id, &name).await?)
}

#[tauri::command]
async fn set_queue_max_active(state: State<'_, AppCore>, id: QueueId, max_active: u32) -> Res<()> {
    Ok(core(&state).set_queue_max_active(id, max_active).await?)
}

#[tauri::command]
async fn set_queue_limit(state: State<'_, AppCore>, id: QueueId, bytes_per_sec: Option<u64>) -> Res<()> {
    Ok(core(&state).set_queue_limit(id, bytes_per_sec).await?)
}

/// Delete a queue. Its downloads move to the main queue; running ones keep running.
#[tauri::command]
async fn delete_queue(state: State<'_, AppCore>, id: QueueId) -> Res<()> {
    Ok(core(&state).delete_queue(id).await?)
}

#[tauri::command]
async fn start_queue(state: State<'_, AppCore>, id: QueueId) -> Res<()> {
    Ok(core(&state).start_queue(id).await?)
}

#[tauri::command]
async fn stop_queue(state: State<'_, AppCore>, id: QueueId) -> Res<()> {
    Ok(core(&state).stop_queue(id).await?)
}

#[tauri::command]
async fn set_download_queue(state: State<'_, AppCore>, id: DownloadId, queue: QueueId) -> Res<()> {
    Ok(core(&state).set_download_queue(id, queue).await?)
}

/// Move a download to `index` within its queue's order.
#[tauri::command]
async fn move_download(state: State<'_, AppCore>, id: DownloadId, index: usize) -> Res<()> {
    Ok(core(&state).move_download(id, index).await?)
}

// ── schedule ───────────────────────────────────────────────────────────────

#[tauri::command]
async fn add_schedule_rule(state: State<'_, AppCore>, rule: ScheduleRuleInput) -> Res<u32> {
    Ok(core(&state).add_schedule_rule(rule).await?)
}

#[tauri::command]
async fn update_schedule_rule(state: State<'_, AppCore>, id: u32, rule: ScheduleRuleInput) -> Res<()> {
    Ok(core(&state).update_schedule_rule(id, rule).await?)
}

#[tauri::command]
async fn remove_schedule_rule(state: State<'_, AppCore>, id: u32) -> Res<()> {
    Ok(core(&state).remove_schedule_rule(id).await?)
}

// ── categories ─────────────────────────────────────────────────────────────

#[tauri::command]
async fn add_category(state: State<'_, AppCore>, category: CategoryInput) -> Res<String> {
    Ok(core(&state).add_category(category).await?)
}

#[tauri::command]
async fn update_category(state: State<'_, AppCore>, id: String, category: CategoryInput) -> Res<()> {
    Ok(core(&state).update_category(&id, category).await?)
}

/// Remove a user category. Its downloads are categorised again; files already
/// on disk are not moved.
#[tauri::command]
async fn remove_category(state: State<'_, AppCore>, id: String) -> Res<()> {
    Ok(core(&state).remove_category(&id).await?)
}

#[tauri::command]
async fn set_download_category(state: State<'_, AppCore>, id: DownloadId, category: String) -> Res<()> {
    Ok(core(&state).set_download_category(id, &category).await?)
}

#[tauri::command]
async fn set_category_folders(state: State<'_, AppCore>, on: bool) -> Res<()> {
    Ok(core(&state).set_category_folders(on).await?)
}

/// "All in subfolders" as one change the Core saves once (GUI-079).
#[tauri::command]
async fn put_categories_in_subfolders(state: State<'_, AppCore>) -> Res<SubfoldersApplied> {
    Ok(core(&state).put_categories_in_subfolders().await?)
}

#[tauri::command]
async fn set_http3(state: State<'_, AppCore>, on: bool) -> Res<()> {
    Ok(core(&state).set_http3(on).await?)
}

// ── batch ──────────────────────────────────────────────────────────────────

/// Add many URLs at once. Every line comes back with its own outcome; one bad
/// line never fails the rest.
#[tauri::command]
async fn create_batch(state: State<'_, AppCore>, request: BatchRequest) -> Res<BatchResult> {
    Ok(core(&state).create_batch(request).await?)
}

/// A playlist's or a channel's videos, listed for the user to choose from
/// (ENG-083); nothing is downloaded.
#[tauri::command]
async fn list_media_playlist(state: State<'_, AppCore>, page_url: String, most: Option<u32>) -> Res<voltget_app_api::MediaPlaylist> {
    let req = voltget_app_api::MediaAnalyzeRequest { page_url, ..Default::default() };
    Ok(core(&state).list_media_playlist(req, most.unwrap_or(voltget_app_api::MAX_PLAYLIST_DOWNLOADS as u32)).await?)
}

/// Download the chosen videos of a playlist, each as its own page (ENG-083).
#[tauri::command]
async fn create_playlist_downloads(state: State<'_, AppCore>, request: voltget_app_api::PlaylistDownloads) -> Res<Vec<voltget_app_api::PlaylistDownloadResult>> {
    Ok(core(&state).create_playlist_downloads(request).await?)
}

/// What a batch would add, with nothing created: the same judgement as
/// `create_batch` (ENG-072), so the preview's count is the count added.
#[tauri::command]
async fn preview_batch(state: State<'_, AppCore>, text: String, patterns: bool) -> Res<BatchPreview> {
    Ok(core(&state).preview_batch(&text, patterns).await)
}

// ── settings ───────────────────────────────────────────────────────────────

#[tauri::command]
async fn set_download_dir(state: State<'_, AppCore>, dir: Option<String>) -> Res<()> {
    Ok(core(&state).set_download_dir(dir).await?)
}

#[tauri::command]
async fn set_connection_ceiling(state: State<'_, AppCore>, ceiling: Option<u32>) -> Res<()> {
    Ok(core(&state).set_connection_ceiling(ceiling).await?)
}

/// Sites with a connection cap of their own (IDM-REA feature 5).
#[tauri::command]
async fn set_server_limits(state: State<'_, AppCore>, limits: Vec<voltget_app_api::ServerLimit>) -> Res<()> {
    Ok(core(&state).set_server_limits(limits).await?)
}

/// Configure the proxy, or `None` for direct connections.
///
/// The password travels **in** and never comes back: this returns nothing, and
/// what the Core then reports about the proxy says only whether one is set
/// (`has_password`), never the secret itself. See `ProxySettings`.
#[tauri::command]
async fn set_proxy(state: State<'_, AppCore>, proxy: Option<ProxyInput>) -> Res<()> {
    Ok(core(&state).set_proxy(proxy).await?)
}

/// Hosts reached directly rather than through the proxy.
#[tauri::command]
async fn set_proxy_bypass(state: State<'_, AppCore>, entries: Vec<String>) -> Res<()> {
    Ok(core(&state).set_proxy_bypass(entries).await?)
}

/// What Windows' own proxy settings say, for the user to import. Reads only.
#[tauri::command]
async fn windows_proxy(state: State<'_, AppCore>) -> Res<WindowsProxyImport> {
    Ok(core(&state).windows_proxy().await?)
}

/// Connect through the configured proxy, the way a download would, and say
/// how it went. The password never appears in the answer.
#[tauri::command]
async fn test_proxy(state: State<'_, AppCore>, target: Option<String>) -> Res<ProxyTest> {
    Ok(core(&state).test_proxy(target).await?)
}

/// Connect through the proxy the Options window holds, before it is saved
/// (GUI-091), the way a download would. Saves nothing; the password typed
/// for it never appears in the answer.
#[tauri::command]
async fn test_proxy_draft(state: State<'_, AppCore>, draft: Option<ProxyInput>, bypass: Option<Vec<String>>, target: Option<String>) -> Res<ProxyTest> {
    Ok(core(&state).test_proxy_draft(draft, bypass, target).await?)
}

/// How many Volt Boost starting points are remembered. Never which sites.
#[tauri::command]
async fn volt_boost_memory(state: State<'_, AppCore>) -> Res<VoltBoostMemory> {
    Ok(core(&state).volt_boost_memory())
}

/// Forget every learned Volt Boost starting point.
#[tauri::command]
async fn forget_volt_boost_memory(state: State<'_, AppCore>) -> Res<()> {
    Ok(core(&state).forget_volt_boost_memory().await?)
}

// ── cloud export ───────────────────────────────────────────────────────────

use voltget_app_api::cloud::{CloudDestinationInput, CloudProviderInfo, CloudSecretInput, CloudSignInStart, CloudSignInState};

/// Every provider and how it is connected in this build.
#[tauri::command]
async fn cloud_providers(state: State<'_, AppCore>) -> Res<Vec<CloudProviderInfo>> {
    Ok(core(&state).cloud_providers())
}

/// A destination signed in with a key (S3) or a token (Telegram). The secret
/// goes in, is checked with the provider and sealed; it is never returned.
#[tauri::command]
async fn cloud_add_destination(state: State<'_, AppCore>, input: CloudDestinationInput, secret: CloudSecretInput, id: Option<u32>) -> Res<u32> {
    Ok(core(&state).add_cloud_destination(id, input, secret).await?)
}

/// Start a sign-in on the provider's own page (Google, Microsoft, Dropbox).
#[tauri::command]
async fn cloud_begin_sign_in(state: State<'_, AppCore>, input: CloudDestinationInput, reconnect: Option<u32>) -> Res<CloudSignInStart> {
    Ok(core(&state).begin_cloud_sign_in(input, reconnect).await?)
}

/// Open a pending sign-in's page in the user's browser. Only the page the
/// provider named for that sign-in, never an address from the window.
#[tauri::command]
async fn cloud_open_sign_in(state: State<'_, AppCore>, handle: u32) -> Res<()> {
    let page = core(&state).cloud_sign_in_page(handle).await.ok_or(BridgeError { kind: "invalid_request", message: "that sign-in has ended".into() })?;
    tauri_plugin_opener::open_url(page, None::<&str>).map_err(|e| BridgeError { kind: "open", message: e.to_string() })
}

#[tauri::command]
async fn cloud_sign_in_state(state: State<'_, AppCore>, handle: u32) -> Res<Option<CloudSignInState>> {
    Ok(core(&state).cloud_sign_in_state(handle).await)
}

/// Finish a sign-in with the code the provider's page showed (Dropbox).
#[tauri::command]
async fn cloud_finish_sign_in(state: State<'_, AppCore>, handle: u32, code: String) -> Res<u32> {
    Ok(core(&state).finish_cloud_sign_in(handle, &code).await?)
}

#[tauri::command]
async fn cloud_cancel_sign_in(state: State<'_, AppCore>, handle: u32) -> Res<()> {
    core(&state).cancel_cloud_sign_in(handle).await;
    Ok(())
}

#[tauri::command]
async fn cloud_update_destination(state: State<'_, AppCore>, id: u32, input: CloudDestinationInput) -> Res<()> {
    Ok(core(&state).update_cloud_destination(id, input).await?)
}

/// Forget a destination and its credentials; its unfinished exports stop.
#[tauri::command]
async fn cloud_remove_destination(state: State<'_, AppCore>, id: u32) -> Res<()> {
    Ok(core(&state).remove_cloud_destination(id).await?)
}

/// What a destination form holds that the Core would refuse, and in which
/// field; nothing is saved and no provider is asked (GUI-105).
#[tauri::command]
async fn cloud_check_destination(state: State<'_, AppCore>, input: CloudDestinationInput) -> Res<Option<voltget_app_api::cloud::CloudFieldIssue>> {
    Ok(core(&state).check_cloud_destination(&input))
}

/// The rules that export to a destination, for the Remove dialog (GUI-104).
#[tauri::command]
async fn cloud_destination_rules(state: State<'_, AppCore>, id: u32) -> Res<Vec<voltget_app_api::cloud::CloudRuleUse>> {
    Ok(core(&state).cloud_destination_rules(id).await)
}

/// Rules whose export destination has been removed (GUI-104).
#[tauri::command]
async fn cloud_rules_without_destination(state: State<'_, AppCore>) -> Res<Vec<voltget_app_api::cloud::CloudRuleUse>> {
    Ok(core(&state).cloud_rules_without_destination().await)
}

/// End every sign-in under way: the page that showed it is gone (GUI-106).
#[tauri::command]
async fn cloud_cancel_all_sign_ins(state: State<'_, AppCore>) -> Res<usize> {
    Ok(core(&state).cancel_all_cloud_sign_ins().await)
}

/// Every destination's connection status, as the Core last established it.
#[tauri::command]
async fn cloud_connections(state: State<'_, AppCore>) -> Res<Vec<voltget_app_api::cloud_status::CloudConnection>> {
    Ok(core(&state).cloud_connections().await)
}

/// Test a saved destination's connection with its provider now (shared with
/// a test already running); nothing is uploaded or changed there.
#[tauri::command]
async fn cloud_test_destination(state: State<'_, AppCore>, id: u32) -> Res<voltget_app_api::cloud_status::CloudConnection> {
    Ok(core(&state).test_cloud_destination(id).await?)
}

/// Stop a destination's connection test.
#[tauri::command]
async fn cloud_cancel_test(state: State<'_, AppCore>, id: u32) -> Res<bool> {
    Ok(core(&state).cancel_cloud_test(id).await)
}

/// Check, in the background and bounded, the destinations whose status is
/// unverified or stale (the Cloud page or the export menu opened).
#[tauri::command]
async fn cloud_refresh_connections(state: State<'_, AppCore>) -> Res<usize> {
    Ok(core(&state).refresh_cloud_connections().await)
}

/// Test a destination form before it is saved. The secret goes in and is
/// never returned; a verified one is kept in the Core for its Save.
#[tauri::command]
async fn cloud_test_connection(state: State<'_, AppCore>, input: CloudDestinationInput, secret: CloudSecretInput) -> Res<voltget_app_api::cloud_status::CloudTestResult> {
    Ok(core(&state).test_cloud_connection(input, secret).await?)
}

#[tauri::command]
async fn cloud_set_settings(state: State<'_, AppCore>, max_concurrent: Option<u8>, upload_limit_bps: Option<u64>) -> Res<()> {
    Ok(core(&state).set_cloud_settings(max_concurrent, upload_limit_bps).await?)
}

/// Export a completed download to a destination.
#[tauri::command]
async fn export_download(state: State<'_, AppCore>, id: u64, destination: u32, delete_local: bool) -> Res<u32> {
    Ok(core(&state).export_download(DownloadId(id), destination, delete_local).await?)
}

#[tauri::command]
async fn cancel_export(state: State<'_, AppCore>, id: u64, seq: u32) -> Res<()> {
    Ok(core(&state).cancel_export(DownloadId(id), seq).await?)
}

#[tauri::command]
async fn retry_export(state: State<'_, AppCore>, id: u64, seq: u32) -> Res<()> {
    Ok(core(&state).retry_export(DownloadId(id), seq).await?)
}

// ── the debrid account ─────────────────────────────────────────────────────

/// Connect an account: the token goes in and is never returned.
///
/// The Core validates it with the provider before storing anything, so a
/// refusal leaves whatever was configured before exactly as it was. What
/// comes back is the account, which is safe to show; the token is sealed
/// with the OS secret store and has no command that reads it.
#[tauri::command]
async fn debrid_connect(state: State<'_, AppCore>, provider: DebridProvider, token: String) -> Res<DebridAccount> {
    Ok(core(&state).connect_debrid(provider, token).await?)
}

/// Ask the provider who the stored token belongs to.
#[tauri::command]
async fn debrid_verify(state: State<'_, AppCore>) -> Res<DebridAccount> {
    Ok(core(&state).verify_debrid().await?)
}

/// Forget the account and its token. Files already downloaded are untouched.
#[tauri::command]
async fn debrid_disconnect(state: State<'_, AppCore>) -> Res<()> {
    Ok(core(&state).disconnect_debrid().await?)
}

/// Let the account be used for downloads, or stop it being used.
#[tauri::command]
async fn debrid_set_enabled(state: State<'_, AppCore>, on: bool) -> Res<()> {
    Ok(core(&state).set_debrid_enabled(on).await?)
}

/// Whether the connected account covers this link's host.
///
/// Answered from the Core's cached hoster list, so the Add window can ask on
/// every keystroke without touching the network or the account.
#[tauri::command]
async fn debrid_supports(state: State<'_, AppCore>, url: String) -> Res<bool> {
    Ok(core(&state).debrid_supports(&url).await)
}

/// Extract the archive a completed download holds, or try again after a
/// failure.
///
/// The password is used for this attempt and nothing keeps a copy of it: the
/// Core holds it only while the engine is running, and there is no command
/// that reads one back.
#[tauri::command]
async fn extract_archive(state: State<'_, AppCore>, id: u64, password: Option<String>) -> Res<()> {
    Ok(core(&state).start_extraction(DownloadId(id), password).await?)
}

/// Stop an extraction. The download and its files are untouched.
#[tauri::command]
async fn cancel_extraction(state: State<'_, AppCore>, id: u64) -> Res<()> {
    Ok(core(&state).cancel_extraction(DownloadId(id)).await?)
}

/// Change how VoltGet handles archives. The engine's own location and
/// version are read by the Core and ignored here.
#[tauri::command]
async fn set_archive_settings(state: State<'_, AppCore>, settings: ArchiveSettings) -> Res<()> {
    Ok(core(&state).set_archive_settings(settings).await?)
}

/// Use this 7-Zip (checked by the Core first), or `None` to look for one.
#[tauri::command]
async fn set_archive_engine_path(state: State<'_, AppCore>, path: Option<String>) -> Res<ArchiveSettings> {
    Ok(core(&state).set_archive_engine_path(path).await?)
}

/// Scan a finished download again: after a failure, after it changed, or
/// because the user asked.
#[tauri::command]
async fn rescan_download(state: State<'_, AppCore>, id: u64) -> Res<()> {
    Ok(core(&state).rescan(DownloadId(id)).await?)
}

/// Stop a download's scan. It is recorded as not scanned, never as clean.
#[tauri::command]
async fn cancel_scan(state: State<'_, AppCore>, id: u64) -> Res<()> {
    Ok(core(&state).cancel_scan(DownloadId(id)).await?)
}

/// Turn scanning on or off. The scanner found is the Core's, read-only.
#[tauri::command]
async fn set_scan_settings(state: State<'_, AppCore>, settings: ScanSettings) -> Res<()> {
    Ok(core(&state).set_scan_settings(settings).await?)
}

/// Use the user's own command-line scanner (checked first), or the one this
/// PC has (`None`) (ENG-077).
#[tauri::command]
async fn set_scan_engine(state: State<'_, AppCore>, custom: Option<voltget_app_api::scan::custom::CustomScannerConfig>) -> Res<ScanSettings> {
    Ok(core(&state).set_scan_engine(custom).await?)
}

/// Pause every download that runs or waits to. Returns how many.
#[tauri::command]
async fn pause_all(state: State<'_, AppCore>) -> Res<u32> {
    Ok(core(&state).pause_all().await?)
}

/// Resume every paused download, as each one's queue allows. Returns how many.
#[tauri::command]
async fn resume_all(state: State<'_, AppCore>) -> Res<u32> {
    Ok(core(&state).resume_all().await?)
}

/// A download's priority: its place in its queue's start order and its
/// share of contended bandwidth. Never its connection count.
#[tauri::command]
async fn set_download_priority(state: State<'_, AppCore>, id: DownloadId, priority: Priority) -> Res<()> {
    Ok(core(&state).set_download_priority(id, priority).await?)
}

/// The global upload budget. Nothing uploads yet; see the Core.
#[tauri::command]
async fn set_global_upload_limit(state: State<'_, AppCore>, bytes_per_sec: Option<u64>) -> Res<()> {
    Ok(core(&state).set_global_upload_limit(bytes_per_sec).await?)
}

/// The downloads Cancel All would cancel now, for its confirmation.
#[tauri::command]
async fn cancel_all_candidates(state: State<'_, AppCore>) -> Res<Vec<DownloadId>> {
    Ok(core(&state).cancel_all_candidates().await)
}

/// Cancel the confirmed downloads that are still active. Returns how many.
#[tauri::command]
async fn cancel_all(state: State<'_, AppCore>, ids: Vec<DownloadId>) -> Res<u32> {
    Ok(core(&state).cancel_all(&ids).await?)
}

/// Where a download would be saved. Creates nothing.
#[tauri::command]
async fn preview_destination(state: State<'_, AppCore>, request: CreateDownloadRequest) -> Res<DestinationPreview> {
    Ok(core(&state).preview_destination(&request).await)
}

/// Ask the origin about a URL for the Add Download window. Creates nothing.
/// The connection the probe used is kept for the download the window may
/// start, until the window calls it off or closes.
///
/// `context` is what the browser sent with the link, when it came from one
/// (GUI-006): the probe asks as the download will.
#[tauri::command]
async fn probe_url<R: Runtime>(
    window: tauri::Window<R>,
    state: State<'_, AppCore>,
    probes: State<'_, crate::DialogProbes>,
    url: String,
    context: Option<voltget_app_api::ProbeContext>,
) -> Res<ProbeInfo> {
    probes.started(window.label(), &url);
    Ok(core(&state).probe_url_in(&url, &context.unwrap_or_default()).await?)
}

/// What a stream is, for the Add Download window (MP3 Phase J request 1):
/// live or not, protected or not, its qualities and audio languages, and
/// whether VoltGet would download it. One request for the manifest, made as
/// the download would make it; nothing is created. `None` for a signed or
/// expiring address, which is not fetched just to describe it (owner
/// decision, 2026-10-05): the download reads it when it starts. Not on the
/// local API.
#[tauri::command]
async fn probe_stream(state: State<'_, AppCore>, url: String) -> Res<Option<voltget_app_api::StreamProbe>> {
    if voltget_app_api::link_looks_temporary(&url) {
        return Ok(None);
    }
    let mut request = CreateDownloadRequest::new(url, "");
    request.media = Some(voltget_app_api::MediaRequest::new(voltget_app_api::MediaKind::Stream, voltget_app_api::MediaQuality::Best));
    Ok(Some(core(&state).probe_stream(&request).await?))
}

/// The Add Download window no longer wants its probe of `url` (its address
/// changed): stopped if still running, and what it kept let go. Only a probe
/// the window holds: one it handed to its download when it became that
/// download's Progress window (GUI-018) is the download's to take.
#[tauri::command]
async fn release_probe<R: Runtime>(window: tauri::Window<R>, state: State<'_, AppCore>, probes: State<'_, crate::DialogProbes>, url: String) -> Res<()> {
    if probes.forget(window.label(), &url) {
        core(&state).release_probe(&url);
    }
    Ok(())
}

/// Saved site logins, without their passwords.
#[tauri::command]
async fn site_logins(state: State<'_, AppCore>) -> Res<Vec<voltget_app_api::SiteLoginSummary>> {
    Ok(core(&state).site_logins().await)
}

/// Save the login for a site. The password is sealed before it is stored
/// and never comes back to the webview.
#[tauri::command]
async fn set_site_login(state: State<'_, AppCore>, url: String, username: String, password: String) -> Res<voltget_app_api::SiteLoginSummary> {
    Ok(core(&state).set_site_login(&url, &username, &password).await?)
}

#[tauri::command]
async fn remove_site_login(state: State<'_, AppCore>, origin: String) -> Res<()> {
    Ok(core(&state).remove_site_login(&origin).await?)
}

/// When the Windows logon is offered to sites that ask for Windows sign-in.
/// Only the policy crosses the bridge; no Windows credential ever does.
#[tauri::command]
async fn set_windows_sign_in(state: State<'_, AppCore>, policy: voltget_app_api::WindowsSignIn) -> Res<voltget_app_api::WindowsSignIn> {
    Ok(core(&state).set_windows_sign_in(policy).await?)
}

/// Try a download waiting to retry now, or a failed one again.
#[tauri::command]
async fn retry_now(state: State<'_, AppCore>, id: DownloadId) -> Res<()> {
    Ok(core(&state).retry_now(id).await?)
}

/// How failures that may pass are retried.
#[tauri::command]
async fn set_retry_policy(state: State<'_, AppCore>, policy: voltget_app_api::RetryPolicy) -> Res<()> {
    Ok(core(&state).set_retry_policy(policy).await?)
}

/// Give one download a login of its own, or none (the site's saved login is
/// used). A download waiting for a login goes again with it.
#[tauri::command]
async fn set_download_login(state: State<'_, AppCore>, id: DownloadId, login: Option<voltget_app_api::LoginRequest>) -> Res<()> {
    Ok(core(&state).set_download_login(id, login).await?)
}

// ── data quotas ────────────────────────────────────────────────────────────

#[tauri::command]
async fn quotas(state: State<'_, AppCore>) -> Res<Vec<voltget_app_api::QuotaStatus>> {
    Ok(core(&state).quotas().await)
}

#[tauri::command]
async fn add_quota(state: State<'_, AppCore>, quota: voltget_app_api::QuotaInput) -> Res<u32> {
    Ok(core(&state).add_quota(quota).await?)
}

#[tauri::command]
async fn update_quota(state: State<'_, AppCore>, id: u32, quota: voltget_app_api::QuotaInput) -> Res<()> {
    Ok(core(&state).update_quota(id, quota).await?)
}

#[tauri::command]
async fn remove_quota(state: State<'_, AppCore>, id: u32) -> Res<()> {
    Ok(core(&state).remove_quota(id).await?)
}

/// Let a used-up quota go over until its period ends.
#[tauri::command]
async fn allow_quota_overrun(state: State<'_, AppCore>, id: u32) -> Res<()> {
    Ok(core(&state).allow_quota_overrun(id).await?)
}

// ── watched downloads ──────────────────────────────────────────────────────

#[tauri::command]
async fn watches(state: State<'_, AppCore>) -> Res<Vec<voltget_app_api::Watch>> {
    Ok(core(&state).watches().await)
}

#[tauri::command]
async fn add_watch(state: State<'_, AppCore>, watch: voltget_app_api::WatchInput) -> Res<u32> {
    Ok(core(&state).add_watch(watch).await?)
}

#[tauri::command]
async fn update_watch(state: State<'_, AppCore>, id: u32, watch: voltget_app_api::WatchInput) -> Res<()> {
    Ok(core(&state).update_watch(id, watch).await?)
}

/// Stop watching; every version already fetched stays.
#[tauri::command]
async fn remove_watch(state: State<'_, AppCore>, id: u32) -> Res<()> {
    Ok(core(&state).remove_watch(id).await?)
}

#[tauri::command]
async fn check_watch_now(state: State<'_, AppCore>, id: u32) -> Res<()> {
    Ok(core(&state).check_watch_now(id).await?)
}

/// What loading the job store had to recover from this start, if anything.
#[tauri::command]
fn store_recovery(state: State<'_, AppCore>) -> Option<voltget_app_api::StoreRecovery> {
    core(&state).store_recovery()
}

/// The contract version the shell was built against, so a mismatched frontend
/// can say so instead of misreading fields.
#[tauri::command]
fn contract_version() -> u32 {
    voltget_app_api::CONTRACT_VERSION
}

/// The explicit allow-list of commands reachable from the webview.
pub fn handler<R: Runtime>() -> impl Fn(Invoke<R>) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        create_download,
        start_download,
        pause_download,
        resume_download,
        cancel_download,
        stop_capture,
        remove_download,
        remove_download_undoable,
        restore_removed_download,
        refresh_check,
        refresh_apply,
        refresh_cancel,
        crate::browser::browser_refresh_arm,
        crate::browser::browser_refresh_disarm,
        list_downloads,
        get_download,
        get_snapshot,
        list_interfaces,
        set_global_limit,
        set_download_limit,
        set_acceleration,
        set_download_acceleration,
        set_metered_networks,
        set_download_metered,
        set_download_interfaces,
        remove_completed,
        download_again,
        find_existing,
        set_interface_policy,
        get_settings,
        contract_version,
        store_recovery,
        retry_now,
        set_retry_policy,
        set_download_login,
        quotas,
        add_quota,
        update_quota,
        remove_quota,
        allow_quota_overrun,
        watches,
        add_watch,
        update_watch,
        remove_watch,
        check_watch_now,
        site_logins,
        set_site_login,
        remove_site_login,
        set_windows_sign_in,
        create_queue,
        rename_queue,
        set_queue_max_active,
        set_queue_limit,
        delete_queue,
        start_queue,
        stop_queue,
        set_download_queue,
        move_download,
        add_schedule_rule,
        update_schedule_rule,
        remove_schedule_rule,
        add_category,
        update_category,
        remove_category,
        set_download_category,
        set_category_folders,
        put_categories_in_subfolders,
        set_http3,
        create_batch,
        preview_batch,
        list_media_playlist,
        create_playlist_downloads,
        set_download_dir,
        set_connection_ceiling,
        set_server_limits,
        set_proxy,
        set_proxy_bypass,
        windows_proxy,
        test_proxy,
        test_proxy_draft,
        volt_boost_memory,
        forget_volt_boost_memory,
        cloud_providers,
        cloud_add_destination,
        cloud_begin_sign_in,
        cloud_open_sign_in,
        cloud_sign_in_state,
        cloud_finish_sign_in,
        cloud_cancel_sign_in,
        cloud_update_destination,
        cloud_remove_destination,
        cloud_check_destination,
        cloud_destination_rules,
        cloud_rules_without_destination,
        cloud_cancel_all_sign_ins,
        cloud_connections,
        cloud_test_destination,
        cloud_cancel_test,
        cloud_refresh_connections,
        cloud_test_connection,
        cloud_set_settings,
        crate::explorer::cloud_explorer_open,
        crate::explorer::cloud_explorer_list,
        crate::explorer::cloud_explorer_search,
        crate::explorer::cloud_explorer_mkdir,
        crate::explorer::cloud_explorer_rename,
        crate::explorer::cloud_explorer_move,
        crate::explorer::cloud_explorer_delete,
        crate::explorer::cloud_explorer_cancel,
        crate::explorer::cloud_explorer_download,
        crate::explorer::cloud_explorer_pick_upload,
        crate::explorer::cloud_explorer_upload_dropped,
        crate::explorer::cloud_explorer_forget_drop,
        crate::explorer::cloud_explorer_transfers,
        crate::explorer::cloud_explorer_cancel_transfer,
        crate::explorer::cloud_explorer_retry_transfer,
        crate::explorer::cloud_explorer_clear_transfers,
        crate::explorer::cloud_explorer_downloads,
        export_download,
        cancel_export,
        retry_export,
        debrid_connect,
        debrid_verify,
        debrid_disconnect,
        debrid_set_enabled,
        debrid_supports,
        extract_archive,
        cancel_extraction,
        set_archive_settings,
        set_archive_engine_path,
        rescan_download,
        cancel_scan,
        set_scan_settings,
        set_scan_engine,
        probe_url,
        probe_stream,
        release_probe,
        pause_all,
        resume_all,
        cancel_all_candidates,
        cancel_all,
        set_download_priority,
        set_global_upload_limit,
        preview_destination,
        crate::lifecycle::lifecycle_watch,
        crate::native::open_category_folder,
        crate::browser::browser_pending_pairings,
        crate::browser::browser_resolve_pairing,
        crate::browser::browser_clients,
        crate::browser::browser_revoke_client,
        crate::browser::browser_policy,
        crate::browser::browser_set_policy,
        crate::browser::browser_integration_status,
        crate::browser::browser_register,
        crate::browser::browser_repair,
        crate::browser::browser_open_extension_folder,
        crate::browser::browser_unregister,
        crate::browser::browser_held_downloads,
        crate::browser::browser_decide_insecure,
        crate::browser::browser_pending_confirmation,
        crate::browser::browser_confirm_download,
        crate::browser::browser_dismiss_download,
        crate::browser::browser_trusted_http_sites,
        crate::browser::browser_forget_http_site,
        crate::prefs::ui_prefs_get,
        crate::prefs::ui_prefs_set,
        crate::theme::refresh_native_theme,
        crate::browser::browser_repair_all,
        crate::browser::browser_install_extension,
        crate::platform::rules,
        crate::platform::add_rule,
        crate::platform::update_rule,
        crate::platform::remove_rule,
        crate::platform::test_rules,
        crate::platform::set_tags,
        crate::platform::organization,
        crate::platform::set_tag_info,
        crate::platform::remove_tag_info,
        crate::platform::save_filter,
        crate::platform::remove_filter,
        crate::platform::search_downloads,
        crate::platform::duplicates_of,
        crate::platform::journal,
        crate::platform::journal_stats,
        crate::platform::set_journal_retention,
        crate::platform::analytics,
        crate::platform::download_advice,
        crate::platform::security_overview,
        crate::platform::add_source,
        crate::platform::remove_source,
        crate::platform::check_sources,
        crate::platform::use_source,
        crate::platform::providers,
        crate::platform::set_provider_enabled,
        crate::platform::open_providers_folder,
        crate::platform::local_api_status,
        crate::platform::set_local_api_enabled,
        crate::platform::export_downloads,
        crate::platform::export_diagnostics,
        crate::platform::pick_import_idm,
        crate::platform::import_idm_picked,
        crate::platform::pick_import,
        crate::platform::import_picked,
        crate::platform::create_backup,
        crate::platform::pick_restore,
        crate::platform::stage_picked_restore,
        crate::platform::restore_applied,
        crate::clipboard::clipboard_self_copy,
        crate::clipboard::clipboard_link_now,
        crate::notice::notice_show,
        crate::windows::download_window_open,
        crate::windows::dev_window_trace,
        crate::windows::progress_spare_ready,
        crate::caption::caption_max_rect,
        crate::caption::caption_system_menu,
        crate::invite::invite_compose,
        crate::invite::invite_text,
        crate::autostart::autostart_get,
        crate::autostart::autostart_set,
        crate::protocol::windows_integration_get,
        crate::protocol::windows_integration_set,
        crate::protocol::windows_integration_repair,
        crate::protocol::windows_integration_open_defaults,
        crate::launch::launch_next_intent,
        crate::launch::launch_waiting,
        crate::dropped::drop_torrent_file,
        crate::dropped::drop_metalink_file,
        crate::dropped::drop_magnets,
        crate::notice::notice_action,
        crate::tray::tray_ack,
        crate::tray::main_prompt,
        crate::browser::browser_prompts_ready,
        crate::notice::notice_dismiss,
        crate::notice::notice_fit,
        crate::chime::play_chime,
        crate::windows::open_window,
        crate::windows::progress_handover,
        crate::windows::add_becomes_progress,
        crate::windows::fit_window,
        crate::native::choose_folder,
        crate::native::choose_seven_zip,
        crate::native::import_url_file,
        crate::native::export_url_file,
        crate::native::open_download,
        crate::native::preview_download,
        crate::native::open_windows_security,
        crate::native::reveal_download,
        crate::native::open_download_folder,
        crate::native::system_languages,
        crate::native::installer_language,
        crate::torrent::read_torrent_file,
        crate::torrent::choose_torrent_file,
        crate::torrent::create_torrent_download,
        crate::torrent::set_torrent_files,
        crate::torrent_tools::torrent_identities,
        crate::torrent_tools::torrent_link,
        crate::torrent_tools::export_torrent_file,
        crate::torrent_tools::choose_share_file,
        crate::torrent_tools::choose_torrent_output,
        crate::torrent_tools::create_torrent,
        crate::torrent_tools::torrent_creations,
        crate::torrent_tools::cancel_torrent_creation,
        crate::torrent_tools::move_torrent_data,
        crate::torrent_tools::cancel_torrent_move,
        crate::torrent_tools::rename_torrent_file,
        crate::torrent_tools::set_torrent_super_seeding,
        crate::torrent_tools::set_torrent_peer_limits,
        crate::torrent_tools::torrent_health,
        crate::torrent_tools::torrent_piece_map,
        crate::torrent_tools::set_torrent_connection_limits,
        crate::torrent_tools::set_torrent_encryption,
        crate::torrent_tools::set_torrent_ip_filter,
        crate::torrent_tools::choose_torrent_ip_filter,
        crate::torrent_tools::torrent_ip_filter,
        crate::torrent_tools::torrent_alt_speed,
        crate::torrent_tools::set_torrent_alt_speed,
        crate::torrent_tools::switch_torrent_alt_speed,
        crate::torrent_tools::limit_schedule,
        crate::torrent_tools::set_limit_schedule,
        crate::torrent_tools::switch_limit_schedule,
        crate::torrent_tools::set_category_torrent_policy,
        crate::torrent_tools::rss_feeds,
        crate::torrent_tools::add_rss_feed,
        crate::torrent_tools::update_rss_feed,
        crate::torrent_tools::remove_rss_feed,
        crate::torrent_tools::check_rss_feed,
        crate::torrent_tools::rss_preview,
        crate::torrent_tools::add_rss_item,
        crate::tray::set_tray_menu,
        crate::tray::set_tray_status,
        crate::tray::show_main_window,
        crate::tray::app_exit,
        crate::updater::update_status,
        crate::updater::update_check,
        crate::updater::update_download,
        crate::updater::update_cancel,
        crate::updater::update_later,
        crate::updater::update_set_auto_check,
        crate::updater::update_active_work,
        crate::updater::update_install,
        set_max_active_downloads,
        media_helpers,
        refresh_media_helpers,
        site_reader_status,
        site_reader_update,
        site_reader_roll_back,
        seed_torrent,
        stop_seeding,
        recheck_torrent,
        set_seeding_policy,
        set_torrent_port_forwarding,
        set_torrent_listen_port,
        torrent_port_status,
        set_torrent_upload_limit,
        torrent_peers,
        torrent_trackers,
        set_torrent_file_priorities,
        set_torrent_piece_mode,
        set_torrent_trackers,
        reannounce_torrent,
        set_helpers_dir,
        crate::automation::set_completion_action,
        crate::automation::set_queue_completion_action,
        crate::automation::set_download_completion_action,
        crate::automation::scoped_completion_actions,
        crate::automation::completion_pending,
        crate::automation::completion_cancel,
        crate::automation::completion_now,
    ]
}

/// Pump Core events out to the webview.
///
/// The Core already aggregates telemetry on a cadence, so this forwards one
/// message per Core event and adds no batching, throttling or per-chunk
/// traffic of its own.
pub fn forward_events<R: Runtime>(app: AppHandle<R>, core: Arc<VoltGetCore>) {
    let mut rx = core.subscribe_events();
    tauri::async_runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let (name, payload) = match &event {
                        CoreEvent::DownloadCreated(_) => (EV_CREATED, &event),
                        CoreEvent::DownloadStateChanged { .. } => (EV_STATE, &event),
                        CoreEvent::DownloadProgress(_) => (EV_PROGRESS, &event),
                        CoreEvent::DownloadCompleted { .. } => (EV_COMPLETED, &event),
                        CoreEvent::DownloadFailed { .. } => (EV_FAILED, &event),
                        CoreEvent::DownloadRemoved { .. } => (EV_REMOVED, &event),
                        CoreEvent::ConfigurationChanged => (EV_CONFIG, &event),
                        CoreEvent::AllFinished { .. } => (EV_ALL_FINISHED, &event),
                        CoreEvent::QuotaWarning(_) => (EV_QUOTA_WARNING, &event),
                        CoreEvent::MediaPhase { .. } => (EV_MEDIA_PHASE, &event),
                        CoreEvent::ExportEnded(_) => (EV_EXPORT_ENDED, &event),
                        CoreEvent::CloudConnection(_) => (EV_CLOUD_CONNECTION, &event),
                        CoreEvent::CloudTransfer(_) => (EV_CLOUD_TRANSFER, &event),
                        CoreEvent::CompletionDue { .. } => (EV_COMPLETION_DUE, &event),
                        CoreEvent::TorrentCaptured { .. } => (EV_TORRENT_CAPTURED, &event),
                    };
                    if let Err(e) = app.emit(name, payload) {
                        tracing::warn!(error = %e, event = name, "could not emit to the webview");
                    }
                    crate::lifecycle::on_core_event(&app, &event);
                    crate::automation::on_core_event(&app, &event);
                    crate::dropped::on_core_event(&app, &event);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                    // Say so rather than silently delivering a gap. The
                    // frontend's job is to call get_snapshot and rebuild.
                    tracing::warn!(missed, "event consumer lagged; telling the UI to resync");
                    let _ = app.emit(EV_DESYNC, missed);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    tracing::info!("core event stream closed; stopping the forwarder");
                    return;
                }
            }
        }
    });
}
