// SPDX-License-Identifier: AGPL-3.0-only
//! Moving a torrent's data to another folder (Torrent program S11 row 9).
//!
//! VoltGet moves the files itself, with the torrent out of the engine, rather
//! than letting libtorrent move them while it runs: the move is then one
//! journaled operation that can be finished from where it stopped — after a
//! crash, a file another program held open, a full disk — and never leaves
//! the torrent reading from two places.
//!
//! **The rules.** Nothing at the destination is ever replaced: a move is
//! refused before it starts if anything is already where a file would go. A
//! file on the same volume is renamed (atomic). A file going to another
//! volume is copied to a temporary name beside its destination, forced to the
//! disk, given its original modification time, and renamed into place; only
//! then is the original removed. So at every moment each file is whole in at
//! least one of the two places, and a file under its final name at the
//! destination is always complete.
//!
//! **Finishing.** The journal (`MoveJournal`, kept with the job) says from
//! where to where. Running the move again with it is safe at any point: a file
//! already at the destination whose original is gone is done; one at both
//! (a copy whose original was not yet removed) has its original removed when
//! the two hold the same, byte for byte, and stops the move when they do not
//! (someone else's file: both are kept); one only at the origin is moved; one in neither
//! place (never downloaded, not chosen) is skipped. Moving back (cancelling)
//! is the same operation with the two places swapped.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A move in progress, kept with the job until it has finished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveJournal {
    /// The engine's folder the files were in (the torrent's own folder, or
    /// the folder a single-file torrent's file sits in).
    pub from: PathBuf,
    /// The engine's folder they are going to.
    pub to: PathBuf,
    /// The job's destination before and after (the torrent's folder, or its
    /// one file).
    pub destination_from: PathBuf,
    pub destination_to: PathBuf,
}

/// Why a move stopped. Whatever was already moved stays moved; running the
/// move again (or back) finishes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveError {
    /// Something is already where a file would go (checked before anything
    /// moves): nothing was moved.
    Occupied(PathBuf),
    /// A file is at both places and they differ: both are kept.
    Conflict(PathBuf),
    /// A file is held open by another program (or access was refused).
    InUse(PathBuf),
    /// The disk is full, or another I/O error.
    Io(PathBuf, String),
}

impl std::fmt::Display for MoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Occupied(p) => write!(f, "something is already at {}; nothing was moved", p.display()),
            Self::Conflict(p) => write!(f, "{} is in both places and they differ; both were kept", p.display()),
            Self::InUse(p) => write!(f, "{} is in use by another program; close it and move again", p.display()),
            Self::Io(p, e) => write!(f, "{} could not be moved: {e}", p.display()),
        }
    }
}

/// Where a test may stop a move dead, as a crash would (the hook returns
/// `true` to stop there).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Point {
    /// File `n` was copied to its temporary name (not yet renamed).
    Copied(usize),
    /// File `n` is complete at the destination; its original still exists.
    Placed(usize),
    /// File `n` is done (its original removed or renamed away).
    Done(usize),
}

/// How files are moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Rename where the system can (same volume), copy where it cannot.
    #[default]
    Auto,
    /// Always copy, as to another volume (tests of the copy path).
    Copy,
}

/// The temporary name a copy is made under, beside its destination.
pub fn temp_of(dst: &Path) -> PathBuf {
    let mut name = dst.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".vgmove");
    dst.with_file_name(name)
}

/// Refuse a move that would replace anything: none of `files` (relative to
/// the folders) may exist at the destination, nor `occupied_check` (the
/// torrent's own folder or file at its new place) — except as left by an
/// earlier attempt of this same move (`resuming`).
pub fn check(to: &Path, files: &[PathBuf], occupied_check: &Path, resuming: bool) -> Result<(), MoveError> {
    if resuming {
        return Ok(());
    }
    if occupied_check.exists() {
        return Err(MoveError::Occupied(occupied_check.to_path_buf()));
    }
    for f in files {
        let dst = to.join(f);
        if dst.exists() || temp_of(&dst).exists() {
            return Err(MoveError::Occupied(dst));
        }
    }
    Ok(())
}

/// Move `files` (relative paths) from `from` to `to`, finishing whatever an
/// earlier attempt left. `stop` is the test hook. Returns how many files were
/// at the origin and are now at the destination.
pub fn run(from: &Path, to: &Path, files: &[PathBuf], mode: Mode, stop: &dyn Fn(Point) -> bool) -> Result<usize, MoveError> {
    let mut moved = 0;
    for (n, rel) in files.iter().enumerate() {
        let src = from.join(rel);
        let dst = to.join(rel);
        let tmp = temp_of(&dst);
        let io = |e: std::io::Error, p: &Path| classify(e, p);
        // On a disk that cannot rename without replacing, an earlier attempt
        // cut off while it gave a file its name left only the name, reserved
        // (A-14): at the new place, or, moving back, at the one it leaves. No
        // one's file.
        for (part, name) in [(&src, &dst), (&tmp, &dst), (&dst, &src), (&temp_of(&src), &src)] {
            if voltget_core::partial::reserved_for(part, name) {
                std::fs::remove_file(name).map_err(|e| io(e, name))?;
            }
        }
        let src_len = std::fs::metadata(&src).ok().map(|m| m.len());
        let dst_len = std::fs::metadata(&dst).ok().map(|m| m.len());
        match (src_len, dst_len) {
            // Done before.
            (None, Some(_)) => continue,
            // In neither place: never downloaded, or not chosen.
            (None, None) => {
                let _ = std::fs::remove_file(&tmp);
                continue;
            }
            // A copy placed whose original was not yet removed: it holds the
            // same (only a whole copy is ever renamed into place). Anything
            // else, of the same length too, is not ours to decide.
            (Some(a), Some(b)) => {
                if a != b || !same_contents(&src, &dst).map_err(|e| io(e, &dst))? {
                    return Err(MoveError::Conflict(dst));
                }
                std::fs::remove_file(&src).map_err(|e| io(e, &src))?;
                moved += 1;
                if stop(Point::Done(n)) {
                    return Ok(moved);
                }
                continue;
            }
            (Some(_), None) => {}
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io(e, parent))?;
        }
        // A temporary copy left by an earlier attempt is incomplete: thrown away.
        match std::fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(e, &tmp)),
        }
        // Never over a file that appeared since the check (O-TOR-D6):
        // `std::fs::rename` replaces one on Windows.
        let renamed = mode == Mode::Auto && match voltget_core::partial::rename_no_replace(&src, &dst) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(MoveError::Conflict(dst)),
            // Another volume: copied instead.
            Err(e) if voltget_core::partial::crosses_volumes(&e) => false,
            Err(e) => return Err(io(e, &src)),
        };
        if !renamed {
            if let Err(e) = copy_whole(&src, &tmp) {
                let _ = std::fs::remove_file(&tmp);
                return Err(io(e, &src));
            }
            if stop(Point::Copied(n)) {
                return Ok(moved);
            }
            match voltget_core::partial::rename_no_replace(&tmp, &dst) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(MoveError::Conflict(dst));
                }
                Err(e) => return Err(io(e, &dst)),
            }
            if stop(Point::Placed(n)) {
                return Ok(moved);
            }
            std::fs::remove_file(&src).map_err(|e| io(e, &src))?;
        }
        moved += 1;
        if stop(Point::Done(n)) {
            return Ok(moved);
        }
    }
    Ok(moved)
}

/// Whether two files hold the same, byte for byte.
fn same_contents(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::{BufRead, BufReader};
    let open = |p: &Path| Ok::<_, std::io::Error>(BufReader::with_capacity(1024 * 1024, std::fs::File::open(p)?));
    let (mut a, mut b) = (open(a)?, open(b)?);
    loop {
        let (x, y) = (a.fill_buf()?, b.fill_buf()?);
        let n = x.len().min(y.len());
        if n == 0 {
            return Ok(x.len() == y.len());
        }
        if x[..n] != y[..n] {
            return Ok(false);
        }
        a.consume(n);
        b.consume(n);
    }
}

/// Copy `src` to `tmp`: every byte, forced to the disk, with the original's
/// modification time (so what VoltGet knew of the file still describes it).
fn copy_whole(src: &Path, tmp: &Path) -> std::io::Result<()> {
    let modified = std::fs::metadata(src)?.modified()?;
    {
        let mut from = std::fs::File::open(src)?;
        let mut to = std::fs::File::create(tmp)?;
        std::io::copy(&mut from, &mut to)?;
        to.sync_all()?;
    }
    let f = std::fs::OpenOptions::new().write(true).open(tmp)?;
    f.set_modified(modified)?;
    f.sync_all()
}

fn classify(e: std::io::Error, p: &Path) -> MoveError {
    // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33).
    // The same numbers on Linux are a failing disk and two errors no file call
    // gives; what is in use there is a mount point or a program running.
    let in_use = if cfg!(windows) {
        matches!(e.raw_os_error(), Some(5 | 32 | 33))
    } else {
        matches!(e.kind(), std::io::ErrorKind::ResourceBusy | std::io::ErrorKind::ExecutableFileBusy)
    };
    if in_use {
        MoveError::InUse(p.to_path_buf())
    } else {
        MoveError::Io(p.to_path_buf(), e.to_string())
    }
}

/// Remove the folders a move left empty under `root` (the torrent's own
/// folder at its old place), deepest first; never a folder with anything in
/// it, and nothing outside `root`.
pub fn remove_empty_dirs(root: &Path, files: &[PathBuf], remove_root: bool) {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for f in files {
        let mut d = f.parent();
        while let Some(x) = d.filter(|x| !x.as_os_str().is_empty()) {
            let full = root.join(x);
            if !dirs.contains(&full) {
                dirs.push(full);
            }
            d = x.parent();
        }
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for d in dirs {
        let _ = std::fs::remove_dir(&d);
    }
    if remove_root {
        let _ = std::fs::remove_dir(root);
    }
}

// ---- The Core's side: stop, journal, move, carry what was verified, restart ----

use std::sync::Arc;

use crate::torrent_job;
use crate::{ApiResult, CoreApiError, CoreEvent, CoreState, DownloadId};

/// The test hook, as the Core runs it (on a blocking thread).
type Stop = Arc<dyn Fn(Point) -> bool + Send + Sync>;

#[cfg(feature = "test-support")]
static MOVE_STEP_DELAY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tests only: hold each step of every move this long, so a test can stop
/// one while it runs.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn slow_moves_for_test(ms: u64) {
    MOVE_STEP_DELAY_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

/// Every file of the torrent, relative to the engine's folder: its real
/// files, and libtorrent's part file (pieces of files not chosen) if any.
fn files_of(info: &voltget_torrent::TorrentInfo, renamed: &[(usize, Vec<String>)], at: &Path) -> Vec<PathBuf> {
    let mut rel: Vec<PathBuf> = info
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.pad)
        .map(|(i, f)| renamed.iter().find(|(r, _)| *r == i).map_or(&f.path, |(_, p)| p).iter().collect())
        .collect();
    for part in crate::owned::part_files(info) {
        let part = PathBuf::from(part);
        if at.join(&part).exists() {
            rel.push(part);
        }
    }
    rel
}

impl CoreState {
    /// Move a torrent's data into another folder: a folder torrent's folder,
    /// or a one-file torrent's file, goes there as it is. The torrent stops
    /// while its files move (running or seeding, it carries on afterwards),
    /// nothing at the destination is ever replaced (refused before anything
    /// moves), and what it verified comes along. A move that stops part-way
    /// (a file in use, a full disk, VoltGet closing) is finished before the
    /// torrent runs again, or moved back with [`Self::cancel_torrent_move`].
    ///
    /// The user can stop it while it runs ([`Self::cancel_torrent_move`],
    /// GUI-059): it stops between files, and is moved back.
    pub async fn move_torrent_data(&self, id: DownloadId, folder: String) -> ApiResult<()> {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.torrent_move_stops.lock().unwrap_or_else(|e| e.into_inner()).insert(id, flag.clone());
        let stop = flag.clone();
        let moved = self
            .move_with(
                id,
                folder,
                Mode::Auto,
                Arc::new(move |_| {
                    #[cfg(feature = "test-support")]
                    {
                        let ms = MOVE_STEP_DELAY_MS.load(std::sync::atomic::Ordering::Relaxed);
                        if ms > 0 {
                            std::thread::sleep(std::time::Duration::from_millis(ms));
                        }
                    }
                    stop.load(std::sync::atomic::Ordering::Relaxed)
                }),
            )
            .await;
        self.torrent_move_stops.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        match moved {
            Ok(true) => Ok(()),
            // Stopped by the user: their cancel moves it back.
            Ok(false) => Err(CoreApiError::InvalidRequest("the move was cancelled; its data goes back where it was".into())),
            Err(e) => Err(e),
        }
    }

    /// [`Self::move_torrent_data`] in a chosen mode, stopped dead at `stop_at`
    /// (as a crash would leave it): returns whether it finished.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn move_torrent_data_for_test(&self, id: DownloadId, folder: String, mode: Mode, stop_at: Option<Point>) -> ApiResult<bool> {
        self.move_with(id, folder, mode, Arc::new(move |p| Some(p) == stop_at)).await
    }

    async fn move_with(&self, id: DownloadId, folder: String, mode: Mode, stop: Stop) -> ApiResult<bool> {
        // A rename VoltGet did not see finish is settled first.
        self.settle_torrent_rename(id).await?;
        let to_parent = PathBuf::from(folder.trim());
        if !to_parent.is_absolute() {
            return Err(CoreApiError::InvalidRequest("choose a whole folder path to move the data to".into()));
        }
        let (info, journal, hash) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if crate::torrent_secrets::is_lost(job) {
                return Err(CoreApiError::InvalidRequest(crate::torrent_secrets::LOST.into()));
            }
            let t = job.torrent.as_ref().ok_or_else(|| CoreApiError::InvalidRequest("only a torrent's data can be moved this way".into()))?;
            if t.moving.is_some() {
                return Err(CoreApiError::InvalidRequest("an earlier move of this torrent is not finished: finish it or move it back first".into()));
            }
            let info = t.info.clone().ok_or_else(|| CoreApiError::InvalidRequest("this torrent's details have not arrived yet".into()))?;
            let destination_from = job.destination.clone();
            let destination_to = if info.single_file {
                torrent_job::destination_for(&to_parent, &info)
            } else {
                to_parent.join(destination_from.file_name().ok_or_else(|| CoreApiError::InvalidRequest("this torrent has no folder to move".into()))?)
            };
            let from = torrent_job::output_dir_for(&destination_from, &info);
            let to = torrent_job::output_dir_for(&destination_to, &info);
            if from == to {
                return Err(CoreApiError::InvalidRequest("the data is already in that folder".into()));
            }
            if !info.single_file && (destination_to.starts_with(&destination_from) || destination_from.starts_with(&destination_to)) {
                return Err(CoreApiError::InvalidRequest("a torrent's folder cannot be moved into itself".into()));
            }
            (info, MoveJournal { from, to, destination_from, destination_to }, t.info_hash)
        };
        let renamed = self.renamed_of(id).await;
        let rel = files_of(&info, &renamed, &journal.from);
        check(&journal.to, &rel, &journal.destination_to, false).map_err(|e| CoreApiError::InvalidRequest(e.to_string()))?;

        // Stopped while its files move: running, it is paused; seeding, its
        // seeding stops. Both carry on afterwards.
        let (was_running, seeding) = {
            let inner = self.inner.lock().await;
            let seeding = if inner.seeding.contains_key(&id) { inner.jobs.get(&id).and_then(|j| j.torrent.as_ref()).and_then(|t| t.seeding) } else { None };
            (inner.running.contains_key(&id), seeding)
        };
        if was_running {
            self.pause(id).await?;
        }
        if seeding.is_some() {
            self.stop_seeding(id).await?;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let busy = {
                let inner = self.inner.lock().await;
                inner.running.contains_key(&id) || inner.seeding.contains_key(&id)
            };
            if !busy {
                break;
            }
            if std::time::Instant::now() > deadline {
                return Err(CoreApiError::InvalidRequest("the torrent did not stop; nothing was moved".into()));
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Out of the engine (what it verified is kept), so nothing touches the
        // files while they move.
        let engine = self.torrent_engine().await?;
        if let Some(handle) = engine.find(hash) {
            let _ = engine.hold(handle).await;
            engine.remove(handle, false).await.map_err(|e| CoreApiError::Engine(e.to_string()))?;
        }
        {
            let mut inner = self.inner.lock().await;
            if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                t.moving = Some(journal.clone());
            }
        }
        self.persist().await?;
        let finished = self.finish_move(id, &journal, &info, mode, stop).await?;
        if finished {
            if was_running {
                self.resume(id).await?;
            }
            if let Some(until) = seeding {
                if let Some(t) = self.inner.lock().await.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                    t.seeding = Some(until);
                }
                self.begin_seeding(id, until).await?;
            }
        }
        Ok(finished)
    }

    /// Run (or finish) the journaled move, then make it the job's: the
    /// destination is the new one, what was verified is carried, the journal
    /// is cleared. Returns false when the test hook stopped it.
    async fn finish_move(&self, id: DownloadId, journal: &MoveJournal, info: &voltget_torrent::TorrentInfo, mode: Mode, stop: Stop) -> ApiResult<bool> {
        let renamed = self.renamed_of(id).await;
        let rel = files_of(info, &renamed, &journal.from).into_iter().chain(files_of(info, &renamed, &journal.to)).fold(Vec::new(), |mut v: Vec<PathBuf>, p| {
            if !v.contains(&p) {
                v.push(p);
            }
            v
        });
        let ours = self.ours_before_move(id, info, &journal.from, &journal.to).await;
        let (from, to, r) = (journal.from.clone(), journal.to.clone(), rel.clone());
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = stopped.clone();
        let result = tokio::task::spawn_blocking(move || {
            run(&from, &to, &r, mode, &|p| {
                let s = stop(p);
                if s {
                    seen.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                s
            })
        })
        .await
        .map_err(|e| CoreApiError::Store(e.to_string()))?;
        if result.is_err() || stopped.load(std::sync::atomic::Ordering::Relaxed) {
            self.note_moved(id, &ours, &journal.from, &journal.to).await;
        }
        if let Err(e) = result {
            tracing::warn!(%id, "a torrent's data move stopped part-way; it is finished before the torrent runs again");
            return Err(CoreApiError::Store(format!("the torrent's data could not all be moved: {e}. What moved stays moved; move it again (or back) to finish")));
        }
        if stopped.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(false);
        }
        remove_empty_dirs(&journal.from, &rel, !info.single_file);
        let engine = self.torrent_engine().await?;
        let carried = engine.relocate(info, &renamed, &journal.from, &journal.to);
        let ours = self.ours_after_move(id, ours, &journal.from, &journal.to).await;
        {
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.destination = journal.destination_to.clone();
                job.owned = ours;
                if let Some(t) = job.torrent.as_mut() {
                    t.moving = None;
                }
            }
        }
        self.persist().await?;
        tracing::info!(%id, carried, "a torrent's data was moved");
        let state = self.inner.lock().await.jobs.get(&id).map(|j| j.state);
        if let Some(state) = state {
            self.emit(CoreEvent::DownloadStateChanged { id, state, reason: Some("its data was moved".into()) });
        }
        Ok(true)
    }

    /// Which of torrent `id`'s files, about to be moved from `from` to `to`,
    /// are its own (`owned`): asked while they are still where they were.
    async fn ours_before_move(&self, id: DownloadId, info: &voltget_torrent::TorrentInfo, from: &Path, to: &Path) -> Vec<(usize, PathBuf)> {
        let (paths, owned) = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return Vec::new() };
            let Some(t) = job.torrent.as_ref() else { return Vec::new() };
            let paths: Vec<(usize, PathBuf)> =
                (0..info.files.len()).filter(|i| !info.files[*i].pad).filter_map(|i| Some((i, t.path_of(i)?.iter().collect()))).collect();
            (paths, job.owned.clone())
        };
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        tokio::task::spawn_blocking(move || crate::owned::before_move(&owned, &paths, &from, &to)).await.unwrap_or_default()
    }

    /// Those files, written down again at `to`: on another volume each is a
    /// new file.
    async fn ours_after_move(&self, id: DownloadId, ours: Vec<(usize, PathBuf)>, from: &Path, to: &Path) -> Vec<crate::owned::OwnedFile> {
        let (finished, part_way) = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return Vec::new() };
            // Unticked before it was whole: a part of a file stays one.
            let part_way: Vec<usize> = job.owned.iter().filter(|o| o.file.growing).filter_map(|o| o.index).collect();
            (job.state == crate::DownloadState::Completed, part_way)
        };
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        tokio::task::spawn_blocking(move || crate::owned::moved(&ours, &from, &to, finished, &part_way)).await.unwrap_or_default()
    }

    /// A move stopped part-way: what it has put at `to` is written down now,
    /// so that finishing it later still knows those files.
    async fn note_moved(&self, id: DownloadId, ours: &[(usize, PathBuf)], from: &Path, to: &Path) {
        let there = self.ours_after_move(id, ours.to_vec(), from, to).await;
        if there.is_empty() {
            return;
        }
        if let Some(job) = self.inner.lock().await.jobs.get_mut(&id) {
            crate::owned::merge(&mut job.owned, there);
        }
        let _ = self.persist().await;
    }

    /// Finish a move a torrent was left in (VoltGet closed, a file was in use)
    /// before it runs or seeds: nothing ever reads it from two places.
    pub(crate) async fn settle_torrent_move(&self, id: DownloadId) -> ApiResult<()> {
        let pending = {
            let inner = self.inner.lock().await;
            inner.jobs.get(&id).and_then(|j| j.torrent.as_ref()).and_then(|t| Some((t.moving.clone()?, t.info.clone()?)))
        };
        match pending {
            Some((journal, info)) => self.finish_move(id, &journal, &info, Mode::Auto, Arc::new(|_| false)).await.map(|_| ()),
            None => Ok(()),
        }
    }

    /// Move back a move that did not finish: every file returns to where it
    /// was, and the torrent is as before the move.
    pub async fn cancel_torrent_move(&self, id: DownloadId) -> ApiResult<()> {
        // A move still running is stopped first (between files), then moved
        // back like one a crash left (GUI-059).
        let running = self.torrent_move_stops.lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned();
        if let Some(flag) = running {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            while self.torrent_move_stops.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&id) {
                if std::time::Instant::now() > deadline {
                    return Err(CoreApiError::InvalidRequest("the move did not stop in time; try again".into()));
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        }
        let (journal, info) = {
            let inner = self.inner.lock().await;
            let t = inner.jobs.get(&id).and_then(|j| j.torrent.as_ref()).ok_or(CoreApiError::UnknownDownload(id))?;
            (t.moving.clone().ok_or_else(|| CoreApiError::InvalidRequest("this torrent is not being moved".into()))?, t.info.clone().ok_or(CoreApiError::UnknownDownload(id))?)
        };
        let renamed = self.renamed_of(id).await;
        let rel = files_of(&info, &renamed, &journal.to).into_iter().chain(files_of(&info, &renamed, &journal.from)).fold(Vec::new(), |mut v: Vec<PathBuf>, p| {
            if !v.contains(&p) {
                v.push(p);
            }
            v
        });
        let ours = self.ours_before_move(id, &info, &journal.to, &journal.from).await;
        let (from, to, r) = (journal.to.clone(), journal.from.clone(), rel.clone());
        let back = tokio::task::spawn_blocking(move || run(&from, &to, &r, Mode::Auto, &|_| false)).await.map_err(|e| CoreApiError::Store(e.to_string()))?;
        if let Err(e) = back {
            self.note_moved(id, &ours, &journal.to, &journal.from).await;
            return Err(CoreApiError::Store(format!("the torrent's data could not all be moved back: {e}")));
        }
        remove_empty_dirs(&journal.to, &rel, !info.single_file);
        let ours = self.ours_after_move(id, ours, &journal.to, &journal.from).await;
        {
            let mut inner = self.inner.lock().await;
            if let Some(job) = inner.jobs.get_mut(&id) {
                job.destination = journal.destination_from.clone();
                job.owned = ours;
                if let Some(t) = job.torrent.as_mut() {
                    t.moving = None;
                }
            }
        }
        // What was kept described the files at their old place: still true.
        self.persist().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("voltget-tmove-unit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn files() -> Vec<(PathBuf, Vec<u8>)> {
        vec![
            (PathBuf::from("a.bin"), (0..70_001u32).map(|i| i as u8).collect()),
            (PathBuf::from("sub").join("b.bin"), (0..33_333u32).map(|i| (i * 7) as u8).collect()),
            (PathBuf::from("sub").join("deeper").join("c.bin"), vec![9u8; 1234]),
            (PathBuf::from("never.bin"), Vec::new()),
        ]
    }

    /// The torrent's folder `from` with every file but `never.bin`.
    fn lay_out(from: &Path) -> Vec<PathBuf> {
        for (rel, data) in files() {
            if rel == Path::new("never.bin") {
                continue;
            }
            let p = from.join(&rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, data).unwrap();
        }
        files().into_iter().map(|(r, _)| r).collect()
    }

    fn assert_all_at(root: &Path, other: &Path) {
        for (rel, data) in files() {
            if rel == Path::new("never.bin") {
                assert!(!root.join(&rel).exists() && !other.join(&rel).exists());
                continue;
            }
            assert_eq!(std::fs::read(root.join(&rel)).unwrap(), data, "{}", rel.display());
            assert!(!other.join(&rel).exists(), "{} left behind", rel.display());
            assert!(!temp_of(&root.join(&rel)).exists());
        }
    }

    #[test]
    fn a_move_renames_or_copies_every_file_and_keeps_its_time() {
        for mode in [Mode::Auto, Mode::Copy] {
            let d = scratch(&format!("{mode:?}"));
            let (from, to) = (d.0.join("old").join("Pack"), d.0.join("new").join("Pack"));
            let rel = lay_out(&from);
            let before = std::fs::metadata(from.join("a.bin")).unwrap().modified().unwrap();
            check(&to, &rel, &to, false).unwrap();
            assert_eq!(run(&from, &to, &rel, mode, &|_| false).unwrap(), 3);
            remove_empty_dirs(&from, &rel, true);
            assert_all_at(&to, &from);
            assert!(!from.exists(), "{mode:?}: the old folder is gone once empty");
            let after = std::fs::metadata(to.join("a.bin")).unwrap().modified().unwrap();
            assert_eq!(before, after, "{mode:?}: the modification time is kept");
        }
    }

    /// To another file system: a rename is refused there, so every file is
    /// copied and keeps its time. (Windows' number for that refusal was the
    /// only one known, so on Linux the move failed.)
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_move_to_another_file_system_copies_every_file() {
        use std::os::unix::fs::MetadataExt;
        let d = scratch("xdev");
        let shm = Path::new("/dev/shm");
        let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
        if dev(shm).is_none() || dev(shm) == dev(&d.0) {
            eprintln!("skipped: /dev/shm is not another file system here");
            return;
        }
        let other = Dir(shm.join(format!("voltget-move-{}", std::process::id())));
        std::fs::create_dir_all(&other.0).unwrap();
        let from = d.0.join("old");
        let rel = lay_out(&from);
        let to = other.0.join("new");
        assert_eq!(run(&from, &to, &rel, Mode::Auto, &|_| false), Ok(3));
        assert_all_at(&to, &from);
    }

    #[test]
    fn nothing_at_the_destination_is_ever_replaced() {
        let d = scratch("occupied");
        let (from, to) = (d.0.join("old").join("Pack"), d.0.join("new").join("Pack"));
        let rel = lay_out(&from);
        std::fs::create_dir_all(to.join("sub")).unwrap();
        std::fs::write(to.join("sub").join("b.bin"), b"somebody else's").unwrap();
        assert_eq!(check(&to, &rel, &d.0.join("new").join("Other"), false), Err(MoveError::Occupied(to.join("sub").join("b.bin"))));
        assert_eq!(check(&to, &rel, &to, false), Err(MoveError::Occupied(to.clone())), "the folder itself");
        // Even run without the check, a file in the way of one at both places
        // that differs is never removed or replaced.
        std::fs::remove_file(to.join("sub").join("b.bin")).unwrap();
        std::fs::write(to.join("a.bin"), b"different").unwrap();
        assert_eq!(run(&from, &to, &rel, Mode::Auto, &|_| false), Err(MoveError::Conflict(to.join("a.bin"))));
        assert_eq!(std::fs::read(to.join("a.bin")).unwrap(), b"different");
        assert_eq!(std::fs::read(from.join("a.bin")).unwrap().len(), 70_001, "both kept");
    }

    /// A-02: a file at both places is the copy this move made only when it
    /// holds the same. One that is as long and holds something else is a
    /// person's, put there since: both are kept, whichever way it goes.
    #[test]
    fn a_file_as_long_as_the_torrents_at_its_new_place_is_not_taken_for_its_copy() {
        let d = scratch("as-long");
        let (from, to) = (d.0.join("old").join("Pack"), d.0.join("new").join("Pack"));
        let rel = lay_out(&from);
        let ours = std::fs::read(from.join("a.bin")).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(to.join("a.bin"), vec![7u8; ours.len()]).unwrap();
        for (one, other) in [(&from, &to), (&to, &from)] {
            assert_eq!(run(one, other, &rel, Mode::Auto, &|_| false), Err(MoveError::Conflict(other.join("a.bin"))));
            assert!(std::fs::read(from.join("a.bin")).unwrap() == ours, "the torrent's file was removed for a person's");
            assert!(std::fs::read(to.join("a.bin")).unwrap() == vec![7u8; ours.len()], "a person's file was removed");
        }
    }

    /// A-14: some disks cannot rename without replacing, so the name is
    /// reserved first. A stop right after that leaves the reservation at the
    /// new place. The move is finished, or undone, as if it were not there:
    /// it is no one's file. A person's own there still stops it.
    #[cfg(not(windows))]
    #[test]
    fn a_name_a_cut_off_move_had_reserved_is_no_ones_file() {
        for (copied, back) in [(false, false), (true, false), (false, true), (true, true)] {
            let d = scratch(&format!("reserved-{copied}-{back}"));
            let (from, to) = (d.0.join("old").join("Pack"), d.0.join("new").join("Pack"));
            let rel = lay_out(&from);
            std::fs::create_dir_all(&to).unwrap();
            let (src, dst) = (from.join("a.bin"), to.join("a.bin"));
            let tmp = temp_of(&dst);
            if copied {
                std::fs::copy(&src, &tmp).unwrap();
            }
            voltget_core::partial::reserve(if copied { &tmp } else { &src }, &dst).unwrap();
            if back {
                assert_eq!(run(&to, &from, &rel, Mode::Auto, &|_| false), Ok(0), "copied first: {copied}");
                assert!(!dst.exists());
                assert_eq!(std::fs::read(&src).unwrap(), files()[0].1);
            } else {
                assert_eq!(run(&from, &to, &rel, Mode::Auto, &|_| false), Ok(3), "copied first: {copied}");
                assert_all_at(&to, &from);
            }
        }
    }

    /// A file that appears at the destination after the check, while a file
    /// is being copied there, is never replaced: the move stops with both
    /// kept (O-TOR-D6).
    #[test]
    fn a_file_that_appears_mid_move_is_never_replaced() {
        let d = scratch("appears");
        let (from, to) = (d.0.join("old").join("Pack"), d.0.join("new").join("Pack"));
        let rel = lay_out(&from);
        check(&to, &rel, &to, false).unwrap();
        let target = to.join(&rel[0]);
        let planted = target.clone();
        let plant = move |p: Point| {
            if p == Point::Copied(0) {
                std::fs::write(&planted, b"appeared meanwhile").unwrap();
            }
            false
        };
        assert_eq!(run(&from, &to, &rel, Mode::Copy, &plant), Err(MoveError::Conflict(target.clone())));
        assert_eq!(std::fs::read(&target).unwrap(), b"appeared meanwhile", "replaced");
        assert!(from.join(&rel[0]).is_file(), "the original was kept");
        assert!(!temp_of(&target).exists(), "the temporary copy was left behind");
    }

    /// Stopped dead at every point of every file (as a crash would), in both
    /// modes: the files are whole in at least one place at that moment, and
    /// running the move again finishes it exactly. Moving back works the same.
    #[test]
    fn a_move_stopped_anywhere_is_finished_exactly_by_running_it_again() {
        for mode in [Mode::Auto, Mode::Copy] {
            for file in 0..3 {
                for point in [Point::Copied(file), Point::Placed(file), Point::Done(file)] {
                    if mode == Mode::Auto && !matches!(point, Point::Done(_)) {
                        continue;
                    }
                    let d = scratch(&format!("stop-{mode:?}-{point:?}"));
                    let (from, to) = (d.0.join("old").join("Pack"), d.0.join("new").join("Pack"));
                    let rel = lay_out(&from);
                    let hit = Cell::new(false);
                    run(&from, &to, &rel, mode, &|p| {
                        let stop = p == point;
                        hit.set(hit.get() || stop);
                        stop
                    })
                    .unwrap();
                    assert!(hit.get(), "{point:?} reached");
                    // Every file whole somewhere right now.
                    for (r, data) in files().into_iter().filter(|(r, _)| r != Path::new("never.bin")) {
                        let here = std::fs::read(from.join(&r)).ok();
                        let there = std::fs::read(to.join(&r)).ok();
                        assert!(here.as_deref() == Some(&data[..]) || there.as_deref() == Some(&data[..]), "{mode:?} {point:?}: {} whole nowhere", r.display());
                    }
                    if file == 1 && point == Point::Placed(1) {
                        // Cancelling instead: moved back, exactly.
                        run(&to, &from, &rel, mode, &|_| false).unwrap();
                        assert_all_at(&from, &to);
                        continue;
                    }
                    run(&from, &to, &rel, mode, &|_| false).unwrap();
                    remove_empty_dirs(&from, &rel, true);
                    assert_all_at(&to, &from);
                }
            }
        }
    }

    // Windows only: Linux has no share modes, so another program holding a
    // file open never stops a rename or a move there (Linux port plan, L1).
    #[cfg(windows)]
    #[test]
    fn a_file_held_open_stops_the_move_and_it_finishes_once_released() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = scratch("inuse");
        let (from, to) = (d.0.join("old").join("Pack"), d.0.join("new").join("Pack"));
        let rel = lay_out(&from);
        // Held by "another program" that shares nothing (an antivirus scan, a player).
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(from.join("sub").join("b.bin")).unwrap();
        let r = run(&from, &to, &rel, Mode::Auto, &|_| false);
        assert_eq!(r, Err(MoveError::InUse(from.join("sub").join("b.bin"))));
        assert!(to.join("a.bin").exists() && from.join("sub").join("b.bin").exists(), "stopped part-way, each file whole somewhere");
        drop(held);
        run(&from, &to, &rel, Mode::Auto, &|_| false).unwrap();
        remove_empty_dirs(&from, &rel, true);
        assert_all_at(&to, &from);
    }

    #[test]
    fn empty_folders_are_removed_only_inside_the_torrents_own_and_never_with_anything_in_them() {
        let d = scratch("dirs");
        let root = d.0.join("Pack");
        std::fs::create_dir_all(root.join("sub").join("deeper")).unwrap();
        std::fs::create_dir_all(root.join("kept")).unwrap();
        std::fs::write(root.join("kept").join("mine.txt"), b"the user's").unwrap();
        let rel = vec![PathBuf::from("sub").join("deeper").join("c.bin"), PathBuf::from("kept").join("x.bin")];
        remove_empty_dirs(&root, &rel, true);
        assert!(!root.join("sub").exists(), "empty, the torrent's: removed");
        assert!(root.join("kept").join("mine.txt").exists() && root.exists(), "anything with something in it stays");
    }
}
