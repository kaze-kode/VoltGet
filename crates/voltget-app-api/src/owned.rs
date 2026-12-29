// SPDX-License-Identifier: AGPL-3.0-only
//! Which files on disk are a download's own, and how "remove and delete the
//! file" deletes them (F01, B-37, B-41).
//!
//! A path is not proof. Between a download's end and its removal its file can
//! be moved away, and a person's own file can be saved under the same name,
//! of the same length even; a torrent's folder can hold whatever its user put
//! there. So nothing is deleted for where it is: every file a download wrote
//! is written down by what it is ([`PublishedFile`]) when it is finished, or
//! when its torrent stops, and only a file that is still that one is deleted.
//!
//! **A torrent** is its own files, one by one, each at the path it has now
//! (renames count), libtorrent's part file of the same torrent, and the
//! folders this leaves empty. Its folder is never deleted as a whole.
//!
//! **What cannot be shown to be VoltGet's stays, and the user is told**
//! ([`FilesKept`]): a file from before these records were kept, a file that
//! is another one now, anything a link leads to. So does a file that could
//! not be deleted (another program has it open), and then its download stays
//! in the list too, so that removing it can be tried again.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use voltget_core::resume::PublishedFile;

use crate::dto::{FilesKept, KeptFile, KeptReason};
use crate::{debrid_job, torrent_job, CoreState, DownloadId, DownloadState, Inner, JobRecord};

/// How often a running torrent's new files are looked for.
const LOOK_EVERY: Duration = Duration::from_secs(10);

/// One file of a download, by which file it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OwnedFile {
    /// In a torrent, which of its files: where that is follows its renames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    /// In a torrent an account fetched: its path below the download's folder.
    /// Neither this nor `index`: the download's one file, its destination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// With `path`: where it is instead, because another file was there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub beside: Option<String>,
    pub file: PublishedFile,
}

/// A place a download's record says one of its files is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Place {
    index: Option<usize>,
    path: Option<String>,
    /// Below what no link is followed: the torrent's own folder, or the
    /// folder a file was saved in (which may itself be one the user set up as
    /// a link).
    root: PathBuf,
    /// Below `root`.
    rel: PathBuf,
    /// The user chose it.
    wanted: bool,
    /// Nothing was here when the run there is now began
    /// ([`torrent_job::TorrentJob::absent`]).
    fresh: bool,
}

impl Place {
    fn at(&self) -> PathBuf {
        self.root.join(&self.rel)
    }

    fn is_of(&self, o: &OwnedFile) -> bool {
        self.index == o.index && self.path == o.path
    }

    fn entry(&self, file: PublishedFile) -> OwnedFile {
        let at = slashed(&self.rel);
        OwnedFile { index: self.index, path: self.path.clone(), beside: self.path.as_ref().filter(|p| **p != at).map(|_| at), file }
    }
}

/// A relative path as a record keeps it, the same on every system.
fn slashed(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

/// What a download made of several files, and a debrid account fetched.
fn fetched_by_account(job: &JobRecord) -> bool {
    job.debrid.as_ref().is_some_and(|d| d.used && d.kind == debrid_job::DebridKind::Torrent)
}

/// Where the record says each of the download's files is. Padding files are
/// no one's files; a path that would leave the folder is no place.
pub(crate) fn places(job: &JobRecord) -> Vec<Place> {
    let single = |path: &Path| {
        let (Some(root), Some(name)) = (path.parent(), path.file_name()) else { return Vec::new() };
        vec![Place { index: None, path: None, root: root.to_path_buf(), rel: PathBuf::from(name), wanted: true, fresh: false }]
    };
    if fetched_by_account(job) {
        let files = &job.debrid.as_ref().expect("checked").files;
        if files.len() <= 1 {
            return single(&job.destination);
        }
        return debrid_job::layout(&job.destination, files, files)
            .into_iter()
            .zip(files)
            .filter_map(|(at, f)| {
                let planned = at?.strip_prefix(&job.destination).ok()?.to_path_buf();
                let path = Some(slashed(&planned));
                let beside = job.owned.iter().find(|o| o.path == path).and_then(|o| o.beside.as_ref());
                let rel = beside.map_or(planned, |b| b.split('/').collect());
                inside(&rel).then(|| Place { index: None, path, root: job.destination.clone(), rel, wanted: f.selected, fresh: false })
            })
            .collect();
    }
    let Some(t) = &job.torrent else { return single(&job.destination) };
    let Some(info) = &t.info else { return Vec::new() };
    let root = torrent_job::output_dir_for(&job.destination, info);
    (0..info.files.len())
        .filter(|i| !info.files[*i].pad)
        .filter_map(|i| {
            let rel: PathBuf = t.path_of(i)?.iter().collect();
            inside(&rel).then(|| Place { index: Some(i), path: None, root: root.clone(), rel, wanted: t.files.as_ref().is_none_or(|f| f.contains(&i)), fresh: t.absent.contains(&i) })
        })
        .collect()
}

/// A relative path of plain names only.
fn inside(rel: &Path) -> bool {
    rel.components().next().is_some() && rel.components().all(|c| matches!(c, Component::Normal(_)))
}

/// The folder a download made for itself, when it made one: a torrent of
/// several files has its own.
fn own_folder(job: &JobRecord) -> bool {
    if fetched_by_account(job) {
        return job.debrid.as_ref().is_some_and(|d| d.files.len() > 1);
    }
    job.torrent.as_ref().and_then(|t| t.info.as_ref()).is_some_and(|i| !i.single_file)
}

/// Of the files at a torrent's `places` before a run of it begins, those that
/// are not shown to be its own: what is recorded (`owned`) is not what is
/// there. They were put there by someone else, whether or not they turn out
/// to be what the torrent would have fetched.
///
/// Or by a run that was cut off before it could write down what it made.
/// Where files keep an id they are written down as they appear; anywhere else
/// (FAT, exFAT, shares, Android's shared storage) only when a run ends, and
/// until then nothing tells such a file from one a person put in its place.
/// So it is not claimed there either: it stays when the torrent is removed,
/// and the user is told.
///
/// `before`: what the last run began with. Blocks.
pub(crate) fn not_its_own(places: &[Place], owned: &[OwnedFile], before: &[usize]) -> Vec<usize> {
    places
        .iter()
        .filter_map(|p| {
            let (i, at) = (p.index?, p.at());
            if std::fs::symlink_metadata(&at).is_err() {
                // Not there because its drive is not: what was known stays.
                return (before.contains(&i) && !p.root.is_dir()).then_some(i);
            }
            (!owned.iter().any(|o| p.is_of(o) && o.file.is(&at))).then_some(i)
        })
        .collect()
}

/// Of a torrent's own places that something else is in the way at (`beside`,
/// by index), each gets the first free name beside it, numbered as any second
/// copy is. `paths`: where all its files are, below `root`; `taken`: another
/// download's. `None`: one has no free name. Blocks.
fn free_names(root: &Path, mut paths: Vec<(usize, Vec<String>)>, beside: &[usize], single: bool, taken: impl Fn(&Path) -> bool) -> Option<Vec<(usize, Vec<String>)>> {
    let mut out = Vec::new();
    for i in beside {
        let at = paths.iter().position(|(j, _)| j == i)?;
        let from = paths[at].1.clone();
        let to = (1..=9999).find_map(|n| {
            let mut to = from.clone();
            let name = to.last_mut()?;
            *name = voltget_core::naming::numbered(Path::new(name.as_str()), n).to_string_lossy().into_owned();
            let target = crate::torrent_rename::join(root, &to);
            let free = crate::torrent_rename::refusal(&paths, *i, &from, &to, single, root).is_none();
            (free && !voltget_core::naming::path_in_use(&target) && !taken(&target)).then_some(to)
        })?;
        paths[at].1 = to.clone();
        out.push((*i, to));
    }
    Some(out)
}

/// A torrent's files as they are on disk, but for those known to be someone
/// else's: the ones a mark or a mode of VoltGet's belongs on. `None`: not a
/// torrent, or one of a single file that an account fetched: its destination.
/// Blocks.
pub(crate) fn of_the_torrent(job: &JobRecord) -> Option<Vec<PathBuf>> {
    if fetched_by_account(job) {
        let own = |p: &Place| job.owned.iter().any(|o| p.is_of(o) && o.file.is(&p.at()));
        return own_folder(job).then(|| places(job).iter().filter(|p| own(p) && !through_link(p)).map(Place::at).collect());
    }
    let t = job.torrent.as_ref().filter(|t| t.info.is_some())?;
    let theirs = |i: usize| t.not_its_own.contains(&i) && !t.unsure.contains(&i);
    // Where a file goes that was not chosen, what is there is its own only if
    // it was written down as that (chosen once, and unticked).
    let its = |p: &Place| p.wanted || job.owned.iter().any(|o| p.is_of(o) && o.file.is(&p.at()));
    let own = places(job).into_iter().filter(|p| !p.index.is_some_and(theirs) && its(p) && !through_link(p));
    Some(own.map(|p| p.at()).filter(|at| std::fs::symlink_metadata(at).is_ok_and(|m| m.is_file())).collect())
}

/// The files `places` hold now, written down as this download's own.
///
/// `finished`: every wanted file is whole. Then each is recorded as it is;
/// otherwise (the torrent stopped before its end, and carries on in the same
/// files) by what stays the same while a file is written, where the file
/// system has such a thing. A file the run was not to write (`wrote`) is
/// recorded only if it was before (`had`).
/// One that was there before the torrent was (`theirs`, by index) never is.
/// What was recorded of a file that is not there now, or that another has
/// taken the place of since ([`replaced`]), is kept: its drive may be back
/// tomorrow, and which file it is is asked again then.
///
/// Blocks: it reads the disk.
pub(crate) fn record(places: &[Place], had: &[OwnedFile], theirs: &[usize], wrote: impl Fn(&Place) -> bool, finished: bool) -> Vec<OwnedFile> {
    places
        .iter()
        .filter(|p| !p.index.is_some_and(|i| theirs.contains(&i)))
        .filter_map(|p| {
            let at = p.at();
            let before = had.iter().find(|o| p.is_of(o));
            if std::fs::symlink_metadata(&at).is_err() || replaced(p, had) {
                return before.cloned();
            }
            if !wrote(p) && !before.is_some_and(|o| o.file.is(&at)) {
                return None;
            }
            let file = if finished && p.wanted { PublishedFile::of(&at) } else { PublishedFile::growing(&at).or_else(|| PublishedFile::of(&at)) };
            Some(p.entry(file?))
        })
        .collect()
}

/// Whether another file is at `p` now than the one recorded of it, by an id
/// that lasts. Not when nothing was there as the run began: then the one
/// recorded was deleted, or is away with its drive, and the run made this one.
fn replaced(p: &Place, owned: &[OwnedFile]) -> bool {
    let at = p.at();
    !p.fresh && owned.iter().any(|o| p.is_of(o) && o.file.sample.is_none() && !o.file.is(&at)) && std::fs::symlink_metadata(&at).is_ok()
}

/// Whether `made` ([`record`]) says of every file the run wrote which one it
/// is. Not when its drive is gone, or where nothing could be read of it: what
/// it left there may be known by an earlier state of it, or not at all.
/// `begun`: it holds verified data. Then it has files, and when none of them
/// is there the drive is gone, though a folder may stand in its place (a
/// mount point).
fn all_written_down(places: &[Place], made: &[OwnedFile], theirs: &[usize], wrote: impl Fn(&Place) -> bool, begun: bool) -> bool {
    let its: Vec<(&Place, bool)> = places
        .iter()
        .filter(|p| wrote(p) && !p.index.is_some_and(|i| theirs.contains(&i)))
        .map(|p| (p, std::fs::symlink_metadata(p.at()).is_ok()))
        .collect();
    let gone = begun && !its.is_empty() && !its.iter().any(|(_, there)| *there);
    !gone && its.iter().all(|(p, there)| if *there { made.iter().any(|o| p.is_of(o)) } else { p.root.is_dir() })
}

/// The wanted files of a running torrent that have appeared on disk since
/// they were last looked for (`seen`, by index), written down while they are
/// being written: a crash before the torrent stops leaves them known. Not one
/// that took the place of its own (`had`).
pub(crate) fn appeared(places: &[Place], had: &[OwnedFile], seen: &std::collections::HashSet<usize>) -> Vec<OwnedFile> {
    places
        .iter()
        .filter(|p| p.wanted && p.index.is_some_and(|i| !seen.contains(&i)) && !replaced(p, had))
        .filter_map(|p| PublishedFile::growing(&p.at()).map(|f| p.entry(f)))
        .collect()
}

/// An account's torrent just saved one of its files: written down at once, so
/// that a run cut off later still knows it. A torrent of one file is that
/// file, wherever it was saved.
pub(crate) fn note_fetched(job: &mut JobRecord, made: debrid_job::Made) {
    let debrid_job::Made { planned, at, file } = made;
    if planned == job.destination {
        job.destination = at;
        job.owned = file.map(|file| OwnedFile { index: None, path: None, beside: None, file }).into_iter().collect();
        return;
    }
    let below = |p: &Path| p.strip_prefix(&job.destination).ok().map(slashed);
    if let (Some(path), Some(at), Some(file)) = (below(&planned), below(&at), file) {
        let beside = Some(at).filter(|at| *at != path);
        merge(&mut job.owned, vec![OwnedFile { index: None, path: Some(path), beside, file }]);
    }
}

/// What the runs of an account's torrent saved so far ([`note_fetched`]).
pub(crate) fn fetched(job: &JobRecord) -> Vec<debrid_job::Made> {
    let of = |rel: &str| rel.split('/').fold(job.destination.clone(), |p, part| p.join(part));
    job.owned
        .iter()
        .filter(|o| o.index.is_none())
        .map(|o| {
            let planned = o.path.as_deref().map_or_else(|| job.destination.clone(), of);
            debrid_job::Made { at: o.beside.as_deref().map_or_else(|| planned.clone(), of), planned, file: Some(o.file.clone()) }
        })
        .collect()
}

/// `files`, an account's torrent's as its provider lists them, with the names
/// they were saved under.
pub(crate) fn named_as_saved(owned: &[OwnedFile], files: &mut [crate::dto::TorrentFileEntry]) {
    for (path, beside) in owned.iter().filter_map(|o| Some((o.path.as_ref()?, o.beside.as_ref()?))) {
        let below = format!("/{path}");
        if let Some(f) = files.iter_mut().find(|f| f.path == *path || f.path.ends_with(&below)) {
            f.path.truncate(f.path.len() - path.len());
            f.path.push_str(beside);
        }
    }
}

/// The one finished file at `path`, written down. Blocks.
pub(crate) fn record_file(path: &Path) -> Vec<OwnedFile> {
    PublishedFile::of(path).map(|file| OwnedFile { index: None, path: None, beside: None, file }).into_iter().collect()
}

/// Whether the file at `path` is shown to be one `job` made: by its record,
/// or by its whole content where nothing else was kept. Never one that is the
/// user's to begin with (a torrent made here). Blocks.
pub(crate) fn shown(job: &JobRecord, path: &Path) -> bool {
    if job.torrent.as_ref().is_some_and(|t| t.made_here) {
        return false;
    }
    let (at, places) = (crate::path_key(path), places(job));
    let here = |o: &OwnedFile| match (o.beside.as_ref().or(o.path.as_ref()), o.index) {
        (Some(rel), _) => crate::path_key(&rel.split('/').fold(job.destination.clone(), |p, part| p.join(part))) == at,
        (None, Some(_)) => places.iter().any(|p| p.is_of(o) && crate::path_key(&p.at()) == at),
        (None, None) => crate::path_key(&job.destination) == at,
    };
    match job.owned.iter().find(|o| here(o)) {
        Some(o) => o.file.is(path),
        None => places.iter().any(|p| crate::path_key(&p.at()) == at && hashes_to_the_record(job, p, path)),
    }
}

/// What a finished download at `destination` made, for a test that puts one
/// there by hand: its file, or every file of its folder. Blocks.
#[cfg(feature = "test-support")]
pub(crate) fn record_for_test(destination: &Path) -> Vec<OwnedFile> {
    if !destination.is_dir() {
        return record_file(destination);
    }
    let rel = |f: &Path| f.strip_prefix(destination).ok().map(slashed);
    crate::archive_job::completed_files(destination).iter().filter_map(|f| Some(OwnedFile { index: None, path: Some(rel(f)?), beside: None, file: PublishedFile::of(f)? })).collect()
}

/// `new` over what `owned` said of the same files.
pub(crate) fn merge(owned: &mut Vec<OwnedFile>, new: Vec<OwnedFile>) {
    for n in new {
        match owned.iter_mut().find(|o| o.index == n.index && o.path == n.path) {
            Some(o) => *o = n,
            None => owned.push(n),
        }
    }
}

/// Which of a torrent's recorded files are where a move takes them from, or
/// where this same move already put them and wrote them down ([`moved`]):
/// asked before the move, by index. A file that is only *at* its new place is
/// not claimed: between a crash and the next start anyone can have put it
/// there.
pub(crate) fn before_move(owned: &[OwnedFile], paths: &[(usize, PathBuf)], from: &Path, to: &Path) -> Vec<(usize, PathBuf)> {
    paths
        .iter()
        .filter(|(i, rel)| {
            owned.iter().any(|o| o.index == Some(*i) && (o.file.is(&from.join(rel)) || o.file.is(&to.join(rel))))
        })
        .cloned()
        .collect()
}

/// Of those files, the ones the move has put in their new place (they are
/// gone from the old one), as they are there: a copy to another volume is
/// another file than the one it was made from. Also asked when the move
/// stopped part-way, so that what it did is known when it is finished.
/// `finished`: the torrent is, and so are its files but those in `part_way`.
pub(crate) fn moved(ours: &[(usize, PathBuf)], from: &Path, to: &Path, finished: bool, part_way: &[usize]) -> Vec<OwnedFile> {
    let there = |rel: &Path| std::fs::symlink_metadata(from.join(rel)).is_err();
    let places: Vec<Place> =
        ours.iter().filter(|(_, rel)| there(rel)).map(|(i, rel)| Place { index: Some(*i), path: None, root: to.to_path_buf(), rel: rel.clone(), wanted: !part_way.contains(i), fresh: false }).collect();
    record(&places, &[], &[], |_| true, finished)
}

/// What deleting a download's files came to.
#[derive(Debug, Default)]
pub(crate) struct Removal {
    pub deleted: u32,
    /// Not deleted, and why.
    pub kept: Vec<(PathBuf, KeptReason)>,
}

impl Removal {
    /// Files that are this download's and could not be deleted: worth another
    /// try once whatever holds them lets go.
    pub fn failed(&self) -> usize {
        self.kept.iter().filter(|(_, why)| why.may_pass()).count()
    }

    /// For the user, when anything stayed. `listed`: the download stays in
    /// the list with them.
    pub fn told(&self, job: &JobRecord, listed: bool) -> Option<FilesKept> {
        /// As many as anyone reads; the count says the rest.
        const NAMED: usize = 50;
        // Those worth another try first: they are what the user can act on.
        let first = self.kept.iter().filter(|(_, why)| why.may_pass()).chain(self.kept.iter().filter(|(_, why)| !why.may_pass()));
        (!self.kept.is_empty()).then(|| FilesKept {
            id: job.id,
            name: job.summary().file_name,
            folder: if own_folder(job) { job.destination.clone() } else { job.destination.parent().map(Path::to_path_buf).unwrap_or_default() }.to_string_lossy().into_owned(),
            deleted: self.deleted,
            kept: first.take(NAMED).map(|(p, why)| KeptFile { path: p.to_string_lossy().into_owned(), reason: *why }).collect(),
            kept_total: self.kept.len() as u32,
            still_listed: listed,
        })
    }
}

/// Delete the files `job` made, those that are still the ones it made, and
/// say what stayed. Blocks: it reads and deletes on the disk.
///
/// Called with the torrent out of the engine and no run of the download left.
pub(crate) fn remove(job: &JobRecord) -> Removal {
    let mut out = Removal::default();
    let mut patience = WAIT_IN_ALL;
    let places = places(job);
    // Shared from where they are by the user who made the torrent: theirs.
    // Or the record names a file that is not its own: a newer version took its
    // place, or it came with another computer's list.
    let not_ours = if job.torrent.as_ref().is_some_and(|t| t.made_here) {
        Some(KeptReason::YourOwn)
    } else if job.superseded {
        Some(KeptReason::NotThisDownloads)
    } else {
        None
    };
    if let Some(why) = not_ours {
        out.kept.extend(places.iter().map(Place::at).filter(|p| std::fs::symlink_metadata(p).is_ok()).map(|p| (p, why)));
        return out;
    }
    let folder = own_folder(job);
    if folder && voltget_core::file_id::is_link(&job.destination) {
        // The folder itself is a way to somewhere else now.
        out.kept.push((job.destination.clone(), KeptReason::Link));
        return out;
    }
    for p in &places {
        let at = p.at();
        let Ok(meta) = std::fs::symlink_metadata(&at) else { continue };
        if meta.file_type().is_symlink() || through_link(p) {
            out.kept.push((at, KeptReason::Link));
            continue;
        }
        let recorded = job.owned.iter().find(|o| p.is_of(o));
        match recorded {
            Some(o) if o.file.is(&at) => {}
            Some(o) => {
                // Told by what it held when a run last ended, and a later run
                // may have been cut off: its own writing would look the same.
                let unsure = o.file.sample.is_some() && job.state != DownloadState::Completed;
                out.kept.push((at, if unsure { KeptReason::NotRecorded } else { KeptReason::Replaced }));
                continue;
            }
            None if hashes_to_the_record(job, p, &at) => {}
            None => {
                out.kept.push((at, KeptReason::NotRecorded));
                continue;
            }
        }
        // Asked again before every try: in the meantime another program may
        // have put its own file there.
        match delete(&at, &mut patience, || recorded.is_none_or(|o| o.file.is(&at))) {
            Ok(()) => out.deleted += 1,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(path = %at.display(), error = %e, "a removed download's file could not be deleted");
                out.kept.push((at, if in_use(&e) { KeptReason::InUse } else { KeptReason::Failed }));
            }
        }
    }
    if folder && !fetched_by_account(job) {
        if let Some(info) = job.torrent.as_ref().and_then(|t| t.info.as_ref()) {
            // Pieces of files the user did not choose, in libtorrent's own
            // file: its name is this torrent's hash.
            for name in part_files(info) {
                let at = job.destination.join(name);
                if std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_file()) {
                    let _ = delete(&at, &mut patience, || true);
                }
            }
        }
    }
    if folder {
        // Only folders with nothing left in them, and none through a link.
        let real: Vec<PathBuf> = places.iter().filter(|p| !through_link(p)).map(|p| p.rel.clone()).collect();
        crate::torrent_move::remove_empty_dirs(&job.destination, &real, true);
        if out.kept.is_empty() && std::fs::symlink_metadata(&job.destination).is_ok_and(|m| m.is_dir()) {
            tracing::info!(folder = %job.destination.display(), "a removed torrent's folder holds files that are not the torrent's; it stays with them");
            out.kept.push((job.destination.clone(), KeptReason::OtherFiles));
        }
    }
    out
}

/// A finished file from before these records were kept, whose SHA-256 the
/// record has: that says which file it is as well. The whole file is read.
fn hashes_to_the_record(job: &JobRecord, p: &Place, at: &Path) -> bool {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let (Some(expected), true, true) = (&job.sha256, job.state == DownloadState::Completed, p.index.is_none() && p.path.is_none()) else { return false };
    if job.total_bytes.is_some_and(|len| std::fs::symlink_metadata(at).is_ok_and(|m| m.len() != len)) {
        return false;
    }
    let Ok(mut f) = std::fs::File::open(at) else { return false };
    let (mut h, mut buf) = (Sha256::new(), vec![0u8; 1024 * 1024]);
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    let actual: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    actual.eq_ignore_ascii_case(expected.trim())
}

/// [`record`] for a torrent as it is now, at the end of its run, and whether
/// that is all the run wrote ([`all_written_down`]; `None`: it never came to
/// write). `None`: nothing to say (no such download, or files that were never
/// its).
pub(crate) async fn of_torrent(inner: &std::sync::Arc<tokio::sync::Mutex<Inner>>, id: DownloadId, finished: bool) -> Option<(Vec<OwnedFile>, Option<bool>)> {
    let (places, had, theirs, wrote, begun) = {
        let inner = inner.lock().await;
        let job = inner.jobs.get(&id)?;
        if job.torrent.as_ref().is_some_and(|t| t.made_here) {
            return None;
        }
        (places(job), job.owned.clone(), job.torrent.as_ref().map(|t| t.not_its_own.clone()).unwrap_or_default(), written_by_run(&inner, id), job.downloaded_bytes > 0)
    };
    let looked = tokio::task::spawn_blocking(move || {
        let its = |p: &Place| p.index.is_none_or(|i| wrote.as_ref().is_some_and(|w| w.contains(&i)));
        let made = record(&places, &had, &theirs, its, finished);
        let all = wrote.is_some().then(|| all_written_down(&places, &made, &theirs, its, begun));
        (made, all)
    });
    looked.await.ok()
}

/// The files, by index, that the run of torrent `id` there is now may write.
/// `None`: there is none, or it still looks into what is there.
pub(crate) fn written_by_run(inner: &Inner, id: DownloadId) -> Option<std::collections::HashSet<usize>> {
    inner.running.get(&id).and_then(|r| r.may_write.lock().unwrap_or_else(|e| e.into_inner()).clone())
}

impl CoreState {
    /// Other files of torrent `id` were chosen (`beyond`: one it was not to
    /// have before). Its run is told at once: a file just unticked stops
    /// arriving rather than finishing first. Not while the run looks into what
    /// is where its files go: it asks again itself after that. A torrent that
    /// does not run takes the choice when it starts.
    ///
    /// One more file, and something at its place that is not shown to be the
    /// torrent's (A-02): the engine would write into it. The run ends instead
    /// and goes on at once, and looks into it first as every run does. So it
    /// does when another file has taken the place of one it has, found at any
    /// choice: unticked, replaced and ticked again, it would be written into.
    pub(crate) async fn tell_file_choice(&self, id: DownloadId, beyond: bool) -> crate::ApiResult<()> {
        // One at a time: each tells what is chosen by then, the last one last.
        let _turn = self.file_choices.lock().await;
        let (hash, levels, files, more, again, owned) = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return Ok(()) };
            let Some(t) = job.torrent.as_deref() else { return Ok(()) };
            let (again, more): (Vec<Place>, Vec<Place>) = match written_by_run(&inner, id) {
                Some(told) => places(job).into_iter().filter(|p| p.wanted).partition(|p| p.index.is_some_and(|i| told.contains(&i))),
                None if !beyond && job.state == DownloadState::Completed => Default::default(),
                None => return Ok(()),
            };
            (t.info_hash, t.levels(), t.selected(), more, again, (job.owned.clone(), t.not_its_own.clone()))
        };
        let Some(engine) = ({ self.torrent.lock().await.clone() }) else { return Ok(()) };
        let Some(handle) = engine.find(hash) else { return Ok(()) };
        let new: Vec<usize> = more.iter().filter_map(|p| p.index).collect();
        self.torrent_gate("choice").await;
        // Looked into when this run began (`known`): those have their place.
        let free = tokio::task::spawn_blocking(move || {
            let (owned, known) = owned;
            let settled = |i: &usize| known.contains(i);
            not_its_own(&more, &owned, &[]).iter().all(settled) && again.iter().filter(|p| !p.index.as_ref().is_some_and(settled)).all(|p| !replaced(p, &owned))
        });
        if !free.await.unwrap_or(false) {
            let mut inner = self.inner.lock().await;
            if let Some(r) = inner.running.get_mut(&id).filter(|r| r.intent == crate::StopIntent::RunToCompletion) {
                tracing::info!(%id, "something else is where a chosen file goes; the torrent looks into it before it goes on");
                r.intent = crate::StopIntent::Requeue;
                r.handle.cancel();
            }
            return Ok(());
        }
        match (levels, files) {
            (Some(levels), _) => engine.set_file_levels(handle, &levels).await,
            (None, Some(files)) => engine.select_files(handle, &files).await,
            (None, None) => Ok(()),
        }
        .map_err(|e| crate::CoreApiError::Engine(e.to_string()))?;
        if let Some(r) = self.inner.lock().await.running.get(&id) {
            if let Some(told) = r.may_write.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                told.extend(new);
            }
        }
        Ok(())
    }

    /// Torrent `id`, finished, is about to seed: a file of it that another has
    /// taken the place of is known as not its own from now on, and the engine
    /// checks the files instead of believing what it kept of them, which tells
    /// files apart by their length and time alone. Seeding ends then, and says
    /// so (A-02).
    pub(crate) async fn look_before_seeding(&self, id: DownloadId, engine: &std::sync::Arc<voltget_torrent::TorrentEngine>) {
        let (places, owned, known, hash) = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return };
            let Some(t) = job.torrent.as_deref().filter(|t| !t.made_here) else { return };
            (places(job), job.owned.clone(), t.not_its_own.clone(), t.info_hash)
        };
        let others = tokio::task::spawn_blocking(move || {
            let new = places.iter().filter(|p| p.wanted && p.index.is_some_and(|i| !known.contains(&i)));
            new.filter(|p| replaced(p, &owned)).filter_map(|p| p.index).collect::<Vec<_>>()
        });
        let others = others.await.unwrap_or_default();
        if others.is_empty() {
            return;
        }
        if let Err(e) = engine.forget(hash).await {
            tracing::warn!(%id, error = %e, "what the engine kept of a torrent whose file was replaced could not be dropped");
        }
        if let Some(t) = self.inner.lock().await.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) {
            t.not_its_own.extend(others);
        }
        if let Err(e) = self.persist().await {
            tracing::warn!(%id, error = %e, "that a torrent's file was replaced could not be saved");
        }
    }

    /// Torrent `id` is about to run: which files are there already and are
    /// not its own is found and saved before the engine can write anything.
    /// Returns those the run has to look into first ([`torrent_job::Look`]):
    /// all but the ones that are as its last run left them.
    pub(crate) async fn look_before_torrent(&self, id: DownloadId, engine: &std::sync::Arc<voltget_torrent::TorrentEngine>) -> Vec<torrent_job::Found> {
        let (places, owned, t, root, downloaded) = {
            let inner = self.inner.lock().await;
            let Some(job) = inner.jobs.get(&id) else { return Vec::new() };
            let Some(t) = job.torrent.clone() else { return Vec::new() };
            let Some(info) = t.info.as_ref() else { return Vec::new() };
            (places(job), job.owned.clone(), t.clone(), torrent_job::output_dir_for(&job.destination, info), job.downloaded_bytes)
        };
        let (made_here, hash, engine_left) = (t.made_here, t.info_hash, engine.clone());
        let held = engine.find(hash).and_then(|h| engine.snapshot(h)).map(|s| s.file_progress).unwrap_or_default();
        let looked = tokio::task::spawn_blocking(move || {
            // Files the user shares from where they are are all theirs.
            let theirs = not_its_own(&places, if made_here { &[] } else { &owned }, &t.not_its_own);
            // From a build that recorded no files: any of them may be its own.
            let unrecorded = downloaded > 0 && owned.is_empty() && t.not_its_own.is_empty();
            let left = t.info.as_ref().map(|info| engine_left.as_left(info, &t.renamed, &root)).unwrap_or_default();
            let (mut unsure, mut found) = (Vec::new(), Vec::new());
            for p in &places {
                let Some(i) = p.index.filter(|i| theirs.contains(i)) else { continue };
                let known = t.not_its_own.contains(&i);
                // Its own is recorded, by a number that lasts, and is another.
                let recorded = owned.iter().any(|o| p.is_of(o) && o.file.sample.is_none());
                // Every run that ends writes down what it made. One not
                // written down may be its own only where a run could not, or
                // where that was the question before and was not settled.
                let may_be = !made_here && !recorded && if known { t.unsure.contains(&i) } else { t.cut_off || unrecorded };
                if may_be {
                    unsure.push(i);
                }
                // Looked into before, or left by a build that recorded no
                // files, and the same since: nothing new to find out.
                let settled = made_here || known || (unrecorded && p.wanted);
                if left.contains(&i) && !recorded && settled {
                    continue;
                }
                let at = p.at();
                if std::fs::symlink_metadata(&at).is_ok() {
                    found.push(torrent_job::Found { index: i, at, unsure: may_be });
                }
            }
            // Deleted, or away with its drive: what this run puts there is
            // another file than the one recorded, and its own.
            let absent: Vec<usize> = places.iter().filter(|p| std::fs::symlink_metadata(p.at()).is_err()).filter_map(|p| p.index).collect();
            // The engine still counts what it had of one: it would leave a
            // hole there, and call the file finished. Not what came along
            // with a neighbour's pieces: that was never in the file.
            let along = t.info.as_ref().map_or(0, |info| 2 * info.piece_length);
            let lost = places.iter().filter(|p| p.wanted && p.index.is_some_and(|i| absent.contains(&i))).any(|p| {
                let had = p.index.and_then(|i| held.get(i)).copied().unwrap_or(0);
                had > 0 && (had > along || owned.iter().any(|o| p.is_of(o)))
            });
            (theirs, unsure, found, absent, lost)
        })
        .await;
        let Ok((theirs, unsure, found, absent, lost)) = looked else { return Vec::new() };
        if made_here {
            return found;
        }
        // What the engine kept of it may be of the files found here, and would
        // vouch for them at the next start if this one is cut off before it
        // looked into them. Dropped before they are written down as known. So
        // it is when a file it had is gone: what is there is checked again.
        if !found.is_empty() || lost {
            if let Err(e) = engine.forget(hash).await {
                tracing::warn!(%id, error = %e, "the engine did not let go of a torrent before its files were looked into");
                // It is off the engine's list all the same; what was kept of
                // it on disk goes now.
                let _ = engine.forget(hash).await;
            }
        }
        {
            let mut inner = self.inner.lock().await;
            let Some(t) = inner.jobs.get_mut(&id).and_then(|j| j.torrent.as_mut()) else { return Vec::new() };
            (t.not_its_own, t.unsure, t.absent) = (theirs, unsure, absent);
        }
        if let Err(e) = self.persist().await {
            tracing::warn!(%id, error = %e, "what was in a torrent's folder before it began could not be saved");
        }
        found
    }

    /// The files of torrent `id` that cannot go where another file is
    /// (`beside`, by index) get a free name beside it. Returns its renames
    /// and its destination as they are then; `None`: no name was free.
    pub(crate) async fn save_beside(&self, id: DownloadId, beside: Vec<usize>) -> Option<(Vec<(usize, Vec<String>)>, PathBuf)> {
        let (root, info, paths, others) = {
            let inner = self.inner.lock().await;
            let job = inner.jobs.get(&id)?;
            let t = job.torrent.as_ref()?;
            let info = t.info.clone()?;
            let paths: Vec<(usize, Vec<String>)> = (0..info.files.len()).filter(|i| !info.files[*i].pad).filter_map(|i| Some((i, t.path_of(i)?))).collect();
            let others: std::collections::HashSet<String> = inner.jobs.values().filter(|j| j.id != id).map(|j| crate::path_key(&j.destination)).collect();
            (torrent_job::output_dir_for(&job.destination, &info), info, paths, others)
        };
        let (at, single) = (root.clone(), info.single_file);
        let named = tokio::task::spawn_blocking(move || free_names(&at, paths, &beside, single, |p| others.contains(&crate::path_key(p)))).await.ok()??;
        let count = named.len();
        let (renamed, destination, state) = {
            let mut inner = self.inner.lock().await;
            let job = inner.jobs.get_mut(&id)?;
            for (i, to) in named {
                if single {
                    job.destination = crate::torrent_rename::join(&root, &to);
                }
                // What was recorded of it was of a file that is not there.
                job.owned.retain(|o| o.index != Some(i));
                let t = job.torrent.as_mut()?;
                t.not_its_own.retain(|n| *n != i);
                t.unsure.retain(|n| *n != i);
                t.renamed.retain(|(n, _)| *n != i);
                if info.files.get(i).is_some_and(|f| f.path != to) {
                    t.renamed.push((i, to));
                }
                t.renamed.sort_by_key(|(n, _)| *n);
            }
            (job.torrent.as_ref()?.renamed.clone(), job.destination.clone(), job.state)
        };
        if let Err(e) = self.persist().await {
            tracing::warn!(%id, error = %e, "where a torrent's files are saved could not be recorded");
        }
        tracing::info!(%id, count, "other files are where a torrent's were to go; they are left as they are and its own are saved beside them");
        self.emit(crate::CoreEvent::DownloadStateChanged { id, state, reason: Some("other files are in its place; its own are saved beside them".into()) });
        Some((renamed, destination))
    }

    /// Write down the files of running torrent `id` that have appeared since
    /// the last look, and say when to look again.
    pub(crate) async fn note_torrent_files(
        &self,
        id: DownloadId,
        mut places: Vec<Place>,
        known: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<usize>>>,
        again: std::sync::Arc<std::sync::Mutex<Option<Instant>>>,
    ) {
        let began = Instant::now();
        let (wrote, had) = {
            let inner = self.inner.lock().await;
            (written_by_run(&inner, id).unwrap_or_default(), inner.jobs.get(&id).map(|j| j.owned.clone()).unwrap_or_default())
        };
        places.retain(|p| p.index.is_some_and(|i| wrote.contains(&i)));
        let seen = known.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let new = tokio::task::spawn_blocking(move || appeared(&places, &had, &seen)).await.unwrap_or_default();
        if !new.is_empty() {
            known.lock().unwrap_or_else(|e| e.into_inner()).extend(new.iter().filter_map(|o| o.index));
            let taken = {
                let mut inner = self.inner.lock().await;
                // The end of the run writes them all down by itself.
                let running = inner.running.contains_key(&id);
                match inner.jobs.get_mut(&id).filter(|_| running) {
                    Some(job) => {
                        // From here on another file there is another's.
                        if let Some(t) = job.torrent.as_mut() {
                            t.absent.retain(|i| !new.iter().any(|o| o.index == Some(*i)));
                        }
                        merge(&mut job.owned, new);
                        true
                    }
                    None => false,
                }
            };
            if taken {
                let _ = self.persist().await;
            }
        }
        // Rarer for a torrent of very many files on a slow disk.
        *again.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + LOOK_EVERY + began.elapsed() * 20);
    }

    /// Whether the file at `path` is shown to be one that download `id`, or
    /// another download whose file that is (a volume of a set), made
    /// ([`shown`]).
    pub(crate) async fn made_by_a_download(&self, id: DownloadId, path: &Path) -> bool {
        let key = crate::path_key(path);
        let of: Vec<JobRecord> = {
            let inner = self.inner.lock().await;
            inner.jobs.values().filter(|j| !j.superseded && (j.id == id || crate::path_key(&j.destination) == key)).cloned().collect()
        };
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || of.iter().any(|job| shown(job, &path))).await.unwrap_or(false)
    }
}

/// Whether a folder between the download's own and the file is a link.
fn through_link(p: &Place) -> bool {
    let mut at = p.root.clone();
    let mut parts = p.rel.components().peekable();
    while let Some(c) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        at.push(c);
        if voltget_core::file_id::is_link(&at) {
            return true;
        }
    }
    false
}

/// The names libtorrent keeps a torrent's part file under.
pub(crate) fn part_files(info: &voltget_torrent::TorrentInfo) -> Vec<String> {
    let hashes = info.hashes();
    let hexes = [hashes.v1.map(|h| voltget_torrent::InfoHash::V1(h).to_hex()), hashes.v2.map(|h| voltget_torrent::InfoHash::V2(h).to_hex())];
    hexes.into_iter().flatten().map(|hex| format!(".{hex}.parts")).collect()
}

/// How long one removal waits for files that are in use, all together: a
/// folder of a thousand open files must not hold it for an hour.
const WAIT_IN_ALL: Duration = Duration::from_secs(10);

/// Delete one file. A scanner or an indexer has a new file open for a moment:
/// waited for, about three seconds, out of what `patience` is left. `still`:
/// whether it is the file meant, after a wait.
fn delete(at: &Path, patience: &mut Duration, still: impl Fn() -> bool) -> std::io::Result<()> {
    let mut wait = Duration::from_millis(50);
    loop {
        match std::fs::remove_file(at) {
            Err(e) if in_use(&e) && wait < Duration::from_secs(2) && *patience >= wait => {
                std::thread::sleep(wait);
                *patience -= wait;
                wait *= 2;
                if !still() {
                    return Err(e);
                }
            }
            other => return other,
        }
    }
}

/// Another program has it open, or a thing is in the way that may go.
fn in_use(e: &std::io::Error) -> bool {
    // ERROR_ACCESS_DENIED (a file marked for deletion, or read-only),
    // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
    if cfg!(windows) {
        matches!(e.raw_os_error(), Some(5 | 32 | 33))
    } else {
        matches!(e.kind(), ErrorKind::ResourceBusy | ErrorKind::ExecutableFileBusy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("voltget-owned-unit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    fn at(root: &Path, i: usize) -> Place {
        Place { index: Some(i), path: None, root: root.to_path_buf(), rel: PathBuf::from(format!("{i}.bin")), wanted: true, fresh: false }
    }

    /// Whether files keep an id in `dir`.
    fn own_ids(dir: &Path) -> bool {
        PublishedFile::growing(&dir.join("0.bin")).is_some()
    }

    fn indexes(files: &[OwnedFile]) -> Vec<usize> {
        files.iter().filter_map(|o| o.index).collect()
    }

    /// Files the user put into a torrent's folder are never written down as
    /// the torrent's, even once it has checked them whole; the ones it wrote
    /// are. One nothing is recorded of after a run was cut off is not claimed
    /// on any file system: it may be the user's, put there since.
    #[test]
    fn what_was_there_before_a_torrent_is_never_its_own() {
        let d = scratch("before");
        let places: Vec<Place> = (0..4).map(|i| at(&d.0, i)).collect();
        std::fs::write(d.0.join("0.bin"), b"theirs").unwrap();
        // The first run: 0 is there already.
        let theirs = not_its_own(&places, &[], &[]);
        assert_eq!(theirs, vec![0]);
        std::fs::write(d.0.join("1.bin"), b"fetched").unwrap();
        // Cut off before it could write anything down.
        let after_a_crash = not_its_own(&places, &[], &theirs);
        assert_eq!(after_a_crash, vec![0, 1]);
        assert_eq!(record(&places, &[], &after_a_crash, |p| p.wanted, true), vec![], "not claimed later either");
        let own = record(&places, &[], &theirs, |p| p.wanted, false);
        assert_eq!(indexes(&own), vec![1]);
        // Its drive is not there for a while: nothing is forgotten.
        let away = d.0.with_extension("away");
        std::fs::rename(&d.0, &away).unwrap();
        assert_eq!(not_its_own(&places, &own, &theirs), vec![0]);
        assert_eq!(record(&places, &own, &theirs, |p| p.wanted, false), own);
        std::fs::rename(&away, &d.0).unwrap();
        // Told by what it holds (FAT, exFAT, shares, Android), and another
        // content since: a run that was cut off, or the user's own file.
        let mut by_content = own.clone();
        by_content[0].file.sample = Some("of an earlier state".into());
        assert_eq!(not_its_own(&places, &by_content, &theirs), vec![0, 1]);
        // Stopped, and written down. The user puts 2 there, and another 1.
        std::fs::write(d.0.join("2.bin"), b"theirs too").unwrap();
        std::fs::remove_file(d.0.join("1.bin")).unwrap();
        std::fs::write(d.0.join("other"), b"another").unwrap();
        std::fs::rename(d.0.join("other"), d.0.join("1.bin")).unwrap();
        let theirs = not_its_own(&places, &own, &theirs);
        assert_eq!(theirs, vec![0, 1, 2]);
        std::fs::write(d.0.join("3.bin"), b"fetched").unwrap();
        assert_eq!(indexes(&record(&places, &own, &theirs, |p| p.wanted, true)), vec![3]);
    }

    /// Another file in place of one written down is not written down in its
    /// stead, neither while the torrent runs nor when it ends.
    #[test]
    fn a_file_that_replaced_one_written_down_is_not_its_own() {
        let d = scratch("replaced");
        let places: Vec<Place> = (0..2).map(|i| at(&d.0, i)).collect();
        for p in &places {
            std::fs::write(p.at(), b"fetched").unwrap();
        }
        let own = record(&places, &[], &[], |p| p.wanted, false);
        // Only where a file's id lasts can this be told.
        if own.iter().any(|o| o.file.sample.is_some()) {
            return;
        }
        std::fs::write(d.0.join("other"), b"theirs").unwrap();
        std::fs::rename(d.0.join("0.bin"), d.0.join("aside")).unwrap();
        std::fs::rename(d.0.join("other"), d.0.join("0.bin")).unwrap();
        assert_eq!(record(&places, &own, &[], |p| p.wanted, false), own);
        assert_eq!(indexes(&appeared(&places, &own, &Default::default())), vec![1]);
        assert_eq!(not_its_own(&places, &own, &[]), vec![0]);
        // Nothing was there when the run began: it made this one.
        let made_anew: Vec<Place> = places.iter().cloned().map(|p| Place { fresh: true, ..p }).collect();
        assert_eq!(indexes(&appeared(&made_anew, &own, &Default::default())), vec![0, 1]);
        let own = record(&made_anew, &own, &[], |p| p.wanted, false);
        assert!(own.iter().zip(&places).all(|(o, p)| o.file.is(&p.at())));
        // Deleted, or away: what is recorded of it stays, whatever stands in
        // the place of its folder.
        std::fs::remove_file(d.0.join("0.bin")).unwrap();
        assert_eq!(record(&made_anew, &own, &[], |p| p.wanted, false), own);
    }

    /// A run that ends with its drive gone could not say what it left there:
    /// the next one may find its own files other than they are written down.
    #[test]
    fn a_run_that_ends_without_its_drive_has_not_written_all_down() {
        let d = scratch("no-drive");
        let places: Vec<Place> = (0..3).map(|i| at(&d.0, i)).collect();
        for i in 0..2 {
            std::fs::write(places[i].at(), b"fetched").unwrap();
        }
        let wrote = |p: &Place| p.index != Some(1);
        let made = record(&places, &[], &[], wrote, false);
        assert_eq!(indexes(&made), vec![0]);
        assert!(all_written_down(&places, &made, &[], wrote, true), "1 is not its own, 2 is not begun");
        assert!(!all_written_down(&places, &[], &[], wrote, true) && all_written_down(&places, &[], &[0], wrote, false));
        let away = d.0.with_extension("away");
        std::fs::rename(&d.0, &away).unwrap();
        assert!(!all_written_down(&places, &record(&places, &made, &[], wrote, false), &[], wrote, true));
        // An empty folder in its place: gone all the same, once it had begun.
        std::fs::create_dir(&d.0).unwrap();
        assert!(!all_written_down(&places, &made, &[], wrote, true) && all_written_down(&places, &[], &[], wrote, false));
        std::fs::remove_dir(&d.0).unwrap();
        std::fs::rename(&away, &d.0).unwrap();
    }

    /// A move that stopped part-way knows afterwards what it had moved; a
    /// file that only stands where the torrent's was going is not claimed.
    #[test]
    fn a_move_finished_later_claims_only_what_it_moved() {
        let d = scratch("move");
        let (from, to) = (d.0.join("from"), d.0.join("to"));
        for dir in [&from, &to] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let paths: Vec<(usize, PathBuf)> = (0..3).map(|i| (i, PathBuf::from(format!("{i}.bin")))).collect();
        for (i, rel) in &paths {
            std::fs::write(from.join(rel), format!("file {i}")).unwrap();
        }
        let places: Vec<Place> = (0..3).map(|i| at(&from, i)).collect();
        let mut owned = record(&places, &[], &[], |p| p.wanted, true);
        let ours = before_move(&owned, &paths, &from, &to);
        assert_eq!(ours.len(), 3);
        // 0 is copied (another file than it was); then the move stops.
        std::fs::copy(from.join("0.bin"), to.join("0.bin")).unwrap();
        std::fs::remove_file(from.join("0.bin")).unwrap();
        merge(&mut owned, moved(&ours, &from, &to, true, &[]));
        assert_eq!(indexes(&owned), vec![0, 1, 2]);
        // Before it goes on, 1 is taken away and the user's own is put at
        // its new place.
        std::fs::remove_file(from.join("1.bin")).unwrap();
        std::fs::write(to.join("1.bin"), b"theirs").unwrap();
        let ours = before_move(&owned, &paths, &from, &to);
        assert_eq!(ours.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![0, 2]);
        std::fs::rename(from.join("2.bin"), to.join("2.bin")).unwrap();
        assert_eq!(indexes(&moved(&ours, &from, &to, true, &[])), vec![0, 2]);
        assert_eq!(moved(&ours, &from, &to, true, &[2]).iter().map(|o| o.file.sample.is_none() && o.file.growing).collect::<Vec<_>>(), [false, own_ids(&to)], "a part stays a part");
    }
}
