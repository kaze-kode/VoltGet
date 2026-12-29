// SPDX-License-Identifier: AGPL-3.0-only
//! Between a file getting its finished name and the list of downloads saying
//! so on disk (F03).
//!
//! The two are written by different hands: the engine names the file, the
//! Core saves its record. A stop in between used to leave a finished file
//! nobody knew of, and the download starting over beside it. So the engine
//! leaves its receipt, the resume state (a stream's working folder) that says
//! which file it published, and only the Core removes it, once the record is
//! on disk ([`JobRecord::receipt`]). What a start finds with a receipt and no
//! such record is completed from it: nothing is downloaded again.
//!
//! A list that cannot be saved (a full disk, a data folder that went away)
//! keeps every receipt, is tried again on its own, and is said to the user
//! (`CoreEvent::StoreFailing`).
//!
//! [`JobRecord::receipt`]: crate::JobRecord

use std::path::PathBuf;
use std::time::UNIX_EPOCH;

use crate::{media_dirs, owned, owns_its_file, staging, unix_now, CoreEvent, CoreState, DownloadId, DownloadState, JobRecord};

/// Removes what `job`'s receipt is kept in. Never a finished file.
pub(crate) async fn clear(state_dir: &std::path::Path, job: &JobRecord, receipt: &std::path::Path) {
    if job.request.media.is_some() {
        for dir in media_dirs(state_dir, job.staging.as_deref(), receipt) {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
        return;
    }
    let staged = staging::of(state_dir, job.id, job.staging.as_deref());
    if let Err(e) = staged.resume_store(receipt).clear().await {
        tracing::debug!(id = %job.id, error = %e, "a finished download's resume state could not be removed yet");
    }
    // Its folder in the data folder (the payload became the file).
    let (dir, id) = (state_dir.to_path_buf(), job.id);
    let _ = tokio::task::spawn_blocking(move || staging::drop_meta(&dir, id)).await;
}

impl CoreState {
    /// Download `id`'s completion has just been saved: its receipt goes.
    pub(crate) async fn settle_receipt(&self, id: DownloadId) {
        let Some(job) = self.inner.lock().await.jobs.get(&id).filter(|j| j.state == DownloadState::Completed).cloned() else { return };
        let Some(receipt) = job.receipt.clone() else { return };
        // The saved list got its name by a rename: that is on disk before
        // what it replaces is gone.
        let dir = self.config.state_dir.clone();
        let _ = tokio::task::spawn_blocking(move || voltget_core::disk::sync_dir(&dir)).await;
        clear(&self.config.state_dir, &job, &receipt).await;
        if let Some(job) = self.inner.lock().await.jobs.get_mut(&id).filter(|j| j.receipt.as_ref() == Some(&receipt)) {
            // Saved with the next change: clearing it twice changes nothing.
            job.receipt = None;
        }
        // Another program had the file open as it took its name (a scanner):
        // its part name is still there.
        if let Some(part) = job.staging.filter(|_| job.torrent.is_none()) {
            if tokio::fs::symlink_metadata(&part).await.is_ok() {
                self.leftovers.lock().unwrap().insert(id);
            }
        }
    }

    /// Finished downloads whose part name stayed in the staging folder: the
    /// finished file under a second name, which would keep its space after
    /// the user deletes it, or, finished on another volume, a second copy.
    /// Removed once nothing holds it. On the retry ticker; one the end of the
    /// app leaves goes at the next start ([`staging::sweep_orphans`]).
    pub(crate) async fn drop_leftovers(&self) {
        let ids: Vec<DownloadId> = self.leftovers.lock().unwrap().iter().copied().collect();
        for id in ids {
            let part = self.inner.lock().await.jobs.get(&id).filter(|j| j.state == DownloadState::Completed && !j.superseded).and_then(|j| j.staging.clone());
            let gone = match part {
                None => true,
                Some(part) => {
                    let (state_dir, at) = (self.config.state_dir.clone(), part.clone());
                    if !tokio::task::spawn_blocking(move || staging::may_remove_in(&state_dir, &at)).await.unwrap_or(false) {
                        true
                    } else {
                        // Under the list's lock: started again, the download
                        // makes its new part under this name.
                        let inner = self.inner.lock().await;
                        let finished = inner.jobs.get(&id).is_some_and(|j| j.state == DownloadState::Completed && j.staging.as_ref() == Some(&part));
                        !finished || std::fs::remove_file(&part).map_or_else(|e| e.kind() == std::io::ErrorKind::NotFound, |()| true)
                    }
                }
            };
            if gone {
                self.leftovers.lock().unwrap().remove(&id);
            }
        }
    }

    /// The list could not be saved: try again, and then clear the receipts
    /// that waited for it, whichever save it was that succeeded. On the retry
    /// ticker.
    pub(crate) async fn save_again(&self) {
        if !self.store.try_again_now() && !self.store.caught_up() {
            return;
        }
        // Read before the save, so that it holds every one of them.
        let waiting = self.waiting_receipts().await;
        if self.persist().await.is_ok() {
            self.settle_receipts(waiting).await;
        }
    }

    /// The finished downloads that still have their receipt.
    async fn waiting_receipts(&self) -> Vec<DownloadId> {
        let inner = self.inner.lock().await;
        inner.jobs.values().filter(|j| j.receipt.is_some() && j.state == DownloadState::Completed).map(|j| j.id).collect()
    }

    /// The receipts of downloads whose record is on disk.
    async fn settle_receipts(&self, saved: Vec<DownloadId>) {
        for id in saved {
            self.settle_receipt(id).await;
        }
    }

    /// At start: complete the downloads whose file was published before the
    /// last run could save that they were. Their receipts are in their own
    /// folders in the data folder, so nothing on a slow or missing drive is
    /// asked but for the file itself. One whose file is on a network folder
    /// that did not answer (`silent`) is found when its download starts again.
    ///
    /// A stream's is found by its next run (`media_job`), and one kept beside
    /// its destination by its session.
    pub(crate) async fn adopt_published(&self, silent: &std::collections::HashSet<PathBuf>) {
        // Records read back as completed were on disk.
        self.settle_receipts(self.waiting_receipts().await).await;
        let candidates: Vec<(DownloadId, PathBuf, PathBuf)> = {
            let inner = self.inner.lock().await;
            let unfinished = inner.jobs.values().filter(|j| !matches!(j.state, DownloadState::Completed | DownloadState::Cancelled) && !j.superseded);
            unfinished
                .filter(|j| j.torrent.is_none() && j.request.torrent.is_none() && j.request.media.is_none())
                .filter(|j| !crate::far_disk::on_any(silent, &j.destination))
                .filter_map(|j| Some((j.id, j.destination.clone(), j.staging.clone()?)))
                .collect()
        };
        let mut adopted = Vec::new();
        for (id, destination, payload) in candidates {
            let staged = staging::of(&self.config.state_dir, id, Some(&payload));
            let Some((path, len)) = voltget_core::session::published_file(&staged, &destination).await else { continue };
            tracing::info!(%id, "a download was finished before the last stop could be written down; its file is taken as it is");
            crate::mark_finished(&self.inner, id, Some(path.clone())).await;
            let at = path.clone();
            let (made, finished) = tokio::task::spawn_blocking(move || {
                let when = std::fs::metadata(&at).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs());
                (owned::record_file(&at), when)
            })
            .await
            .unwrap_or_default();
            let mut inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get_mut(&id) else { continue };
            job.state = DownloadState::Completed;
            job.receipt = Some(std::mem::replace(&mut job.destination, path.clone()));
            owns_its_file(job);
            job.owned = made;
            job.total_bytes = Some(len);
            job.downloaded_bytes = len;
            job.speed_bps = 0;
            job.completed_at_unix = Some(finished.filter(|t| *t <= unix_now()).unwrap_or_else(unix_now));
            job.post_pending = true;
            job.wanted = false;
            job.waiting = None;
            job.retry = None;
            job.error = None;
            adopted.push((id, path));
        }
        if adopted.is_empty() {
            return;
        }
        let saved = self.persist().await;
        let ids = adopted.iter().map(|(id, _)| *id).collect();
        for (id, path) in adopted {
            self.emit(CoreEvent::DownloadStateChanged { id, state: DownloadState::Completed, reason: None });
            self.emit(CoreEvent::DownloadCompleted { id, path: path.to_string_lossy().into_owned(), sha256: None });
        }
        if saved.is_ok() {
            self.settle_receipts(ids).await;
        }
    }
}
