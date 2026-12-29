// SPDX-License-Identifier: AGPL-3.0-only
//! Renaming a torrent's files (Torrent program S12 row 4).
//!
//! A rename is the user's: one file of a torrent gets another path below the
//! torrent's own folder. The new path is checked like any path that comes
//! from outside (`voltget_core::paths`): it cannot climb out, name a device,
//! hold a character Windows cannot store or end in a space or a dot. It never
//! takes the place of anything: not another file of the torrent, not a folder
//! one of them needs, not anything already on disk. A rename that changes
//! only letter case passes through a temporary name beside the file, because
//! Windows finds `A.bin` when asked for `a.bin`. A single-file torrent's file
//! keeps its folder: only its name changes.
//!
//! The rename is kept with the job and given to the engine on every add, so
//! libtorrent's resume data is never the only record of it. It is journalled
//! before the file is touched; one that VoltGet did not see finish (it
//! closed, the machine stopped) is settled from what is on disk before the
//! torrent runs again: done when the file is at its new place only, not done
//! when it is at its old place only, finished when it was left at its
//! temporary name. With the file at both places the old name is kept, and
//! nothing on disk is touched.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::torrent_job;
use crate::{ApiResult, CoreApiError, CoreEvent, CoreState, DownloadId};

/// A rename asked for and not yet recorded as done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameJournal {
    pub file: usize,
    /// Both below the torrent's folder.
    pub from: Vec<String>,
    pub to: Vec<String>,
}

/// Where a rename can be stopped dead by a test, as a crash would stop it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenamePoint {
    /// Journalled, nothing touched yet.
    Journalled,
    /// The file renamed on disk, not yet recorded.
    Renamed,
}

type Stop = Arc<dyn Fn(RenamePoint) -> bool + Send + Sync>;

fn invalid(why: impl Into<String>) -> CoreApiError {
    CoreApiError::InvalidRequest(why.into())
}

pub(crate) fn join(root: &Path, rel: &[String]) -> PathBuf {
    rel.iter().fold(root.to_path_buf(), |p, c| p.join(c))
}

/// The name a case-only rename passes through, beside the file.
fn via(to: &[String]) -> Vec<String> {
    let mut v = to.to_vec();
    if let Some(last) = v.last_mut() {
        last.push_str(".voltget-rename");
    }
    v
}

fn same_ignoring_case(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_lowercase() == y.to_lowercase())
}

/// `inner` lies inside a folder named `outer` (letter case aside, as on
/// Windows).
fn below(inner: &[String], outer: &[String]) -> bool {
    inner.len() > outer.len() && same_ignoring_case(&inner[..outer.len()], outer)
}

/// Something is at `path` under exactly this name, letter case included.
fn exactly(path: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else { return false };
    std::fs::read_dir(parent).is_ok_and(|entries| entries.flatten().any(|e| e.file_name() == name))
}

/// Why file `file` (now at `from`) cannot be renamed to `to`, if it cannot.
/// `paths` is every real file's path now, renames included.
pub(crate) fn refusal(paths: &[(usize, Vec<String>)], file: usize, from: &[String], to: &[String], single_file: bool, root: &Path) -> Option<String> {
    let folder = |p: &[String]| p[..p.len() - 1].to_vec();
    if single_file && (to.len() != from.len() || folder(to) != folder(from)) {
        return Some("a single-file torrent's file can be given another name, not another folder".into());
    }
    let case_only = same_ignoring_case(from, to);
    if case_only && folder(to) != folder(from) {
        return Some("only a file's own name can change letter case, not its folders'".into());
    }
    for (i, p) in paths {
        if *i == file {
            continue;
        }
        if same_ignoring_case(p, to) {
            return Some("another file of this torrent already has that name".into());
        }
        if below(p, to) {
            return Some("another file of this torrent is in a folder of that name".into());
        }
        if below(to, p) {
            return Some("that path goes through another file of this torrent".into());
        }
    }
    let target = join(root, to);
    if !voltget_core::paths::is_contained(root, &target) {
        return Some("that path is outside the torrent's folder".into());
    }
    if !case_only && target.symlink_metadata().is_ok() {
        return Some("something is already at that path, and is never replaced".into());
    }
    if case_only && join(root, &via(to)).symlink_metadata().is_ok() {
        return Some("a file named as the rename's temporary name is in the way".into());
    }
    None
}

/// Rename on disk, never over anything. `false` when nothing was at `from`
/// (never written: only its name changes).
fn rename_on_disk(root: &Path, from: &[String], to: &[String]) -> std::io::Result<bool> {
    let (src, dst) = (join(root, from), join(root, to));
    if src.symlink_metadata().is_err() {
        return Ok(false);
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if same_ignoring_case(from, to) {
        let tmp = join(root, &via(to));
        voltget_core::partial::place_new(&src, &tmp)?;
        voltget_core::partial::place_new(&tmp, &dst)?;
    } else {
        voltget_core::partial::place_new(&src, &dst)?;
    }
    Ok(true)
}

/// What a journalled rename left on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Left {
    /// Renamed (or never written: only the name changes). Record it.
    Done,
    /// Not renamed, or not clearly: the old name stays.
    NotDone,
}

/// Read (and finish, when it was left at its temporary name) a rename that
/// was not seen to finish.
pub(crate) fn settle_on_disk(root: &Path, j: &RenameJournal) -> Left {
    let (from, to, tmp) = (join(root, &j.from), join(root, &j.to), join(root, &via(&j.to)));
    if exactly(&tmp) {
        if exactly(&from) || exactly(&to) {
            tracing::warn!("a rename left its file under two names; the old name is kept and nothing is touched");
            return Left::NotDone;
        }
        return match voltget_core::partial::place_new(&tmp, &to) {
            Ok(()) => Left::Done,
            Err(e) => {
                tracing::warn!(error = %e, "a rename left at its temporary name could not be finished; it is moved back");
                let _ = voltget_core::partial::place_new(&tmp, &from);
                Left::NotDone
            }
        };
    }
    match (exactly(&from), exactly(&to)) {
        (false, true) | (false, false) => Left::Done,
        (true, false) => Left::NotDone,
        (true, true) => {
            tracing::warn!("a rename left its file under both names; the old name is kept and nothing is touched");
            Left::NotDone
        }
    }
}

impl CoreState {
    /// Give file `file` of a torrent the path `new_path` below its folder
    /// (`/` or `\` between folders). See the module docs. A running or
    /// seeding torrent's file is renamed by the engine, which holds it open;
    /// a stopped one's by the Core.
    pub async fn rename_torrent_file(&self, id: DownloadId, file: usize, new_path: String) -> ApiResult<()> {
        self.rename_with(id, file, new_path, Arc::new(|_| false)).await.map(|_| ())
    }

    /// [`Self::rename_torrent_file`], stopped dead at `stop_at` (as a crash
    /// would leave it; only for a torrent the engine does not hold): returns
    /// whether it finished.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub async fn rename_torrent_file_for_test(&self, id: DownloadId, file: usize, new_path: String, stop_at: Option<RenamePoint>) -> ApiResult<bool> {
        self.rename_with(id, file, new_path, Arc::new(move |p| Some(p) == stop_at)).await
    }

    async fn rename_with(&self, id: DownloadId, file: usize, new_path: String, stop: Stop) -> ApiResult<bool> {
        // As given: a name with a space or dot at either end is refused,
        // never quietly changed into another one.
        let to = voltget_core::paths::vet_entry(&new_path).map_err(|e| invalid(format!("that name cannot be used: {e}")))?;
        // One at a time, and never while a seeding start reads the job.
        let _one = self.seed_start.lock().await;
        self.settle_torrent_rename(id).await?;
        let (hash, root, from, single, busy, starting) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id).ok_or(CoreApiError::UnknownDownload(id))?;
            if crate::torrent_secrets::is_lost(job) {
                return Err(invalid(crate::torrent_secrets::LOST));
            }
            let t = job.torrent.as_ref().ok_or_else(|| invalid("only a torrent's files can be renamed this way"))?;
            if t.moving.is_some() {
                return Err(invalid("its data is being moved: finish the move, or move it back, first"));
            }
            let info = t.info.as_ref().ok_or_else(|| invalid("this torrent's details have not arrived yet"))?;
            if info.files.get(file).is_none_or(|f| f.pad) {
                return Err(invalid("this torrent has no such file"));
            }
            let paths: Vec<(usize, Vec<String>)> = (0..info.files.len()).filter(|i| !info.files[*i].pad).filter_map(|i| Some((i, t.path_of(i)?))).collect();
            let from = t.path_of(file).ok_or_else(|| invalid("this torrent has no such file"))?;
            let root = torrent_job::output_dir_for(&job.destination, info);
            if from == to {
                return Ok(true);
            }
            if let Some(why) = refusal(&paths, file, &from, &to, info.single_file, &root) {
                return Err(invalid(why));
            }
            // Until each of its files has its place, nobody knows whose the
            // ones that are there are.
            let starting = inner.launching.contains_key(&id) || inner.running.get(&id).is_some_and(|r| r.may_write.lock().unwrap_or_else(|e| e.into_inner()).is_none());
            (t.info_hash, root, from, info.single_file, inner.running.contains_key(&id) || inner.seeding.contains_key(&id), starting)
        };
        let engine = { self.torrent.lock().await.clone() };
        let held = engine.as_ref().and_then(|e| e.find(hash).map(|h| (e.clone(), h)));
        if starting || (held.is_none() && busy) {
            return Err(invalid("this torrent is starting: rename its file in a moment"));
        }
        let journal = RenameJournal { file, from: from.clone(), to: to.clone() };
        self.journal_rename(id, Some(journal.clone())).await?;
        if stop(RenamePoint::Journalled) {
            return Ok(false);
        }
        let done = match held {
            Some((engine, handle)) => {
                let asked = if same_ignoring_case(&from, &to) {
                    match engine.rename_file(handle, file, &via(&to)).await {
                        Ok(()) => match engine.rename_file(handle, file, &to).await {
                            Ok(()) => Ok(()),
                            Err(e) => {
                                // Back to its old name, not left at the temporary one.
                                let _ = engine.rename_file(handle, file, &from).await;
                                Err(e)
                            }
                        },
                        e => e,
                    }
                } else {
                    engine.rename_file(handle, file, &to).await
                };
                // An answer that never came: the disk says whether it was done.
                let at = |rel: &[String]| exactly(&join(&root, rel));
                match asked {
                    Ok(()) => Ok(()),
                    Err(_) if at(&to) && !at(&from) && !at(&via(&to)) => Ok(()),
                    Err(e) => Err(e.to_string()),
                }
            }
            None => {
                // Under the Core's lock: nothing starts the torrent while its
                // file changes name (a start reads the job under it).
                let inner = self.inner.lock().await;
                if inner.running.contains_key(&id) || inner.seeding.contains_key(&id) {
                    drop(inner);
                    self.journal_rename(id, None).await?;
                    return Err(invalid("this torrent is starting: rename its file in a moment"));
                }
                let r = rename_on_disk(&root, &from, &to).map(|_| ()).map_err(|e| e.to_string());
                drop(inner);
                r
            }
        };
        if let Err(why) = done {
            self.journal_rename(id, None).await?;
            return Err(CoreApiError::Store(format!("the file could not be renamed: {why}")));
        }
        if stop(RenamePoint::Renamed) {
            return Ok(false);
        }
        self.record_rename(id, &journal, single).await?;
        Ok(true)
    }

    async fn journal_rename(&self, id: DownloadId, journal: Option<RenameJournal>) -> ApiResult<()> {
        {
            let mut inner = self.inner.lock().await;
            if let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
                t.renaming = journal;
            }
        }
        self.persist().await
    }

    /// Record a rename as done: kept with the job (dropped when it is the
    /// torrent's own path again); a single-file torrent's destination is its
    /// file.
    async fn record_rename(&self, id: DownloadId, j: &RenameJournal, single: bool) -> ApiResult<()> {
        let state = {
            let mut inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get_mut(&id) else { return Ok(()) };
            let Some(info) = job.torrent.as_ref().and_then(|t| t.info.clone()) else { return Ok(()) };
            if single {
                let root = torrent_job::output_dir_for(&job.destination, &info);
                job.destination = join(&root, &j.to);
            }
            let state = job.state;
            if let Some(t) = job.torrent.as_mut() {
                t.renamed.retain(|(i, _)| *i != j.file);
                if info.files.get(j.file).is_some_and(|f| f.path != j.to) {
                    t.renamed.push((j.file, j.to.clone()));
                    t.renamed.sort_by_key(|(i, _)| *i);
                }
                t.renaming = None;
            }
            state
        };
        self.persist().await?;
        tracing::info!(%id, file = j.file, "a torrent's file was renamed");
        self.emit(CoreEvent::DownloadStateChanged { id, state, reason: Some("a file of it was renamed".into()) });
        Ok(())
    }

    /// The files of a torrent the user renamed (index, path below its folder).
    pub(crate) async fn renamed_of(&self, id: DownloadId) -> Vec<(usize, Vec<String>)> {
        self.inner.lock().await.jobs.get(&id).and_then(|j| j.torrent.as_ref()).map(|t| t.renamed.clone()).unwrap_or_default()
    }

    /// Settle a rename a torrent was left in (VoltGet closed) before it runs
    /// or seeds, from what is on disk.
    pub(crate) async fn settle_torrent_rename(&self, id: DownloadId) -> ApiResult<()> {
        let pending = {
            let inner = self.inner.lock().await;
            inner.jobs.get(&id).and_then(|job| {
                let t = job.torrent.as_ref()?;
                let info = t.info.as_ref()?;
                Some((t.renaming.clone()?, torrent_job::output_dir_for(&job.destination, info), info.single_file))
            })
        };
        let Some((journal, root, single)) = pending else { return Ok(()) };
        let (r, j) = (root.clone(), journal.clone());
        let left = tokio::task::spawn_blocking(move || settle_on_disk(&r, &j)).await.map_err(|e| CoreApiError::Store(e.to_string()))?;
        tracing::info!(%id, ?left, "a rename VoltGet did not see finish was settled from the disk");
        match left {
            Left::Done => self.record_rename(id, &journal, single).await,
            Left::NotDone => self.journal_rename(id, None).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Vec<String> {
        s.split('/').map(str::to_string).collect()
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voltget-rename-unit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_rename_never_takes_the_place_of_anything() {
        let root = scratch("refuse");
        std::fs::write(root.join("someone.txt"), b"x").unwrap();
        let paths = vec![(0, p("a.bin")), (1, p("Sub/b.bin")), (3, p("c.bin"))];
        let r = |file: usize, from: &str, to: &str, single: bool| refusal(&paths, file, &p(from), &p(to), single, &root);
        assert!(r(0, "a.bin", "C.BIN", false).is_some(), "another file's name, letter case aside");
        assert!(r(0, "a.bin", "sub", false).is_some(), "a folder another file needs");
        assert!(r(0, "a.bin", "c.bin/x", false).is_some(), "through another file");
        assert!(r(0, "a.bin", "someone.txt", false).is_some(), "something on disk");
        assert!(r(0, "a.bin", "SUB/a.bin", false).is_none(), "into another file's folder");
        assert!(r(0, "a.bin", "A.bin", false).is_none(), "letter case only");
        assert!(r(1, "Sub/b.bin", "sub/B.bin", false).is_some(), "a folder's letter case");
        assert!(r(0, "a.bin", "z.bin", true).is_none(), "a single file's name");
        assert!(r(0, "a.bin", "d/z.bin", true).is_some(), "a single file's folder");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_rename_not_seen_to_finish_is_read_from_the_disk() {
        let root = scratch("settle");
        let j = RenameJournal { file: 0, from: p("a.bin"), to: p("d/z.bin") };
        // Never written: only the name.
        assert_eq!(settle_on_disk(&root, &j), Left::Done);
        std::fs::write(root.join("a.bin"), b"data").unwrap();
        assert_eq!(settle_on_disk(&root, &j), Left::NotDone, "at its old place only");
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::write(root.join("d/z.bin"), b"data").unwrap();
        assert_eq!(settle_on_disk(&root, &j), Left::NotDone, "at both: the old name is kept");
        assert!(root.join("a.bin").exists() && root.join("d/z.bin").exists(), "nothing touched");
        std::fs::remove_file(root.join("a.bin")).unwrap();
        assert_eq!(settle_on_disk(&root, &j), Left::Done, "at its new place only");
        // Case only, left at its temporary name: finished.
        let c = RenameJournal { file: 0, from: p("k.bin"), to: p("K.bin") };
        std::fs::write(root.join("K.bin.voltget-rename"), b"k").unwrap();
        assert_eq!(settle_on_disk(&root, &c), Left::Done);
        assert!(exactly(&root.join("K.bin")) && !exactly(&root.join("k.bin")));
        assert_eq!(std::fs::read(root.join("K.bin")).unwrap(), b"k");
        // Case only, not started: the exact old name is there.
        let c2 = RenameJournal { file: 0, from: p("m.bin"), to: p("M.bin") };
        std::fs::write(root.join("m.bin"), b"m").unwrap();
        assert_eq!(settle_on_disk(&root, &c2), Left::NotDone);
        let _ = std::fs::remove_dir_all(&root);
    }
}
