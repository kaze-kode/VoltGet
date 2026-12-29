// SPDX-License-Identifier: AGPL-3.0-only
//! Torrent input, on the shell's side of the boundary.
//!
//! A `.torrent` file is the one kind of download whose source is a file on
//! this machine rather than a link. Reading it belongs here, with the other
//! file dialogs, for the same reason the URL importer does: the renderer has
//! no file system, and a torrent's bytes have no business crossing the IPC
//! boundary twice when the Core is going to read them anyway.
//!
//! What crosses is what the user is shown — the name, the size and the file
//! list — and, when they say yes, a path. The Core reads the file, checks
//! every path inside it and refuses anything that could write outside the
//! chosen folder; nothing here trusts a torrent either.

use std::path::Path;

use serde::{Deserialize, Serialize};
use tauri::{Runtime, State, WebviewWindow};

use voltget_app_api::{CreateDownloadRequest, DownloadId, DownloadRoute, Priority, QueueId, TorrentRequest};

use crate::bridge::BridgeError;
use crate::AppCore;

/// A `.torrent` file that has been read and found sound.
#[derive(Debug, Clone, Serialize)]
pub struct TorrentFileView {
    /// Where the file is, to hand back when the download is created.
    pub path: String,
    /// The canonical magnet link for it: what the download's source will be.
    pub magnet: String,
    pub info_hash: String,
    pub name: String,
    pub total_bytes: u64,
    pub files: Vec<TorrentEntryView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TorrentEntryView {
    pub index: usize,
    /// Relative path inside the torrent, `/` between components.
    pub path: String,
    pub length: u64,
}

/// A torrent the user has confirmed: a file on disk, or a link.
#[derive(Debug, Clone, Deserialize)]
pub struct TorrentSource {
    /// The `.torrent` file's path, as [`TorrentFileView::path`] gave it.
    #[serde(default)]
    pub path: Option<String>,
    /// A magnet link. One of this and `path` is set.
    #[serde(default)]
    pub magnet: Option<String>,
}

/// Everything the Add and Torrent windows can decide about a torrent.
#[derive(Debug, Clone, Deserialize)]
pub struct TorrentCreate {
    pub source: TorrentSource,
    /// File indices to download; `None` means all of them.
    #[serde(default)]
    pub files: Option<Vec<usize>>,
    #[serde(default)]
    pub destination_dir: String,
    #[serde(default)]
    pub queue: Option<QueueId>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub priority: Option<Priority>,
    /// How it reaches the torrent: `None` follows the global setting.
    #[serde(default)]
    pub route: Option<DownloadRoute>,
    pub start: bool,
}

/// A torrent file larger than this is not one: the largest real ones are a
/// few megabytes of piece hashes.
pub const MAX_TORRENT: u64 = 32 * 1024 * 1024;

fn err(kind: &'static str, message: impl Into<String>) -> BridgeError {
    BridgeError { kind, message: message.into() }
}

/// A `.torrent` file's bytes: from one open handle, which must be a regular
/// file, and never more than `MAX_TORRENT` of them however the file changes
/// while it is read. A path can come from Explorer or a command line, so
/// nothing about it is trusted.
fn load(path: &Path) -> Result<Vec<u8>, BridgeError> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| err("io", e.to_string()))?;
    let meta = file.metadata().map_err(|e| err("io", e.to_string()))?;
    if !meta.is_file() {
        return Err(err("invalid_request", "that is not a torrent file"));
    }
    if meta.len() > MAX_TORRENT {
        return Err(err("too_large", "that file is too large to be a torrent"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_TORRENT + 1).read_to_end(&mut bytes).map_err(|e| err("io", e.to_string()))?;
    if bytes.len() as u64 > MAX_TORRENT {
        return Err(err("too_large", "that file is too large to be a torrent"));
    }
    Ok(bytes)
}

/// The info hash of a torrent file's bytes that arrived without a path (a
/// drop on the main window), as the Core's own parser reads them.
pub(crate) fn info_hash(bytes: &[u8]) -> Result<String, BridgeError> {
    if bytes.len() as u64 > MAX_TORRENT {
        return Err(err("too_large", "that file is too large to be a torrent"));
    }
    let info = voltget_app_api::TorrentMetadata::from_bytes(bytes).map_err(|e| err("invalid_request", e.to_string()))?;
    Ok(info.info_hash.to_hex())
}

/// Read a `.torrent` file and describe it, without creating anything.
fn read(path: &Path) -> Result<TorrentFileView, BridgeError> {
    describe(path, &load(path)?)
}

fn describe(path: &Path, bytes: &[u8]) -> Result<TorrentFileView, BridgeError> {
    let info = voltget_app_api::TorrentMetadata::from_bytes(bytes).map_err(|e| err("invalid_request", e.to_string()))?;
    // One place builds magnet links, and it is the same one that reads them.
    let magnet = info.magnet().to_uri();
    Ok(TorrentFileView {
        path: path.to_string_lossy().into_owned(),
        magnet,
        info_hash: info.info_hash.to_hex(),
        name: info.name.clone(),
        total_bytes: info.total_bytes,
        files: info
            .files
            .iter()
            .enumerate()
            .map(|(index, f)| TorrentEntryView { index, path: f.display_path(), length: f.length })
            .collect(),
    })
}

/// Read a `.torrent` file the user already has a path for — from a launch
/// argument, or from the picker below.
#[tauri::command]
pub async fn read_torrent_file(path: String) -> Result<TorrentFileView, BridgeError> {
    read(Path::new(&path))
}

/// The system file picker, filtered to torrents, and what it found.
#[tauri::command]
pub async fn choose_torrent_file<R: Runtime>(window: WebviewWindow<R>) -> Result<Option<TorrentFileView>, BridgeError> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_parent(&window)
        .add_filter("Torrent", &["torrent"])
        .add_filter("*", &["*"])
        .pick_file()
        .await
    else {
        return Ok(None);
    };
    read(file.path()).map(Some)
}

/// Create a torrent download from a link or a file.
///
/// The Core is the one that reads the file and decides everything else; this
/// only turns what the window collected into the request it takes.
#[tauri::command]
pub async fn create_torrent_download(state: State<'_, AppCore>, create: TorrentCreate) -> Result<DownloadId, BridgeError> {
    let (url, torrent_file) = match (&create.source.path, &create.source.magnet) {
        (Some(path), _) => {
            // The bytes that were checked are the bytes that are used.
            let bytes = load(Path::new(path))?;
            let view = describe(Path::new(path), &bytes)?;
            (view.magnet, Some(bytes))
        }
        (None, Some(magnet)) => (magnet.clone(), None),
        (None, None) => return Err(err("invalid_request", "no torrent was given")),
    };
    let mut req = CreateDownloadRequest::new(url, create.destination_dir.trim());
    req.torrent = Some(TorrentRequest { torrent_file, files: create.files });
    req.queue = create.queue;
    req.category = create.category;
    req.start_immediately = create.start;
    req.policy.route = create.route;
    if let Some(p) = create.priority {
        req.priority = p;
    }
    Ok(state.0.create_download(req).await?)
}

/// Change which files of a torrent are downloaded.
#[tauri::command]
pub async fn set_torrent_files(state: State<'_, AppCore>, id: DownloadId, files: Vec<usize>) -> Result<(), BridgeError> {
    Ok(state.0.set_torrent_files(id, files).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The smallest real `.torrent`: one file, one piece.
    fn torrent_bytes() -> Vec<u8> {
        let mut v = b"d8:announce24:udp://tracker.example:804:infod6:lengthi4096e4:name5:a.bin12:piece lengthi16384e6:pieces20:".to_vec();
        v.extend_from_slice(&[7u8; 20]);
        v.extend_from_slice(b"ee");
        v
    }

    /// A directory per test: these run in parallel, and one deleting
    /// another's files is a failure with nothing to do with the code.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "voltget-shell-torrent-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }

    #[test]
    fn a_torrent_file_is_described_without_creating_anything() {
        let dir = scratch();
        let path = dir.0.join("one.torrent");
        std::fs::write(&path, torrent_bytes()).unwrap();

        let view = read(&path).unwrap();
        assert_eq!(view.name, "a.bin");
        assert_eq!(view.total_bytes, 4096);
        assert_eq!(view.files.len(), 1);
        assert_eq!(view.files[0].path, "a.bin");
        assert_eq!(view.info_hash.len(), 40);
        // The link the download will carry names the same torrent.
        assert!(view.magnet.starts_with(&format!("magnet:?xt=urn:btih:{}", view.info_hash)));
        assert!(view.magnet.contains("&dn=a.bin"));
    }

    #[test]
    fn a_file_that_is_not_a_torrent_is_refused_with_a_reason() {
        let dir = scratch();
        let path = dir.0.join("not.torrent");
        std::fs::write(&path, b"this is not bencode").unwrap();
        let e = read(&path).unwrap_err();
        assert_eq!(e.kind, "invalid_request");
        assert!(e.message.contains("could not be read"), "{}", e.message);

        // And one that does not exist at all fails as a file, not a torrent.
        assert_eq!(read(&dir.0.join("missing.torrent")).unwrap_err().kind, "io");
    }

    #[test]
    fn a_torrent_that_would_escape_its_folder_never_reaches_the_window() {
        let dir = scratch();
        let path = dir.0.join("hostile.torrent");
        // A multi-file torrent whose one file climbs out of the download folder.
        let mut v = b"d8:announce24:udp://tracker.example:804:infod5:filesld6:lengthi100e4:pathl2:..8:evil.exeeee4:name7:hostile12:piece lengthi16384e6:pieces20:".to_vec();
        v.extend_from_slice(&[7u8; 20]);
        v.extend_from_slice(b"ee");
        std::fs::write(&path, v).unwrap();

        let e = read(&path).unwrap_err();
        assert_eq!(e.kind, "invalid_request");
    }
}
