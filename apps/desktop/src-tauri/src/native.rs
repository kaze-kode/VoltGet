// SPDX-License-Identifier: AGPL-3.0-only
//! Native desktop services the webview cannot do itself: the Windows folder
//! and file pickers, opening a finished file, showing it in Explorer, and the
//! user's language preferences.
//!
//! Nothing here takes a path to open from the frontend. Opening and revealing
//! go by download id, and the path is the one the Core recorded for that
//! download, so a compromised page cannot ask the shell to open an arbitrary
//! file. The pickers return what the *user* chose in a system dialog.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauri::{Runtime, State, WebviewWindow};
use voltget_app_api::{DownloadId, DownloadState, OpenGate, VoltGetCore};

use crate::bridge::BridgeError;
use crate::AppCore;

fn err(kind: &'static str, message: impl Into<String>) -> BridgeError {
    BridgeError { kind, message: message.into() }
}

fn core(state: &State<'_, AppCore>) -> Arc<VoltGetCore> {
    state.0.clone()
}

/// Largest URL list the import reads. A text file of links is kilobytes; this
/// keeps a mistaken pick of a video file from being read into the webview.
const MAX_IMPORT: u64 = 1024 * 1024;

/// The system folder picker, owned by the window that asked.
#[tauri::command]
pub async fn choose_folder<R: Runtime>(window: WebviewWindow<R>, initial: Option<String>) -> Option<String> {
    let mut dialog = rfd::AsyncFileDialog::new().set_parent(&window);
    if let Some(dir) = initial.filter(|d| Path::new(d).is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    dialog.pick_folder().await.map(|f| f.path().to_string_lossy().into_owned())
}

/// The system file picker, for the 7-Zip to use. Returns the path only: the
/// Core checks what it is before anything uses it.
#[tauri::command]
pub async fn choose_seven_zip<R: Runtime>(window: WebviewWindow<R>, initial: Option<String>) -> Option<String> {
    let mut dialog = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_file_name("7z.exe")
        .add_filter("7-Zip", &["exe"]);
    if let Some(dir) = initial.as_deref().map(Path::new).and_then(Path::parent).filter(|d| d.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    dialog.pick_file().await.map(|f| f.path().to_string_lossy().into_owned())
}

/// Pick a text file of URLs and return its contents, for the batch window.
#[tauri::command]
pub async fn import_url_file<R: Runtime>(window: WebviewWindow<R>) -> Result<Option<String>, BridgeError> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .add_filter("Text", &["txt", "lst", "csv"])
        .add_filter("*", &["*"])
        .pick_file()
        .await
    else {
        return Ok(None);
    };
    let path = file.path().to_path_buf();
    let len = std::fs::metadata(&path).map_err(|e| err("io", e.to_string()))?.len();
    if len > MAX_IMPORT {
        return Err(err("too_large", "the file is larger than 1 MB"));
    }
    let bytes = std::fs::read(&path).map_err(|e| err("io", e.to_string()))?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Save the given download URLs, one per line, where the user chooses.
/// Returns whether a file was written.
#[tauri::command]
pub async fn export_url_file<R: Runtime>(window: WebviewWindow<R>, urls: Vec<String>) -> Result<bool, BridgeError> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .set_file_name("voltget-urls.txt")
        .add_filter("Text", &["txt"])
        .save_file()
        .await
    else {
        return Ok(false);
    };
    // One URL per line, and nothing that could turn a line into two.
    let body: String = urls
        .iter()
        .filter(|u| !u.contains(['\r', '\n']))
        .map(|u| format!("{u}\r\n"))
        .collect();
    std::fs::write(file.path(), body).map_err(|e| err("io", e.to_string()))?;
    Ok(true)
}

async fn destination(core: &VoltGetCore, id: u64) -> Result<(PathBuf, DownloadState), BridgeError> {
    let d = core
        .get_download(DownloadId(id))
        .await
        .ok_or_else(|| err("unknown_download", "no such download"))?;
    Ok((PathBuf::from(d.summary.destination), d.summary.state))
}

/// Open a finished download with its default application — VoltGet's own
/// Open, gated by the malware scan (see `voltget_app_api::OpenGate`):
///
/// * still being scanned: not yet, so Open never races the scanner;
/// * a threat reported: never — there is no "open anyway" here;
/// * no verdict (the scan failed, was interrupted, or the file changed
///   since): only when the user has said so (`confirmed`).
///
/// Nothing stops the user managing the file outside VoltGet.
#[tauri::command]
pub async fn open_download(state: State<'_, AppCore>, id: u64, confirmed: Option<bool>) -> Result<(), BridgeError> {
    let core = core(&state);
    let (path, st) = destination(&core, id).await?;
    if st != DownloadState::Completed {
        return Err(err("invalid_transition", "only a finished download can be opened"));
    }
    match core.scan_gate(DownloadId(id)).await? {
        OpenGate::Allowed => {}
        OpenGate::Scanning => return Err(err("scan_pending", "this download is still being scanned for threats")),
        OpenGate::Threat => return Err(err("threat_detected", "the malware scanner reported a threat in this download")),
        OpenGate::Decide if confirmed == Some(true) => {}
        OpenGate::Decide => return Err(err("scan_decision", "this download has no scan result")),
    }
    openable(&path)?;
    tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|e| err("open", e.to_string()))
}

/// Preview a media download while it downloads: the Core copies what has
/// arrived from its start into its own preview folder (marked as from the
/// Internet), and that copy opens with the default player. By download id,
/// like Open; the path is the Core's, and only a file in a `preview` folder
/// under VoltGet's state is ever opened here.
#[tauri::command]
pub async fn preview_download(state: State<'_, AppCore>, id: u64) -> Result<(), BridgeError> {
    let core = core(&state);
    let p = core.preview(DownloadId(id)).await.map_err(|e| match &e {
        voltget_app_api::CoreApiError::InvalidRequest(m) if m.starts_with("not enough") => err("preview_not_ready", m.clone()),
        _ => BridgeError::from(e),
    })?;
    let path = PathBuf::from(&p.path);
    let in_previews = path
        .parent()
        .is_some_and(|d| d.file_name().is_some_and(|n| n == "preview") && d.parent().is_some_and(|s| s.file_name().is_some_and(|n| n == "state")));
    if !in_previews || !path.is_file() {
        return Err(err("open", "not a preview"));
    }
    tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|e| err("open", e.to_string()))
}

/// What Open can open: a file, or a folder — a torrent with several files is
/// saved as one, and Open shows it as Explorer would rather than failing.
fn openable(path: &std::path::Path) -> Result<(), BridgeError> {
    if path.is_file() || path.is_dir() {
        Ok(())
    } else {
        Err(err("missing_file", "the file is no longer where it was saved"))
    }
}

/// Windows Security, on its virus and threat protection page: where the
/// user sees what Defender found and what it did. A constant URI.
#[tauri::command]
pub async fn open_windows_security() -> bool {
    crate::hkcu::open_uri("windowsdefender://threat")
}

/// Show a download in Explorer: the file selected when it exists, otherwise
/// its folder.
#[tauri::command]
pub async fn reveal_download(state: State<'_, AppCore>, id: u64) -> Result<(), BridgeError> {
    let (path, _) = destination(&core(&state), id).await?;
    // A file, or a torrent's folder: selected in the folder that holds it.
    if path.is_file() || path.is_dir() {
        return tauri_plugin_opener::reveal_item_in_dir(&path).map_err(|e| err("open", e.to_string()));
    }
    // Unfinished: its folder, never VoltGet's staging (the file is not
    // there yet, and the folder is what the user chose). A category folder
    // made only when the file arrives may not exist yet: the nearest folder
    // that does.
    match path.ancestors().skip(1).find(|p| p.is_dir()) {
        Some(dir) => tauri_plugin_opener::open_path(dir, None::<&str>).map_err(|e| err("open", e.to_string())),
        None => Err(err("missing_file", "the download folder no longer exists")),
    }
}

/// Open the default download folder.
#[tauri::command]
pub async fn open_download_folder(state: State<'_, AppCore>) -> Result<(), BridgeError> {
    let dir = PathBuf::from(core(&state).snapshot().await.default_download_dir);
    if !dir.is_dir() {
        return Err(err("missing_file", "the download folder does not exist"));
    }
    tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(|e| err("open", e.to_string()))
}

/// Open a category's folder, as the Core resolves it. Created if it does
/// not exist yet — it is where that category's downloads will go.
#[tauri::command]
pub async fn open_category_folder(state: State<'_, AppCore>, id: String) -> Result<(), BridgeError> {
    let dir = core(&state).category_folder(&id).await;
    std::fs::create_dir_all(&dir).map_err(|e| err("io", e.to_string()))?;
    tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(|e| err("open", e.to_string()))
}

/// The user's preferred UI languages as BCP 47 tags, most preferred first,
/// e.g. `["ar-EG", "en-US"]`. Empty when Windows does not say.
#[tauri::command]
pub fn system_languages() -> Vec<String> {
    platform::preferred_ui_languages()
}

/// The language picked in the installer, as a BCP 47 tag, if this user's
/// install recorded one (see `installer/hooks.nsh`).
#[tauri::command]
pub fn installer_language() -> Option<String> {
    platform::installer_language()
}

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, LCIDToLocaleName, MUI_LANGUAGE_NAME};

    pub fn preferred_ui_languages() -> Vec<String> {
        let mut count = 0u32;
        let mut len = 0u32;
        // SAFETY: a null buffer asks for the required length.
        if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, std::ptr::null_mut(), &mut len) } == 0
            || len == 0
            || len > 4096
        {
            return Vec::new();
        }
        let mut buf = vec![0u16; len as usize];
        // SAFETY: `buf` holds `len` UTF-16 units, as the call above required.
        if unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, &mut count, buf.as_mut_ptr(), &mut len) } == 0 {
            return Vec::new();
        }
        // A double-NUL-terminated list of NUL-terminated names.
        buf.split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .take(16)
            .collect()
    }

    pub fn installer_language() -> Option<String> {
        // Per machine since installs go to Program Files; per user from an
        // earlier build's installer.
        let text = crate::hkcu::get_string("Software\\VoltGet", "InstallerLanguage")
            .or_else(|| crate::hkcu::get_machine_string("Software\\VoltGet", "InstallerLanguage"))?
            .trim()
            .to_string();
        let lcid: u32 = text.parse().ok()?;
        let mut name = [0u16; 86];
        // SAFETY: `name` has room for LOCALE_NAME_MAX_LENGTH (85) plus NUL.
        let n = unsafe { LCIDToLocaleName(lcid, name.as_mut_ptr(), name.len() as i32, 0) };
        if n <= 1 {
            return None;
        }
        Some(String::from_utf16_lossy(&name[..(n as usize - 1)]))
    }
}

#[cfg(not(windows))]
mod platform {
    pub fn preferred_ui_languages() -> Vec<String> {
        Vec::new()
    }
    pub fn installer_language() -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_system_reports_languages_in_bcp47_form() {
        for tag in super::system_languages() {
            assert!(tag.len() >= 2 && !tag.contains('_') && !tag.contains('\0'), "{tag}");
        }
    }
}

#[cfg(test)]
mod open_tests {
    use super::*;

    #[test]
    fn a_file_or_a_torrents_folder_can_be_opened_and_a_missing_one_says_so() {
        let dir = std::env::temp_dir().join(format!("voltget-openable-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Season 1")).unwrap();
        std::fs::write(dir.join("single.iso"), b"x").unwrap();
        assert!(openable(&dir.join("single.iso")).is_ok());
        assert!(openable(&dir.join("Season 1")).is_ok(), "a multi-file torrent's folder");
        let e = openable(&dir.join("gone.iso")).unwrap_err();
        assert_eq!(e.kind, "missing_file");
        std::fs::remove_dir_all(&dir).ok();
    }
}
