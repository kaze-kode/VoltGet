// SPDX-License-Identifier: AGPL-3.0-only
//! The Cloud File Explorer's commands: browsing and changing a connected
//! Nextcloud or WebDAV account, uploads and downloads, as the Core does them
//! (`voltget_app_api::cloud_explorer`).
//!
//! Local files to upload are never named by the page. They come from the
//! system file pickers this module opens, or from files the user dropped on
//! the explorer window, which Windows hands to the shell (not the page): the
//! page gets a single-use token and the names to show, and gives the token
//! back to upload them. So a page that was made to misbehave cannot upload a
//! file the user did not choose.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{DragDropEvent, Emitter, Manager, Runtime, State, WebviewWindow, WindowEvent};
use voltget_app_api::cloud_explorer::{DownloadsQueued, ExplorerAccount, ExplorerError, ExplorerItem, ExplorerItemRef, ExplorerListing, ExplorerOutcome, TransferSummary, UploadConflict, UploadsQueued};
use voltget_app_api::DownloadId;

use crate::bridge::BridgeError;
use crate::AppCore;

/// The event the explorer window hears while files are dragged over it.
pub const EV_EXPLORER_DRAG: &str = "voltget://explorer_drag";
/// How long a drop's token can be used.
const DROP_LIFE: Duration = Duration::from_secs(120);
/// The most files one drop or pick may name before folders are expanded.
const MAX_PICKED: usize = 10_000;

fn from(e: ExplorerError) -> BridgeError {
    BridgeError { kind: e.code.as_str(), message: e.message }
}

type Res<T> = Result<T, BridgeError>;

/// Files dropped on an explorer window, by token, until it uploads them.
#[derive(Default)]
pub struct Drops(Mutex<DropTable>);

impl Drops {
    /// Keep files Windows dropped on the window `label`, and the single-use
    /// token that window may upload them with (for [`DROP_LIFE`]).
    pub fn hold(&self, label: &str, paths: Vec<PathBuf>) -> u32 {
        let mut d = self.0.lock().unwrap_or_else(|e| e.into_inner());
        d.held.retain(|_, (_, _, at)| at.elapsed() < DROP_LIFE);
        d.next = d.next.wrapping_add(1).max(1);
        let t = d.next;
        d.held.insert(t, (label.to_string(), paths, Instant::now()));
        t
    }
}

#[derive(Default)]
pub struct DropTable {
    next: u32,
    held: BTreeMap<u32, (String, Vec<PathBuf>, Instant)>,
}

#[derive(Debug, Clone, Serialize)]
struct DragNews {
    phase: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<u32>,
    /// How many things are dragged (files and folders).
    count: usize,
    /// Their names, for the page to show (never their paths), at most 20.
    names: Vec<String>,
    /// Where the pointer is, in the page's pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    x: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    y: Option<f64>,
}

/// Listen for files dragged over and dropped on an explorer window.
pub fn watch_drops<R: Runtime>(window: &WebviewWindow<R>) {
    let w = window.clone();
    window.on_window_event(move |e| {
        let WindowEvent::DragDrop(d) = e else { return };
        let scale = w.scale_factor().unwrap_or(1.0);
        let at = |p: &tauri::PhysicalPosition<f64>| (Some(p.x / scale), Some(p.y / scale));
        let names = |paths: &[PathBuf]| paths.iter().take(20).filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect::<Vec<_>>();
        let news = match d {
            DragDropEvent::Enter { paths, position } => {
                let (x, y) = at(position);
                DragNews { phase: "enter", token: None, count: paths.len(), names: names(paths), x, y }
            }
            DragDropEvent::Over { position } => {
                let (x, y) = at(position);
                DragNews { phase: "over", token: None, count: 0, names: Vec::new(), x, y }
            }
            DragDropEvent::Leave => DragNews { phase: "leave", token: None, count: 0, names: Vec::new(), x: None, y: None },
            DragDropEvent::Drop { paths, position } => {
                let (x, y) = at(position);
                let paths: Vec<PathBuf> = paths.iter().take(MAX_PICKED).cloned().collect();
                let token = w.state::<Drops>().hold(w.label(), paths.clone());
                DragNews { phase: "drop", token: Some(token), count: paths.len(), names: names(&paths), x, y }
            }
            _ => return,
        };
        let _ = w.emit_to(w.label(), EV_EXPLORER_DRAG, news);
    });
}

fn core(state: &State<'_, AppCore>) -> std::sync::Arc<voltget_app_api::VoltGetCore> {
    state.0.clone()
}

#[tauri::command]
pub async fn cloud_explorer_open(state: State<'_, AppCore>, destination: u32) -> Res<ExplorerAccount> {
    core(&state).explorer_open(destination).await.map_err(from)
}

#[tauri::command]
pub async fn cloud_explorer_list(state: State<'_, AppCore>, destination: u32, path: Vec<String>, op: Option<u32>) -> Res<ExplorerListing> {
    core(&state).explorer_list(destination, path, op).await.map_err(from)
}

#[tauri::command]
pub async fn cloud_explorer_search(state: State<'_, AppCore>, destination: u32, under: Vec<String>, query: String, op: Option<u32>) -> Res<Vec<ExplorerItem>> {
    core(&state).explorer_search(destination, under, query, op).await.map_err(from)
}

#[tauri::command]
pub async fn cloud_explorer_mkdir(state: State<'_, AppCore>, destination: u32, parent: Vec<String>, name: String) -> Res<Vec<String>> {
    core(&state).explorer_mkdir(destination, parent, name).await.map_err(from)
}

#[tauri::command]
pub async fn cloud_explorer_rename(state: State<'_, AppCore>, destination: u32, path: Vec<String>, folder: bool, name: String) -> Res<Vec<String>> {
    core(&state).explorer_rename(destination, path, folder, name).await.map_err(from)
}

#[tauri::command]
pub async fn cloud_explorer_move(state: State<'_, AppCore>, destination: u32, items: Vec<ExplorerItemRef>, into: Vec<String>, op: Option<u32>) -> Res<Vec<ExplorerOutcome>> {
    core(&state).explorer_move(destination, items, into, op).await.map_err(from)
}

/// Delete items the user confirmed in the window's dialog.
#[tauri::command]
pub async fn cloud_explorer_delete(state: State<'_, AppCore>, destination: u32, items: Vec<ExplorerItemRef>, op: Option<u32>) -> Res<Vec<ExplorerOutcome>> {
    core(&state).explorer_delete(destination, items, op).await.map_err(from)
}

#[tauri::command]
pub async fn cloud_explorer_cancel(state: State<'_, AppCore>, op: u32) -> Res<bool> {
    Ok(core(&state).explorer_cancel(op))
}

/// Download items into a folder on this computer (the user's download
/// folder, or one they chose with the folder picker).
#[tauri::command]
pub async fn cloud_explorer_download(state: State<'_, AppCore>, destination: u32, items: Vec<ExplorerItemRef>, local_dir: String, op: Option<u32>) -> Res<DownloadsQueued> {
    core(&state).explorer_download(destination, items, local_dir, op).await.map_err(from)
}

/// Pick files (or folders) to upload with the system picker, and queue
/// them. `None`: the user closed the picker.
#[tauri::command]
pub async fn cloud_explorer_pick_upload<R: Runtime>(window: WebviewWindow<R>, state: State<'_, AppCore>, destination: u32, folder: Vec<String>, conflict: UploadConflict, folders: bool) -> Res<Option<UploadsQueued>> {
    let dialog = rfd::AsyncFileDialog::new().set_parent(&window);
    let picked = if folders { dialog.pick_folders().await } else { dialog.pick_files().await };
    let Some(picked) = picked else { return Ok(None) };
    let local: Vec<String> = picked.iter().take(MAX_PICKED).map(|f| f.path().to_string_lossy().into_owned()).collect();
    core(&state).explorer_upload(destination, folder, local, conflict).await.map(Some).map_err(from)
}

/// Upload what the user dropped on this window (`token` from the drop).
#[tauri::command]
pub async fn cloud_explorer_upload_dropped<R: Runtime>(window: WebviewWindow<R>, state: State<'_, AppCore>, drops: State<'_, Drops>, token: u32, destination: u32, folder: Vec<String>, conflict: UploadConflict) -> Res<UploadsQueued> {
    let paths = {
        let mut d = drops.0.lock().unwrap_or_else(|e| e.into_inner());
        match d.held.remove(&token) {
            Some((label, paths, at)) if label == window.label() && at.elapsed() < DROP_LIFE => paths,
            _ => return Err(BridgeError { kind: "invalid_request", message: "that drop has expired; drop the files again".into() }),
        }
    };
    let local = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    core(&state).explorer_upload(destination, folder, local, conflict).await.map_err(from)
}

/// Forget a drop the user chose not to upload.
#[tauri::command]
pub async fn cloud_explorer_forget_drop<R: Runtime>(window: WebviewWindow<R>, drops: State<'_, Drops>, token: u32) -> Res<()> {
    let mut d = drops.0.lock().unwrap_or_else(|e| e.into_inner());
    if d.held.get(&token).is_some_and(|(label, _, _)| label == window.label()) {
        d.held.remove(&token);
    }
    Ok(())
}

#[tauri::command]
pub async fn cloud_explorer_transfers(state: State<'_, AppCore>) -> Res<Vec<TransferSummary>> {
    Ok(core(&state).explorer_transfers())
}

#[tauri::command]
pub async fn cloud_explorer_cancel_transfer(state: State<'_, AppCore>, id: u64) -> Res<()> {
    Ok(core(&state).explorer_cancel_transfer(id).await?)
}

#[tauri::command]
pub async fn cloud_explorer_retry_transfer(state: State<'_, AppCore>, id: u64) -> Res<()> {
    Ok(core(&state).explorer_retry_transfer(id).await?)
}

#[tauri::command]
pub async fn cloud_explorer_clear_transfers(state: State<'_, AppCore>, destination: Option<u32>) -> Res<usize> {
    Ok(core(&state).explorer_clear_transfers(destination).await)
}

/// The downloads made from this account's files, by id.
#[tauri::command]
pub async fn cloud_explorer_downloads(state: State<'_, AppCore>, destination: u32) -> Res<Vec<DownloadId>> {
    Ok(core(&state).list_downloads().await.into_iter().filter(|d| d.cloud_file.as_ref().is_some_and(|c| c.destination == destination)).map(|d| d.id).collect())
}
