// SPDX-License-Identifier: AGPL-3.0-only
//! Previewing a media file while it downloads.
//!
//! What has arrived from the first byte on — the contiguous start of the
//! file, as the resume manifest records it — is copied into a private
//! preview file with the same extension, marked as from the Internet like
//! the finished file will be, and the shell opens that copy with the
//! default player. The download is not touched: its part file is only read.
//!
//! Only audio and video, by the file's own extension (never the category,
//! which a user can map to anything), and only for downloads that write one
//! file in order from its start: direct and FTP downloads. A stream
//! (HLS/DASH) is assembled from segments at the end, so it offers no
//! preview; the answer says so.
//!
//! **A torrent** arrives in pieces from anywhere, so its file on disk cannot
//! say where its start ends. Its preview is of its largest chosen media
//! file, and is read through the torrent engine, which serves only pieces it
//! has checked against the torrent's hashes and stops at the first that has
//! not arrived. Asked for too early, the engine fetches that file's first
//! [`TORRENT_PREVIEW_START`] before the rest of the torrent, one file at a
//! time (see `TorrentEngine::want_file_start`). The end of the file is not
//! fetched early: a preview is a copy of the start, so a player could not
//! use it. A Multi-WAN torrent is previewed the same way through libtorrent:
//! its start is asked for with piece deadlines, and only pieces that passed
//! their hash check are read back. A torrent is offered a preview only while
//! it runs: a paused one is not read.
//!
//! Whether a player can play a start depends on the format: MKV, WebM, MPEG
//! TS, MP3 and most audio can; an MP4 whose index sits at the end cannot
//! until the end has arrived. That is the player's to find out, and the UI
//! says it.
//!
//! Previews live in `state/preview`, one per download at most, and go when
//! the download finishes or is removed and whenever VoltGet starts.
//!
//! Asked for before enough of the start has arrived, a preview is refused,
//! and the download is asked to fetch the start first
//! ([`voltget_core::session::SessionHandle::want_prefix`]): its connections
//! share what is missing of the first [`MIN_PREVIEW_BYTES`] instead of one
//! of them fetching it at its share of the line, then go on as before. A
//! download nobody asks to preview is never touched.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{ApiResult, CoreApiError, DownloadId, DownloadState};

/// Extensions a preview is offered for.
pub const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mkv", "webm", "avi", "mov", "wmv", "flv", "mpg", "mpeg", "ts", "3gp", "mp3", "m4a", "aac", "flac", "wav", "ogg",
    "opus", "wma",
];
/// Less than this has arrived: nothing a player could show yet.
pub const MIN_PREVIEW_BYTES: u64 = 1024 * 1024;
/// The most a preview copies.
pub const MAX_PREVIEW_BYTES: u64 = 512 * 1024 * 1024;
/// How much of a torrent's file is fetched first once a preview is asked
/// for: the engine's own look-ahead for a stream, so a player has more than
/// the first second or two.
pub const TORRENT_PREVIEW_START: u64 = 32 * 1024 * 1024;

/// A preview ready to open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewFile {
    pub path: String,
    /// Bytes from the start of the file it holds.
    pub bytes: u64,
    /// Of how many, when the size is known.
    pub total: Option<u64>,
}

/// Whether a file of this name is media a preview can be offered for.
pub fn is_media_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| MEDIA_EXTENSIONS.iter().any(|m| m.eq_ignore_ascii_case(ext)))
}

/// The file a torrent's preview is of: its largest chosen file that is
/// media by its own extension, as (index, name, length).
pub(crate) fn torrent_media_file(t: &crate::torrent_job::TorrentJob) -> Option<(usize, String, u64)> {
    let info = t.info.as_ref()?;
    // A renamed file is offered by its name now and by the torrent's own
    // alike: a rename never makes something a player is handed.
    let name = |i: usize| t.path_of(i).and_then(|p| p.last().cloned());
    info.files
        .iter()
        .enumerate()
        .filter(|(i, f)| {
            t.files.as_ref().is_none_or(|s| s.contains(i)) && f.path.last().is_some_and(|n| is_media_name(n)) && name(*i).is_some_and(|n| is_media_name(&n))
        })
        .max_by_key(|(i, f)| (f.length, std::cmp::Reverse(*i)))
        .map(|(i, f)| (i, name(i).unwrap_or_default(), f.length))
}

/// The preview folder under the state folder.
pub(crate) fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("preview")
}

fn prefix_of(id: DownloadId) -> String {
    format!("{}-", id.0)
}

/// Delete a download's preview, or every preview when `id` is `None`.
pub(crate) fn clear(state_dir: &Path, id: Option<DownloadId>) {
    let Ok(entries) = std::fs::read_dir(dir(state_dir)) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if id.is_none_or(|id| name.starts_with(&prefix_of(id))) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Copy the first `len` bytes of `from` to a new `to`.
fn copy_start(from: &Path, to: &Path, len: u64) -> std::io::Result<u64> {
    let src = std::fs::OpenOptions::new().read(true).open(from)?;
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    let copied = std::io::copy(&mut src.take(len), &mut out)?;
    out.flush()?;
    Ok(copied)
}

impl crate::CoreState {
    /// Make a preview of what has arrived of `id` so far. See the module docs.
    pub async fn preview(&self, id: DownloadId) -> ApiResult<PreviewFile> {
        let (destination, url, referer, total, state, supported, range_capable, downloaded, session, torrent) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            let session = match inner.running.get(&id).map(|r| &r.handle) {
                Some(crate::StopHandle::Session(h)) => Some(h.clone()),
                _ => None,
            };
            let name = job.destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let torrent = job.torrent.as_ref().and_then(|t| torrent_media_file(t).map(|f| (t.info_hash, f)));
            let supported = job.request.media.is_none()
                && match &job.torrent {
                    Some(_) => torrent.is_some(),
                    None => is_media_name(&name),
                };
            (
                job.destination.clone(),
                job.request.url.clone(),
                job.request.referer.clone(),
                job.total_bytes,
                job.state,
                supported,
                job.range_capable,
                job.downloaded_bytes,
                session,
                torrent,
            )
        };
        if !supported {
            return Err(CoreApiError::InvalidRequest("this download cannot be previewed while it downloads".into()));
        }
        if state == DownloadState::Completed {
            return Err(CoreApiError::InvalidTransition { action: "preview", state });
        }
        if let Some((info_hash, (file, name, length))) = torrent {
            return self.preview_torrent(id, info_hash, file, &name, length, &url).await;
        }
        // The contiguous start on disk: the manifest's first range from
        // byte 0, with the written journal's newer ranges (this boot, this
        // download: what the running session has written, at most a tenth
        // of a second old), and what the running session says it has
        // written from byte 0 now. A download that is not segmented writes
        // in order, so all of its part file is the start.
        let staging = self.staging_of(id).await.map(|(_, s)| s).unwrap_or_default();
        let part = staging.part_path(&destination);
        let manifest = staging
            .resume_store(&destination)
            .load_with_written(voltget_core::resume::BootStamp::current())
            .await
            .ok()
            .flatten();
        let on_disk = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
        let start = match manifest {
            Some(m) => m.committed.iter().next().filter(|r| r.start == 0).map_or(0, |r| r.end),
            None if !range_capable => downloaded.min(on_disk),
            None => 0,
        }
        .max(session.as_ref().map_or(0, |h| h.written_prefix()))
        .min(on_disk)
        .min(MAX_PREVIEW_BYTES);
        if start < MIN_PREVIEW_BYTES {
            // Asked for: the start comes first from now on.
            if let Some(h) = &session {
                h.want_prefix(MIN_PREVIEW_BYTES);
            }
            return Err(CoreApiError::InvalidRequest("not enough has arrived from the start of the file to preview yet".into()));
        }
        let folder = dir(&self.config.state_dir);
        let name = destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "preview".into());
        let target = folder.join(format!("{}{}", prefix_of(id), name));
        let (url2, referer2, target2, part2, folder2, state_dir) = (url.clone(), referer.clone(), target.clone(), part.clone(), folder.clone(), self.config.state_dir.clone());
        let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<u64> {
            std::fs::create_dir_all(&folder2)?;
            // One preview per download: the last one asked for.
            clear(&state_dir, Some(id));
            let n = copy_start(&part2, &target2, start)?;
            // What a player is handed is marked as the finished file will be.
            if let Err(e) = voltget_core::motw::mark(&target2, Some(&url2), referer2.as_deref()) {
                tracing::debug!(error = %e, "a preview could not be marked as from the Internet");
            }
            Ok(n)
        })
        .await
        .map_err(|e| CoreApiError::Store(e.to_string()))?
        .map_err(|e| CoreApiError::Store(format!("the preview could not be made: {e}")))?;
        Ok(PreviewFile { path: target.to_string_lossy().into_owned(), bytes, total })
    }

    /// [`Self::preview`] for a torrent: file `file` of it, read through the
    /// engine. See the module docs.
    async fn preview_torrent(&self, id: DownloadId, info_hash: voltget_torrent::InfoHash, file: usize, name: &str, length: u64, url: &str) -> ApiResult<PreviewFile> {
        let engine = self.torrent.lock().await.clone();
        let Some((engine, handle)) = engine.and_then(|e| e.find(info_hash).map(|h| (e, h))) else {
            return Err(CoreApiError::InvalidRequest("this torrent is not running, so what it has cannot be read yet".into()));
        };
        let folder = dir(&self.config.state_dir);
        let target = folder.join(format!("{}{}", prefix_of(id), name));
        // Copied beside the last preview first, which a player may still have
        // open: that one is replaced only by a preview worth opening. The
        // name does not start with the download's prefix, and every preview
        // goes when VoltGet starts.
        let partial = folder.join(format!("~{}{}", prefix_of(id), name));
        tokio::fs::create_dir_all(&folder).await.map_err(|e| CoreApiError::Store(format!("the preview could not be made: {e}")))?;
        let _ = tokio::fs::remove_file(&partial).await;
        let copied = engine.copy_file_start(handle, file, &partial, MAX_PREVIEW_BYTES).await;
        let bytes = match copied {
            Ok(n) if n >= MIN_PREVIEW_BYTES => n,
            Ok(_) => {
                let _ = tokio::fs::remove_file(&partial).await;
                // Asked for: this file's start comes first from now on.
                if let Err(e) = engine.want_file_start(handle, file, TORRENT_PREVIEW_START).await {
                    tracing::debug!(error = %e, "a torrent's start could not be asked for first");
                }
                return Err(CoreApiError::InvalidRequest("not enough has arrived from the start of the file to preview yet".into()));
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(CoreApiError::InvalidRequest(e.to_string()));
            }
        };
        let (target2, url2, state_dir) = (target.clone(), url.to_string(), self.config.state_dir.clone());
        tokio::task::spawn_blocking(move || {
            // One preview per download: the last one asked for.
            clear(&state_dir, Some(id));
            std::fs::rename(&partial, &target2)?;
            // What a player is handed is marked as the finished file will be.
            if let Err(e) = voltget_core::motw::mark(&target2, Some(&url2), None) {
                tracing::debug!(error = %e, "a preview could not be marked as from the Internet");
            }
            Ok::<_, std::io::Error>(())
        })
        .await
        .map_err(|e| CoreApiError::Store(e.to_string()))?
        .map_err(|e| CoreApiError::Store(format!("the preview could not be made: {e}")))?;
        Ok(PreviewFile { path: target.to_string_lossy().into_owned(), bytes, total: Some(length) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_media_by_its_own_extension_is_offered() {
        assert!(is_media_name("film.MKV"));
        assert!(is_media_name("song.mp3"));
        for name in ["setup.exe", "film.mkv.exe", "archive.zip", "noext", "clip.mp4.part"] {
            assert!(!is_media_name(name), "{name}");
        }
    }

    #[test]
    fn a_torrents_preview_is_of_its_largest_chosen_media_file() {
        use voltget_torrent::{InfoHash, TorrentFile, TorrentInfo};
        let file = |path: &[&str], length: u64| TorrentFile { path: path.iter().map(|s| s.to_string()).collect(), length, pad: false };
        let files = vec![
            file(&["Extras", "big.iso"], 900),
            file(&["Season", "ep01.mkv"], 300),
            file(&["Season", "ep02.MKV"], 500),
            file(&["sample.mp4"], 50),
        ];
        let info = TorrentInfo {
            info_hash: InfoHash::V1([7; 20]),
            name: "Show".into(),
            total_bytes: files.iter().map(|f| f.length).sum(),
            files,
            piece_length: 16_384,
            trackers: Vec::new(),
            single_file: false,
            info_hash_v2: None,
            private: false,
            web_seeds: Vec::new(),
        };
        let job = |chosen: Option<Vec<usize>>| crate::torrent_job::TorrentJob::new(info.info_hash, Some(info.clone()), chosen);
        assert_eq!(torrent_media_file(&job(None)), Some((2, "ep02.MKV".into(), 500)), "media by extension, the largest");
        assert_eq!(torrent_media_file(&job(Some(vec![0, 1, 3]))), Some((1, "ep01.mkv".into(), 300)), "only a chosen file");
        assert_eq!(torrent_media_file(&job(Some(vec![0]))), None, "no chosen media, no preview");
        let unknown = crate::torrent_job::TorrentJob::new(info.info_hash, None, None);
        assert_eq!(torrent_media_file(&unknown), None, "a magnet still looking for its files has nothing to preview");
        // Renamed (S12 row 4): offered by its name now, and only when both
        // names are media.
        let mut renamed = job(None);
        renamed.renamed = vec![(2, vec!["Finale.mkv".into()])];
        assert_eq!(torrent_media_file(&renamed), Some((2, "Finale.mkv".into(), 500)), "by its name now");
        renamed.renamed = vec![(2, vec!["ep02.exe".into()])];
        assert_eq!(torrent_media_file(&renamed), Some((1, "ep01.mkv".into(), 300)), "renamed away from media: not offered");
        renamed.renamed = vec![(0, vec!["big.mkv".into()])];
        assert_eq!(torrent_media_file(&renamed), Some((2, "ep02.MKV".into(), 500)), "renamed into media: still not offered");
    }

    #[test]
    fn a_preview_copies_only_the_start_and_clearing_takes_only_its_own() {
        let d = std::env::temp_dir().join(format!("voltget-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(dir(&d)).unwrap();
        let src = d.join("part.bin");
        std::fs::write(&src, (0..10_000u32).map(|i| i as u8).collect::<Vec<_>>()).unwrap();
        let a = dir(&d).join("7-a.mkv");
        assert_eq!(copy_start(&src, &a, 4096).unwrap(), 4096);
        assert_eq!(std::fs::read(&a).unwrap(), (0..4096u32).map(|i| i as u8).collect::<Vec<_>>());
        assert!(copy_start(&src, &a, 10).is_err(), "never over an existing file");
        std::fs::write(dir(&d).join("70-b.mkv"), b"x").unwrap();
        clear(&d, Some(DownloadId(7)));
        assert!(!a.exists());
        assert!(dir(&d).join("70-b.mkv").exists(), "7- is not 70-");
        clear(&d, None);
        assert!(std::fs::read_dir(dir(&d)).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(d);
    }
}
