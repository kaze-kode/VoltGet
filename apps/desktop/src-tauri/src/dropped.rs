// SPDX-License-Identifier: AGPL-3.0-only
//! Torrents dropped on the main window.
//!
//! A web view hands a dropped file over as its bytes, never as its path. The
//! Torrent window, the launch queue and `create_torrent_download` all take a
//! path — the one a `.torrent` opened from Explorer arrives with — so a
//! dropped torrent is given one: its bytes, once the Core's own parser has
//! accepted them, are kept in VoltGet's data folder under their info hash,
//! and that path joins the launch queue. From there it is exactly a torrent
//! opened from Explorer: the same window, the same checks, the same Add.
//!
//! Magnet links dropped or pasted there join the same queue.
//!
//! Nothing about a dropped file names the kept copy: its name is the info
//! hash (hex), in a folder of VoltGet's. Copies are tidied a day later —
//! long after the Torrent window has read the bytes into the download.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tauri::ipc::{InvokeBody, Request};
use tauri::{AppHandle, Manager, Runtime, State};

use crate::bridge::BridgeError;
use crate::launch::{self, Intent};

/// Where dropped torrents are kept: `<data>\dropped`.
pub struct DroppedDir(pub PathBuf);

/// How long a kept copy stays: longer than any Torrent window stays open.
const KEEP_FOR: Duration = Duration::from_secs(24 * 60 * 60);

fn err(kind: &'static str, message: impl Into<String>) -> BridgeError {
    BridgeError { kind, message: message.into() }
}

/// Keep a dropped torrent's bytes and return the kept copy's path.
fn keep(dir: &Path, bytes: &[u8]) -> Result<PathBuf, BridgeError> {
    let hash = crate::torrent::info_hash(bytes)?;
    // The parser's hex, but checked anyway: this becomes a file name.
    if hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(err("invalid_request", "that is not a torrent file"));
    }
    std::fs::create_dir_all(dir).map_err(|e| err("io", e.to_string()))?;
    let path = dir.join(format!("{hash}.torrent"));
    // Written beside, then moved: the Torrent window never reads half a file.
    let part = dir.join(format!("{hash}.torrent.part"));
    std::fs::write(&part, bytes).map_err(|e| err("io", e.to_string()))?;
    std::fs::rename(&part, &path).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        err("io", e.to_string())
    })?;
    Ok(path)
}

/// Remove kept copies older than `KEEP_FOR`. Only VoltGet's own names.
pub fn tidy(dir: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let ours = name.ends_with(".torrent") || name.ends_with(".torrent.part");
        let stem = name.split('.').next().unwrap_or("");
        if !ours || stem.is_empty() || !stem.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .map(|t| now.duration_since(t).unwrap_or_default() >= KEEP_FOR)
            .unwrap_or(false);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// A `.torrent` the browser handed over finished (ENG-087): a copy is kept
/// as a dropped one is, and handed to the Torrent window, where the user
/// chooses what to download as for a file they opened. Called from the event
/// pump; the read happens off it.
pub fn on_core_event<R: Runtime>(app: &AppHandle<R>, event: &voltget_app_api::CoreEvent) {
    let voltget_app_api::CoreEvent::TorrentCaptured { path, .. } = event else { return };
    let Some(dir) = app.try_state::<DroppedDir>().map(|d| d.0.clone()) else { return };
    let (app, path) = (app.clone(), PathBuf::from(path));
    tauri::async_runtime::spawn_blocking(move || {
        let kept = std::fs::read(&path).map_err(|e| err("io", e.to_string())).and_then(|bytes| {
            tidy(&dir, SystemTime::now());
            keep(&dir, &bytes)
        });
        match kept {
            Ok(copy) => {
                if launch::enqueue(&app, vec![Intent::Path(copy.to_string_lossy().into_owned())]) == 0 {
                    tracing::warn!("a captured torrent could not be opened: too many torrents are waiting");
                }
            }
            Err(e) => tracing::warn!(kind = e.kind, "a captured torrent could not be opened"),
        }
    });
}

/// A `.torrent` file dropped on the main window: its bytes, as the request
/// body. Checked, kept, and handed to the Torrent window.
///
/// Async, as every command that may open a window must be: a synchronous
/// command runs on the main thread, and building a web view window from
/// there hangs on Windows (the window stays blank).
#[tauri::command]
pub async fn drop_torrent_file<R: Runtime>(app: AppHandle<R>, dir: State<'_, DroppedDir>, request: Request<'_>) -> Result<(), BridgeError> {
    let InvokeBody::Raw(bytes) = request.body() else {
        return Err(err("invalid_request", "expected the torrent file's bytes"));
    };
    tidy(&dir.0, SystemTime::now());
    let path = keep(&dir.0, bytes)?;
    if launch::enqueue(&app, vec![Intent::Path(path.to_string_lossy().into_owned())]) == 0 {
        return Err(err("busy", "too many torrents are waiting"));
    }
    Ok(())
}

/// A Metalink file (`.meta4`, `.metalink`) dropped on the main window: its
/// bytes, as the request body. The Core adds a download for each file it
/// names, in the default folder, started; how many. It reads the document as
/// one fetched from elsewhere: being dropped from this PC says nothing about
/// where it came from, so its addresses may never reach this computer.
#[tauri::command]
pub async fn drop_metalink_file(state: State<'_, crate::AppCore>, request: Request<'_>) -> Result<usize, BridgeError> {
    let InvokeBody::Raw(bytes) = request.body() else {
        return Err(err("invalid_request", "expected the Metalink file's bytes"));
    };
    let text = std::str::from_utf8(bytes).map_err(|_| err("invalid_request", "the Metalink document is not UTF-8 text"))?;
    let base = voltget_app_api::CreateDownloadRequest::new(String::new(), String::new());
    let ids = state.0.create_from_metalink_document(text, base).await?;
    Ok(ids.len())
}

/// Magnet links dropped on (or pasted into) the main window. Each is checked
/// as a launch's is; how many were kept. Async for the same reason.
#[tauri::command]
pub async fn drop_magnets<R: Runtime>(app: AppHandle<R>, links: Vec<String>) -> Result<usize, BridgeError> {
    let valid: Vec<Intent> = links.into_iter().take(launch::MAX_PENDING).filter(|l| launch::magnet(l).is_ok()).map(Intent::Magnet).collect();
    if valid.is_empty() {
        return Err(err("invalid_request", "not a magnet link"));
    }
    Ok(launch::enqueue(&app, valid))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch folder, removed when the test ends.
    struct Dir(PathBuf);
    impl Dir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn scratch(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("voltget-dropped-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    /// The smallest real `.torrent`: one file, one piece (as `torrent`'s tests).
    fn torrent_bytes() -> Vec<u8> {
        let mut v = b"d8:announce24:udp://tracker.example:804:infod6:lengthi4096e4:name5:a.bin12:piece lengthi16384e6:pieces20:".to_vec();
        v.extend_from_slice(&[7u8; 20]);
        v.extend_from_slice(b"ee");
        v
    }

    #[test]
    fn a_dropped_torrent_is_kept_under_its_info_hash_and_reads_back_the_same() {
        let dir = scratch("kept");
        let bytes = torrent_bytes();
        let path = keep(dir.path(), &bytes).unwrap();
        let hash = crate::torrent::info_hash(&bytes).unwrap();
        assert_eq!(path, dir.path().join(format!("{hash}.torrent")));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        // Nothing half-written is left beside it, and a second drop of the
        // same torrent is the same file.
        assert_eq!(keep(dir.path(), &bytes).unwrap(), path);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_file_that_is_not_a_torrent_is_refused_and_nothing_is_kept() {
        let dir = scratch("refused");
        let e = keep(dir.path(), b"not bencode at all").unwrap_err();
        assert_eq!(e.kind, "invalid_request");
        assert_eq!(std::fs::read_dir(dir.path()).map(|d| d.count()).unwrap_or(0), 0);
    }

    #[test]
    fn a_file_too_large_to_be_a_torrent_is_refused_before_parsing() {
        let dir = scratch("large");
        let big = vec![b'd'; crate::torrent::MAX_TORRENT as usize + 1];
        assert_eq!(keep(dir.path(), &big).unwrap_err().kind, "too_large");
    }

    #[test]
    fn tidy_removes_only_old_copies_with_voltgets_names() {
        let dir = scratch("tidy");
        let ours = dir.path().join("4d479660992273955aa9d4dd047eb04f80164d9a.torrent");
        let theirs = dir.path().join("notes.torrent");
        let other = dir.path().join("4d4796.txt");
        for p in [&ours, &theirs, &other] {
            std::fs::write(p, b"x").unwrap();
        }
        // Not yet a day old: kept.
        tidy(dir.path(), SystemTime::now());
        assert!(ours.exists());
        // A day later: only VoltGet's own copy goes.
        tidy(dir.path(), SystemTime::now() + KEEP_FOR + Duration::from_secs(1));
        assert!(!ours.exists());
        assert!(theirs.exists());
        assert!(other.exists());
    }
}
