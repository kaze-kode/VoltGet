// SPDX-License-Identifier: AGPL-3.0-only
//! Where each download's unfinished data is kept, and moving an earlier
//! build's data there.
//!
//! The layout ([`voltget_core::storage`] has the engine's side):
//!
//! ```text
//! <data>\downloads\<id>\resume.json, resume.bak, written.json   resume state (small)
//! <data>\staging\<id>.part                  payload, when the destination is on the data folder's volume
//! <volume>\.VoltGet\staging\<owner>\<id>.part   payload, for a destination on any other volume
//! <folder>\.VoltGet\staging\<owner>\<id>.part   payload, where a volume root cannot be written
//! ```
//!
//! The payload always stays on the destination's volume, so finishing is a
//! rename and a 100 GB download to `D:` never fills `C:`. `<owner>` is a
//! stable hash of the data folder: two Windows users, or a development copy
//! beside an installed one, never share a staging folder. Folders VoltGet
//! makes at a volume root are Hidden + System and carry a protected ACL
//! (the user, SYSTEM, Administrators). The payload path is chosen once, when
//! the download first starts, and kept in its record, so a later change of
//! folder or category never loses it. If no staging folder can be made the
//! download is kept beside its destination, as earlier builds did: no data
//! is ever risked for a tidy folder.
//!
//! On Windows each of the three folders outside the data folder (`.VoltGet`,
//! `staging`, `<owner>`) is the user's own and private, none of them is a
//! junction, and they are only made where nobody else can rename them
//! aside. Where that cannot be had (a drive whose root gives everyone full
//! control, a folder someone else made under one of the three names) the
//! download is kept beside its destination. On Linux the same rules hold in
//! mode bits and owners: the three folders are 0700 and the user's, none is
//! a symbolic link, and the folder above them is the user's alone to write in.
//!
//! # A recorded path is checked again every time it is used
//!
//! The payload path in a download's record was right when it was chosen.
//! It says nothing about what stands under that path now: between two
//! starts the folder can have been renamed aside and another put under its
//! name, or a junction, by another user of the computer (audit run 3, F15;
//! F2). So a recorded staging folder outside the data folder goes through
//! the checks of a new one, [`check_recorded`], wherever it is taken up
//! again: a resume, a restart, the start of the app, a pre-download's
//! Download Now, a media download's segment folder, and before anything in
//! it is removed (Cancel, Remove, the sweep of data no download owns). One
//! that fails is not written to, not read from, and nothing in it is
//! removed or changed: it may be another user's, or hold the user's own
//! files behind a junction. The download forgets it, with a warning in the
//! log, and goes on from its first byte in a folder chosen and checked now
//! (or beside its file). The Core checks the folder once more where a
//! session prepares it (`Staging::prepare`).
//!
//! The one honest case an earlier build can have left: `.VoltGet` and
//! `staging` of this user's, open to others (every build before b5c3e438),
//! are closed and kept, with the download's bytes. A `<key>` of this user's
//! that is open is closed and kept too (the owner's decision), but what it
//! held for the download is not trusted: others could put files there
//! while it was open, so the download's entries are removed by name and it
//! starts over ([`distrust`]). Another user's folder is always refused.
//!
//! # Legacy partials
//!
//! Downloads started by earlier builds have `<name>.voltget-part` and
//! `<name>.voltget-resume.*` beside the destination. [`migrate`] moves them,
//! crash-safely:
//!
//! 1. the resume files are copied into the metadata folder, and an intent
//!    file recording both locations is written there (synced);
//! 2. the part file is renamed into staging (same volume: no copy);
//! 3. the caller records the new payload path in the download's record;
//! 4. [`finish_migration`] removes the old resume files and the intent.
//!
//! A crash at any point is resolved by [`recover`] from what is on disk: the
//! part renamed means go forward, the part still beside its destination
//! means go back (the copies are dropped; nothing beside it was touched).
//! A move that fails leaves the download exactly as it was, beside its
//! destination, and it resumes from there. Nothing is migrated unless its
//! resume manifest is there too, so a stray file that merely ends in
//! `.voltget-part` is never taken.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use voltget_core::partial;
use voltget_core::resume::ResumeStore;
use voltget_core::storage::{self, Staging};

use crate::dto::DownloadId;

/// Under the data folder: each download's resume state, by id.
pub const META_DIR: &str = "downloads";
/// Under the data folder: payloads of downloads on the same volume.
pub const APP_STAGING_DIR: &str = "staging";
/// At a volume root (or, failing that, in the destination folder).
pub const VOLUME_DIR: &str = storage::VOLUME_DIR;
/// The intent a migration leaves in the metadata folder until it is done.
const INTENT: &str = "migration.json";
/// The staging folders outside the data folder this data folder has used.
const ROOTS_FILE: &str = storage::STAGING_ROOTS_FILE;

/// A download's resume-state folder.
pub fn meta_dir(state_dir: &Path, id: DownloadId) -> PathBuf {
    state_dir.join(META_DIR).join(id.0.to_string())
}

/// What a download's record says about its staging, as the engine takes it.
pub fn of(state_dir: &Path, id: DownloadId, payload: Option<&Path>) -> Staging {
    match payload {
        Some(p) => Staging::Staged { payload: p.to_path_buf(), meta: meta_dir(state_dir, id) },
        None => Staging::Beside,
    }
}

/// Which data folder owns a staging folder shared by the whole volume.
pub fn owner_key(state_dir: &Path) -> String {
    let canonical = state_dir.canonicalize().unwrap_or_else(|_| state_dir.to_path_buf());
    let text = canonical.to_string_lossy().to_lowercase();
    hex::encode(&Sha256::digest(text.as_bytes())[..8])
}

/// Choose where a download to `destination` stages its payload, making the
/// folder if need be. `None` when no staging folder can be made (the
/// destination's volume is not there, or nothing on it is writable): the
/// download then stays beside its destination.
pub fn choose(state_dir: &Path, destination: &Path, id: DownloadId) -> Option<PathBuf> {
    let folder = destination.parent()?;
    std::fs::create_dir_all(folder).ok()?;
    let file = format!("{}.part", id.0);

    // The data folder's own volume: its staging folder, already private.
    let app = state_dir.join(APP_STAGING_DIR);
    if std::fs::create_dir_all(&app).is_ok() && storage::same_volume(folder, &app) {
        return Some(app.join(file));
    }

    // Another volume: a staging folder at its root, else in the folder.
    let key = owner_key(state_dir);
    let mut bases = Vec::new();
    if let Some(root) = storage::volume_root(folder) {
        bases.push(root.join(VOLUME_DIR));
    }
    bases.push(folder.join(VOLUME_DIR));
    for base in bases {
        if let Some(dir) = make_staging(&base, &key) {
            if storage::same_volume(folder, &dir) {
                remember_root(state_dir, &dir);
                return Some(dir.join(&file));
            }
        }
    }
    tracing::warn!(folder = %folder.display(), "no staging folder could be made on this volume; keeping the download beside its file");
    None
}

/// `<base>\staging\<key>` on Windows and Linux: three private folders of this
/// user, none a junction, in a folder nobody else can rename them out of
/// ([`storage::own_volume_staging`] has the rules, and why the last folder
/// is never adopted). `None` when that cannot be had: the download is then
/// kept beside its file. Nothing is made or changed in a place that fails
/// a check, and nothing is removed there.
#[cfg(any(windows, target_os = "linux", target_os = "android"))]
fn make_staging(base: &Path, key: &str) -> Option<PathBuf> {
    match storage::own_volume_staging(base, key) {
        Ok(dir) => Some(dir),
        Err(e) => {
            if std::fs::symlink_metadata(base).is_ok() {
                tracing::warn!(base = %base.display(), error = %e, "this is not a private staging folder of this user; no staging folder is used here");
            } else {
                tracing::debug!(base = %base.display(), error = %e, "cannot make a staging folder here");
            }
            None
        }
    }
}

/// `<base>\staging\<key>`, hidden and private. `None` when it cannot be made.
#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
fn make_staging(base: &Path, key: &str) -> Option<PathBuf> {
    let fresh = !base.exists();
    let dir = base.join("staging").join(key);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::debug!(base = %base.display(), error = %e, "cannot make a staging folder here");
        return None;
    }
    if fresh {
        let _ = storage::hide(base);
    }
    // Private before anything is written into it; a folder we cannot make
    // private is not used.
    if let Err(e) = storage::restrict_to_owner(&dir) {
        tracing::warn!(dir = %dir.display(), error = %e, "could not make the staging folder private; not using it");
        let _ = std::fs::remove_dir(&dir);
        return None;
    }
    Some(dir)
}

fn remember_root(state_dir: &Path, dir: &Path) {
    let file = state_dir.join(ROOTS_FILE);
    let mut roots = known_roots(state_dir);
    if roots.iter().any(|r| r == dir) {
        return;
    }
    roots.push(dir.to_path_buf());
    if let Ok(json) = serde_json::to_vec_pretty(&roots) {
        let tmp = file.with_extension("tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
    }
}

/// Every staging folder this data folder has used: its own and those on
/// other volumes.
pub fn known_roots(state_dir: &Path) -> Vec<PathBuf> {
    std::fs::read(state_dir.join(ROOTS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Windows, at start: every staging folder this data folder recorded on
/// another volume is put through the checks it would get if it were made
/// now (`make_staging`). An earlier build left `.VoltGet` and `staging`
/// there with the volume root's ACL; where they are this user's they are
/// made private here, before any download is resumed from them. Nothing is
/// made: a folder that is not there (its volume is unplugged) is skipped.
///
/// Returns the folders that are there and failed: someone else's folder, or
/// a junction, stands under one of the three names now. No new download
/// will use such a folder.
#[cfg(any(windows, target_os = "linux", target_os = "android"))]
pub fn secure_known_roots(state_dir: &Path) -> Vec<PathBuf> {
    let mut failed = Vec::new();
    for dir in known_roots(state_dir) {
        if !storage::is_owned_staging_dir(&dir) || std::fs::symlink_metadata(&dir).is_err() {
            continue;
        }
        let (Some(key), Some(base)) = (dir.file_name().and_then(|k| k.to_str()), dir.parent().and_then(Path::parent)) else { continue };
        if make_staging(base, key).as_deref() != Some(dir.as_path()) {
            failed.push(dir);
        }
    }
    failed
}

/// What [`check_recorded`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// The folder is what it was when it was chosen: in the data folder, or
    /// three private folders of this user. Use it.
    Good,
    /// Three folders of this user's, private now, but the last one had to
    /// be closed: what it holds for the download is not trusted
    /// ([`distrust`]) before it is used.
    Closed,
    /// Its volume, or the folder its `.VoltGet` was made in, is not there
    /// (a drive unplugged). Nothing can be said and nothing is made: the
    /// record is kept for the day the drive is back, and a start fails
    /// until then, as it always did.
    Away,
    /// It is there and is not a private staging folder of this user's any
    /// more, or the record names no place VoltGet stages in. Why.
    Refused(String),
}

/// Whether a download's recorded payload path may be used again (see the
/// module notes). The checks of a folder made now, applied to the one the
/// record names:
///
/// - the path is whole (absolute, no `..`) and names a payload VoltGet
///   makes (`<digits>.part`);
/// - its folder is the data folder's own staging folder, which is as
///   private as the data folder, or is one of this data folder's staging
///   folders outside it: shaped `…\.VoltGet\staging\<16 hex digits>`, with
///   this data folder's key or listed among the folders it made
///   ([`known_roots`]). A record cannot send a download anywhere else;
/// - for the latter, on Windows, [`storage::own_recorded_staging`]: the
///   folder above `.VoltGet` lets nobody else rename or remove what is in
///   it, and `.VoltGet`, `staging` and the last folder are each a real
///   folder (no junction), this user's own, and private. Folders of this
///   user's that an earlier build (or the user) left open are closed here;
///   another user's folder is refused.
///
/// A folder that has gone while its volume is there (the user removed
/// `.VoltGet`) is made again, private; the download then finds no part file
/// and starts over in it.
pub fn check_recorded(state_dir: &Path, payload: &Path) -> Recorded {
    check_recorded_with(state_dir, payload, &storage::own_recorded_staging)
}

/// [`check_recorded`] with the folders judged by `own` (a stand-in user in
/// tests: this computer has one account).
fn check_recorded_with(state_dir: &Path, payload: &Path, own: &dyn Fn(&Path, &str) -> std::io::Result<(PathBuf, bool)>) -> Recorded {
    use std::path::Component;
    let refused = |why: &str| Recorded::Refused(why.to_string());
    let Some(dir) = payload.parent() else { return refused("the recorded path has no folder") };
    if !payload.is_absolute() || payload.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir)) {
        return refused("the recorded path is not a whole path");
    }
    let named = payload.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".part"));
    if !named.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        return refused("the recorded path names no payload VoltGet makes");
    }
    if same_path(dir, &state_dir.join(APP_STAGING_DIR)) {
        return Recorded::Good;
    }
    let Some((base, key)) = storage::volume_staging_parts(dir) else {
        return refused("the recorded path is in no staging folder VoltGet makes");
    };
    if key != owner_key(state_dir) && !known_roots(state_dir).iter().any(|r| same_path(r, dir)) {
        return refused("the recorded path is in a staging folder this data folder never made");
    }
    let Some(above) = base.parent() else { return refused("the recorded path has no folder above its staging folder") };
    // The folder a path leads to: a download folder may be a junction the
    // user set up. Not there: the drive is away.
    if std::fs::metadata(above).is_err() {
        return Recorded::Away;
    }
    match own(base, key) {
        Ok((found, _)) if !same_path(&found, dir) => refused("the staging folder is not where it was recorded"),
        Ok((_, false)) => Recorded::Good,
        Ok((_, true)) => Recorded::Closed,
        Err(e) => Recorded::Refused(e.to_string()),
    }
}

/// Two paths as Windows compares names: letter case aside.
fn same_path(a: &Path, b: &Path) -> bool {
    let fold = |p: &Path| p.to_string_lossy().to_lowercase();
    a == b || (cfg!(windows) && fold(a) == fold(b))
}

/// Whether what is under a recorded payload path may be removed (Cancel,
/// Remove, the sweep): not when its folder is there and fails
/// [`check_recorded`]. Nothing is made for the asking: a folder that is not
/// there holds nothing to remove.
pub fn may_remove_in(state_dir: &Path, payload: &Path) -> bool {
    let Some(dir) = payload.parent() else { return false };
    if std::fs::symlink_metadata(dir).is_err() {
        return true;
    }
    match check_recorded(state_dir, payload) {
        Recorded::Good | Recorded::Closed => true,
        Recorded::Away => false,
        Recorded::Refused(why) => {
            tracing::warn!(dir = %dir.display(), reason = %why, "a recorded staging folder is not a private folder of this user any more; nothing in it is removed");
            false
        }
    }
}

/// A recorded staging folder whose last folder had to be closed
/// ([`Recorded::Closed`]): while it was open others could put files in it,
/// a part file of their own or a hard link to a file of the user's under
/// the download's part name among them. So nothing it holds for the
/// download is used. Its part file and media folder are removed by name (a
/// link is removed, never followed; what it points at stays) and its resume
/// state, in the data folder, is cleared: the download starts over, in the
/// folder that is private now. `false` when something could not be removed
/// (another program holds it): the folder is then not used.
pub fn distrust(state_dir: &Path, id: DownloadId, payload: &Path, destination: &Path) -> bool {
    let gone = |r: std::io::Result<()>| r.is_ok() || r.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    let media = media_dir(payload);
    let entries = gone(std::fs::remove_file(payload))
        && match std::fs::symlink_metadata(&media) {
            Err(_) => true,
            // A junction or link is removed as itself, never followed.
            Ok(m) if m.file_type().is_symlink() => gone(std::fs::remove_dir(&media)) || gone(std::fs::remove_file(&media)),
            Ok(m) if m.is_dir() => gone(std::fs::remove_dir_all(&media)),
            Ok(_) => gone(std::fs::remove_file(&media)),
        };
    for p in of(state_dir, id, Some(payload)).resume_store(destination).written_paths() {
        let _ = std::fs::remove_file(p);
    }
    entries
}

/// Throw away a download's unfinished data ([`partial::discard_staged`]),
/// but never a file in a recorded staging folder that fails
/// [`check_recorded`]: there only the resume state goes, which is in the
/// data folder, and what is under the recorded path stays as it is.
pub async fn discard(state_dir: &Path, id: DownloadId, payload: Option<&Path>, destination: &Path) {
    let staged = of(state_dir, id, payload);
    if let Some(p) = payload {
        let (st, p) = (state_dir.to_path_buf(), p.to_path_buf());
        if !tokio::task::spawn_blocking(move || may_remove_in(&st, &p)).await.unwrap_or(false) {
            let _ = staged.resume_store(destination).clear().await;
            let _ = tokio::fs::remove_dir(meta_dir(state_dir, id)).await;
            return;
        }
    }
    partial::discard_staged(&staged, destination).await;
}

/// A media download's segment folder beside its staged payload name.
pub fn media_dir(payload: &Path) -> PathBuf {
    payload.with_extension("media")
}

/// Whether an earlier build left this download's unfinished data beside its
/// destination: a resume manifest (or its backup) and a part file. A file
/// under the final name is never taken for it (A-02).
pub fn has_legacy(destination: &Path) -> bool {
    let store = ResumeStore::for_destination(destination);
    let manifest = store.manifest_path().is_file() || store.backup_path().is_file();
    manifest && partial::part_path(destination).is_file()
}

#[derive(Debug, Serialize, Deserialize)]
struct Intent {
    /// Where the data was: the destination it was kept beside.
    destination: PathBuf,
    /// The part file that held it.
    from: PathBuf,
    /// Where it goes.
    payload: PathBuf,
}

impl Intent {
    /// An earlier build moved the file under the final name itself.
    fn in_place(&self) -> bool {
        self.from == self.destination
    }
}

/// How a migration ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Migrated {
    /// Moved: record this payload path.
    To(PathBuf),
    /// Left beside its destination, as it was.
    Kept,
}

/// Move an earlier build's unfinished data into staging (see the module
/// notes). On [`Migrated::To`] the caller records the payload and then calls
/// [`finish_migration`].
pub fn migrate(state_dir: &Path, id: DownloadId, destination: &Path) -> Migrated {
    // An earlier move's note is never written over.
    if unresolved(state_dir, id) || !has_legacy(destination) {
        return Migrated::Kept;
    }
    let Some(payload) = choose(state_dir, destination, id) else { return Migrated::Kept };
    let from = partial::part_path(destination);
    let meta = meta_dir(state_dir, id);
    match try_migrate(&meta, destination, &from, &payload) {
        Ok(()) => {
            tracing::info!(id = %id, from = %from.display(), to = %payload.display(), "moved an unfinished download out of its folder");
            Migrated::To(payload)
        }
        Err(e) => {
            tracing::warn!(id = %id, error = %e, "could not move an unfinished download to staging; it stays where it is");
            rollback(&meta);
            Migrated::Kept
        }
    }
}

fn try_migrate(meta: &Path, destination: &Path, from: &Path, payload: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(meta)?;
    // 1. The resume state, copied (the originals stay until the end).
    let old = ResumeStore::for_destination(destination);
    let new = ResumeStore::in_dir(meta);
    for (a, b) in [
        (old.manifest_path(), new.manifest_path()),
        (old.backup_path(), new.backup_path()),
        (old.written_path(), new.written_path()),
    ] {
        if a.is_file() {
            std::fs::copy(a, b)?;
            // Flushing needs a handle with write access on Windows.
            std::fs::OpenOptions::new().write(true).open(b)?.sync_all()?;
        }
    }
    let intent = Intent { destination: destination.to_path_buf(), from: from.to_path_buf(), payload: payload.to_path_buf() };
    write_synced(&meta.join(INTENT), &serde_json::to_vec(&intent).map_err(std::io::Error::other)?)?;
    // 2. The payload: a rename on its own volume, never over a file.
    partial::place_new(from, payload)?;
    Ok(())
}

/// After the payload is recorded: the old resume files and the intent go.
pub fn finish_migration(state_dir: &Path, id: DownloadId) {
    let meta = meta_dir(state_dir, id);
    let Some(intent) = read_intent(&meta) else { return };
    for p in ResumeStore::for_destination(&intent.destination).written_paths() {
        let _ = std::fs::remove_file(p);
    }
    let _ = std::fs::remove_file(meta.join(INTENT));
}

/// Undo step 1: the copies and the intent. Nothing beside the destination
/// was touched before the rename, so this is all there is to undo.
fn rollback(meta: &Path) {
    let new = ResumeStore::in_dir(meta);
    for p in new.written_paths() {
        let _ = std::fs::remove_file(p);
    }
    let _ = std::fs::remove_file(meta.join(INTENT));
    let _ = std::fs::remove_dir(meta);
}

/// A migration a crash interrupted, resolved from what is on disk. Returns
/// the payload to record when it had got past the rename, `None` when it is
/// undone (or there was none).
pub fn recover(state_dir: &Path, id: DownloadId) -> Option<PathBuf> {
    let meta = meta_dir(state_dir, id);
    let intent = read_intent(&meta)?;
    // The folder the move went to is checked like any recorded one: a part
    // file in a folder that is no longer ours, or that was open to others
    // since (`Closed`: what it holds is not trusted), is not gone forward
    // to. The move is undone; the download starts over. A file that may be a
    // person's own still goes back from one that was open: nothing is read
    // from it.
    let why = match check_recorded(state_dir, &intent.payload) {
        Recorded::Refused(why) if intent.in_place() => {
            // Whose file it is stays written down.
            tracing::warn!(id = %id, payload = %intent.payload.display(), reason = %why, "a file an earlier build had moved from the final name is in a folder that is not a private folder of this user any more; nothing there is touched");
            return None;
        }
        Recorded::Refused(why) => Some(why),
        Recorded::Closed if !intent.in_place() => Some("its last folder was open to other users".to_string()),
        Recorded::Good | Recorded::Closed => None,
        // Its drive is not there: neither is what the move came to. All of it
        // waits for the drive.
        Recorded::Away => return None,
    };
    if let Some(why) = why {
        tracing::warn!(id = %id, payload = %intent.payload.display(), reason = %why, "the staging folder a move was going to is not a private folder of this user any more; the move is dropped and nothing there is touched");
        rollback(&meta);
        return None;
    }
    if intent.in_place() && intent.payload.is_file() {
        // An earlier build moved what it found under the final name, which
        // may be a person's own file: it goes back there, or beside what is
        // there now. If it cannot, it all stays for the next start.
        let back = voltget_core::naming::first_free(&intent.destination, voltget_core::naming::exists);
        let folder = back.parent().map_or(Ok(()), std::fs::create_dir_all);
        match folder.and_then(|()| partial::place_new(&intent.payload, &back)) {
            Ok(()) => {
                tracing::warn!(id = %id, at = %back.display(), "a file an earlier build had moved from the final name was put back; the download starts over");
                rollback(&meta);
            }
            Err(e) => tracing::warn!(id = %id, payload = %intent.payload.display(), error = %e, "a file an earlier build had moved from the final name could not be put back; tried again at the next start"),
        }
        return None;
    }
    if intent.payload.is_file() && !intent.from.is_file() {
        tracing::info!(id = %id, "completing a move to staging a crash interrupted");
        Some(intent.payload)
    } else {
        tracing::info!(id = %id, "undoing a move to staging a crash interrupted; the download stays beside its file");
        rollback(&meta);
        None
    }
}

/// Whether [`recover`] could not resolve an interrupted move yet: what is at
/// the download's staging name may be a person's own file, so nothing is
/// staged there.
pub fn unresolved(state_dir: &Path, id: DownloadId) -> bool {
    meta_dir(state_dir, id).join(INTENT).exists()
}

/// Whether what is at the download's staging name was moved there from the
/// final name by an earlier build, and may be a person's own file: it is not
/// the download's to go on with, to write over or to remove, only to put back
/// ([`recover`]).
pub fn taken_in_place(state_dir: &Path, id: DownloadId) -> bool {
    read_intent(&meta_dir(state_dir, id)).is_some_and(|i| i.in_place())
}

/// The resume files an earlier build kept beside `destination`, once their part
/// file is gone and the download from `url` goes on in staging: they would say
/// for good that its own name is taken. Another download's stay.
pub async fn drop_leftover(destination: &Path, url: &str) {
    let old = ResumeStore::for_destination(destination);
    if partial::part_path(destination).exists() || !old.manifest_path().exists() {
        return;
    }
    if matches!(old.load().await, Ok(Some(m)) if m.published.is_none() && !url.is_empty() && m.source_url.ends_with(url)) {
        let _ = old.clear().await;
    }
}

/// Remove a finished download's folder in the data folder; not while it says
/// whose the file in staging is ([`taken_in_place`]).
pub fn drop_meta(state_dir: &Path, id: DownloadId) {
    if !taken_in_place(state_dir, id) {
        let _ = std::fs::remove_dir_all(meta_dir(state_dir, id));
    }
}

fn read_intent(meta: &Path) -> Option<Intent> {
    std::fs::read(meta.join(INTENT)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

/// Staged payloads and metadata folders no download owns any more: the
/// record was removed while its data was kept, or a crash came between
/// removing a download and its data. Only VoltGet's own names, only in its
/// own folders (this data folder's staging folders, keyed by owner): an
/// `<id>.part` whose id is no download's, a `downloads\<id>` folder likewise.
/// Of a download in `finished` (its file has its name, and its record says
/// so) the payload goes too: it could not be removed in its time. One that may
/// be a person's own file ([`taken_in_place`]) is put back, never removed.
/// Returns how many were removed.
pub fn sweep_orphans(state_dir: &Path, live: &std::collections::HashSet<u64>, finished: &std::collections::HashSet<u64>) -> usize {
    let mut removed = 0;
    let wanted = |id: &u64| live.contains(id) && !finished.contains(id);
    let mut roots = known_roots(state_dir);
    roots.push(state_dir.join(APP_STAGING_DIR));
    for root in roots {
        // Only in a folder that is still ours: in one that fails the check
        // of a recorded folder nothing is removed, whatever its name.
        if std::fs::symlink_metadata(&root).is_err() || !may_remove_in(state_dir, &root.join("0.part")) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(id) = name.strip_suffix(".part").and_then(|n| n.parse::<u64>().ok()) {
                if wanted(&id) {
                    continue;
                }
                if taken_in_place(state_dir, DownloadId(id)) {
                    recover(state_dir, DownloadId(id));
                } else if std::fs::remove_file(e.path()).is_ok() {
                    removed += 1;
                }
            } else if let Some(id) = name.strip_suffix(".media").and_then(|n| n.parse::<u64>().ok()) {
                if !wanted(&id) && e.path().is_dir() && std::fs::remove_dir_all(e.path()).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(state_dir.join(META_DIR)) {
        for e in entries.flatten() {
            let Some(id) = e.file_name().to_str().and_then(|n| n.parse::<u64>().ok()) else { continue };
            // An interrupted migration is never swept: its intent names data
            // beside a destination that recovery still needs.
            if !live.contains(&id) && !e.path().join(INTENT).exists() && std::fs::remove_dir_all(e.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn scratch(tag: &str) -> Scratch {
        let d = std::env::temp_dir().join(format!("voltget-staging-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }

    /// A download an earlier build left: part file and manifest beside it.
    fn legacy(dest: &Path, body: &[u8]) {
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(partial::part_path(dest), body).unwrap();
        let store = ResumeStore::for_destination(dest);
        std::fs::write(store.manifest_path(), b"{\"manifest\":1}").unwrap();
        std::fs::write(store.backup_path(), b"{\"backup\":1}").unwrap();
    }

    fn beside(dest: &Path) -> Vec<String> {
        let mut v: Vec<String> =
            std::fs::read_dir(dest.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    #[test]
    fn a_download_on_the_data_volume_stages_in_the_data_folder() {
        let s = scratch("choose");
        let state = s.0.join("data");
        let dest = s.0.join("Downloads").join("film.mkv");
        let p = choose(&state, &dest, DownloadId(7)).unwrap();
        assert_eq!(p, state.join(APP_STAGING_DIR).join("7.part"));
        assert!(storage::same_volume(dest.parent().unwrap(), p.parent().unwrap()));
        assert_eq!(meta_dir(&state, DownloadId(7)), state.join("downloads").join("7"));
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn chmod(p: &Path, m: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }

    /// A download folder of this user's alone, as on another disk.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn own_folder(s: &Scratch, name: &str) -> PathBuf {
        let d = s.0.join(name);
        std::fs::create_dir_all(&d).unwrap();
        chmod(&d, 0o755);
        d
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_staging_folder_in_a_download_folder_is_private_all_the_way_down() {
        let s = scratch("private");
        let folder = own_folder(&s, "disk");
        let base = folder.join(VOLUME_DIR);
        let dir = make_staging(&base, "0123456789abcdef").expect("a staging folder");
        assert_eq!(dir, base.join("staging").join("0123456789abcdef"));
        for p in [&base, &base.join("staging"), &dir] {
            assert_eq!(mode(p), 0o700, "{}", p.display());
        }
        // Asked again, it is the same folder, and what is in it stays.
        std::fs::write(dir.join("7.part"), b"data").unwrap();
        assert_eq!(make_staging(&base, "0123456789abcdef"), Some(dir.clone()));
        assert_eq!(std::fs::read(dir.join("7.part")).unwrap(), b"data");
        // Another data folder of the same user: its own private folder.
        let other = make_staging(&base, "fedcba9876543210").unwrap();
        assert_eq!(mode(&other), 0o700);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn folders_an_earlier_build_left_open_are_closed_before_they_are_used() {
        let s = scratch("earlier");
        let folder = own_folder(&s, "disk");
        let base = folder.join(VOLUME_DIR);
        let dir = base.join("staging").join("0123456789abcdef");
        std::fs::create_dir_all(&dir).unwrap();
        for p in [&base, &base.join("staging"), &dir] {
            chmod(p, 0o775);
        }
        std::fs::write(dir.join("3.part"), b"kept").unwrap();
        // The last folder, where the payloads lie: an open one was never
        // made by VoltGet, so a new download refuses it and changes nothing.
        assert_eq!(make_staging(&base, "0123456789abcdef"), None);
        assert_eq!(mode(&dir), 0o775);
        chmod(&dir, 0o700);
        assert_eq!(make_staging(&base, "0123456789abcdef"), Some(dir.clone()));
        for p in [&base, &base.join("staging"), &dir] {
            assert_eq!(mode(p), 0o700, "{}", p.display());
        }
        assert_eq!(std::fs::read(dir.join("3.part")).unwrap(), b"kept");
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_link_planted_where_a_staging_folder_belongs_is_never_followed() {
        let key = "0123456789abcdef";
        // What the link points at: a folder of this user's, with a file.
        for planted in [0, 1, 2] {
            let s = scratch(&format!("planted{planted}"));
            let folder = own_folder(&s, "disk");
            let victim = own_folder(&s, "victim");
            std::fs::write(victim.join("mine.txt"), b"mine").unwrap();
            let base = folder.join(VOLUME_DIR);
            let at = match planted {
                0 => base.clone(),
                1 => {
                    std::fs::create_dir(&base).unwrap();
                    base.join("staging")
                }
                _ => {
                    std::fs::create_dir_all(base.join("staging")).unwrap();
                    base.join("staging").join(key)
                }
            };
            std::os::unix::fs::symlink(&victim, &at).unwrap();
            assert_eq!(make_staging(&base, key), None, "a link at level {planted} is refused");
            assert_eq!(mode(&victim), 0o755, "level {planted}: the folder behind the link keeps its mode");
            let inside: Vec<_> = std::fs::read_dir(&victim).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(inside, vec![std::ffi::OsString::from("mine.txt")], "level {planted}: nothing was made behind the link");
            assert!(std::fs::symlink_metadata(&at).unwrap().file_type().is_symlink(), "level {planted}: the link was not removed either");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_folder_others_can_write_in_holds_no_staging_folder() {
        let s = scratch("shared");
        // Shared with a group, with everyone, and with the sticky bit as
        // /tmp has it: in none of them, and nothing is made there.
        for m in [0o775, 0o777, 0o1777] {
            let folder = own_folder(&s, &format!("shared-{m:o}"));
            chmod(&folder, m);
            assert_eq!(make_staging(&folder.join(VOLUME_DIR), "0123456789abcdef"), None, "{m:o}");
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0, "{m:o}: nothing was made in it");
        }
        // The real one, when this is not root: another user's folder.
        // (`choose` then keeps the download beside its file.)
        if std::fs::metadata("/tmp").map(|m| std::os::unix::fs::MetadataExt::uid(&m)).ok() != std::fs::metadata(&s.0).map(|m| std::os::unix::fs::MetadataExt::uid(&m)).ok() {
            let name = format!(".VoltGet-test-{}", std::process::id());
            assert_eq!(make_staging(&Path::new("/tmp").join(&name), "0123456789abcdef"), None);
            assert!(!Path::new("/tmp").join(&name).exists());
        }
    }

    /// What is in a folder, sorted, without following anything.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    /// A paused download's staged payload in `<disk>/.VoltGet/staging/<key>`
    /// as `choose` makes it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn paused(s: &Scratch) -> (PathBuf, PathBuf) {
        let folder = own_folder(s, "disk");
        let dir = make_staging(&folder.join(VOLUME_DIR), "0123456789abcdef").unwrap();
        let payload = dir.join("7.part");
        std::fs::write(&payload, b"kept").unwrap();
        let state = s.0.join("data");
        std::fs::create_dir_all(&state).unwrap();
        remember_root(&state, &dir);
        (state, payload)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn an_intact_recorded_staging_folder_is_taken_up_again() {
        let s = scratch("intact");
        let (state, payload) = paused(&s);
        assert_eq!(check_recorded(&state, &payload), Recorded::Good, "an intact folder resumes");
        assert_eq!(std::fs::read(&payload).unwrap(), b"kept");
        assert_eq!(check_recorded(&state, &state.join(APP_STAGING_DIR).join("7.part")), Recorded::Good);
        // A record that names no place VoltGet stages in sends nothing there.
        assert!(matches!(check_recorded(&state, &s.0.join("disk").join("film.mkv.voltget-part")), Recorded::Refused(_)));
        // Gone (the disk was emptied): made again, private (N2).
        std::fs::remove_dir_all(s.0.join("disk").join(VOLUME_DIR)).unwrap();
        assert_eq!(check_recorded(&state, &payload), Recorded::Good, "a staging folder that is gone is made again");
        let dir = payload.parent().unwrap();
        for p in [dir.parent().unwrap().parent().unwrap(), dir.parent().unwrap(), dir] {
            assert_eq!(mode(p), 0o700, "{}", p.display());
        }
    }

    /// The same rules as on Windows: a folder of this user's above the last
    /// is closed and its bytes are kept; the last one is closed and what it
    /// held is not trusted; a folder above that others can write in is refused.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_recorded_staging_folder_opened_to_others_is_closed_or_refused() {
        let key = "0123456789abcdef";
        for (level, m) in [(0, 0o775), (1, 0o777), (2, 0o750), (2, 0o705), (3, 0o777)] {
            let s = scratch(&format!("opened{level}-{m:o}"));
            let (state, payload) = paused(&s);
            let base = s.0.join("disk").join(VOLUME_DIR);
            let at = match level {
                0 => s.0.join("disk"),
                1 => base.clone(),
                2 => base.join("staging").join(key),
                _ => base.join("staging"),
            };
            chmod(&at, m);
            let found = check_recorded(&state, &payload);
            match level {
                0 => {
                    assert!(matches!(found, Recorded::Refused(_)), "{found:?}");
                    assert_eq!(mode(&at), m, "the check changed nothing");
                    chmod(&at, 0o755);
                }
                2 => {
                    assert_eq!(found, Recorded::Closed, "opened {m:o}");
                    assert_eq!(mode(&at), 0o700);
                }
                _ => {
                    assert_eq!(found, Recorded::Good, "level {level}");
                    assert_eq!(mode(&at), 0o700);
                }
            }
            assert_eq!(std::fs::read(&payload).unwrap(), b"kept", "level {level}: the payload is untouched");
            // Another user's: the same folders, asked about as another user.
            let other = std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(&payload).unwrap()).wrapping_add(1);
            let theirs = check_recorded_with(&state, &payload, &|b, k| storage::own_recorded_staging_for(b, k, other));
            assert!(matches!(theirs, Recorded::Refused(_)), "{theirs:?}");
        }
    }

    /// What an open last folder held is removed by name, never through a link.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn what_an_open_folder_held_is_removed_by_name_only_on_linux() {
        let s = scratch("distrust");
        let (state, payload) = paused(&s);
        let victim = own_folder(&s, "victim");
        std::fs::write(victim.join("mine.bin"), b"mine").unwrap();
        std::fs::remove_file(&payload).unwrap();
        std::os::unix::fs::symlink(victim.join("mine.bin"), &payload).unwrap();
        std::os::unix::fs::symlink(&victim, media_dir(&payload)).unwrap();
        assert!(distrust(&state, DownloadId(7), &payload, &s.0.join("film.mkv")));
        assert_eq!(names(payload.parent().unwrap()), Vec::<String>::new());
        assert_eq!(std::fs::read(victim.join("mine.bin")).unwrap(), b"mine");
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_recorded_staging_folder_swapped_for_a_link_is_refused_and_nothing_behind_it_is_touched() {
        let key = "0123456789abcdef";
        for level in [0, 1, 2] {
            let s = scratch(&format!("swapped{level}"));
            let (state, payload) = paused(&s);
            // What the link points at: a folder of this user's, private, with
            // a file under the payload's own name.
            let victim = own_folder(&s, "victim");
            chmod(&victim, 0o700);
            std::fs::write(victim.join("7.part"), b"theirs").unwrap();
            let base = s.0.join("disk").join(VOLUME_DIR);
            let at = match level {
                0 => base.clone(),
                1 => base.join("staging"),
                _ => base.join("staging").join(key),
            };
            std::fs::rename(&at, s.0.join("aside")).unwrap();
            std::os::unix::fs::symlink(&victim, &at).unwrap();
            assert!(matches!(check_recorded(&state, &payload), Recorded::Refused(_)), "level {level}: a link is refused");
            // Nor deleted through: Remove, Cancel and the start-up sweep.
            std::fs::create_dir_all(victim.join("7.media")).unwrap();
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(discard(&state, DownloadId(7), Some(&payload), &s.0.join("film.mkv")));
            assert_eq!(sweep_orphans(&state, &Default::default(), &Default::default()), 0, "level {level}: nothing is swept through a link");
            assert!(victim.join("7.media").is_dir(), "level {level}");
            std::fs::remove_dir(victim.join("7.media")).unwrap();
            assert_eq!(names(&victim), vec!["7.part".to_string()], "level {level}: nothing was made behind the link");
            assert_eq!(std::fs::read(victim.join("7.part")).unwrap(), b"theirs", "level {level}");
            assert_eq!(mode(&victim), 0o700, "level {level}");
            assert!(std::fs::symlink_metadata(&at).unwrap().file_type().is_symlink(), "level {level}: the link was not removed");
            // The start-up pass changes nothing either. A link in place of
            // the last folder is reported; one higher up leaves no folder at
            // the recorded path, which it skips as a disk that is not there.
            let failed = secure_known_roots(&state);
            if level == 2 {
                assert_eq!(failed, vec![payload.parent().unwrap().to_path_buf()]);
            }
            assert_eq!(names(&victim), vec!["7.part".to_string()], "level {level}");
            assert_eq!(mode(&victim), 0o700, "level {level}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_recorded_staging_folder_replaced_by_a_file_is_refused() {
        // The last folder replaced by a file.
        let s = scratch("replaced-file");
        let (state, payload) = paused(&s);
        let dir = payload.parent().unwrap().to_path_buf();
        std::fs::rename(&dir, s.0.join("aside")).unwrap();
        std::fs::write(&dir, b"not a folder").unwrap();
        assert!(matches!(check_recorded(&state, &payload), Recorded::Refused(_)));
        assert_eq!(std::fs::read(&dir).unwrap(), b"not a folder");
        // (The payload itself replaced by a link: `disk::open_part` refuses it.)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn recorded_staging_folders_left_open_by_an_earlier_build_are_closed_at_start() {
        let s = scratch("closed-at-start");
        let (state, payload) = paused(&s);
        let dir = payload.parent().unwrap();
        let base = dir.parent().unwrap().parent().unwrap();
        for p in [base, dir.parent().unwrap()] {
            chmod(p, 0o775);
        }
        assert!(secure_known_roots(&state).is_empty(), "this user's own folders are closed, not refused");
        for p in [base, dir.parent().unwrap(), dir] {
            assert_eq!(mode(p), 0o700, "{}", p.display());
        }
        assert_eq!(check_recorded(&state, &payload), Recorded::Good, "and then resumed from");
        // A recorded folder whose disk is not there is skipped, and nothing
        // is made for it.
        std::fs::remove_dir_all(s.0.join("disk")).unwrap();
        assert!(secure_known_roots(&state).is_empty());
        assert!(!s.0.join("disk").exists());
    }

    #[cfg(windows)]
    const KEY: &str = "0123456789abcdef";

    #[cfg(windows)]
    fn icacls(p: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("icacls").arg(p).args(args).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "icacls {} {args:?}: {text}", p.display());
        text
    }

    /// A folder with the ACL of a data drive's root as Windows formats it:
    /// every signed-in user may modify (and so make, and rename, folders
    /// there); only SYSTEM and Administrators have full control.
    #[cfg(windows)]
    fn drive_root(s: &Scratch, name: &str) -> PathBuf {
        let d = s.0.join(name);
        std::fs::create_dir_all(&d).unwrap();
        icacls(
            &d,
            &[
                "/inheritance:r",
                "/grant",
                "*S-1-5-32-544:(F)",
                "*S-1-5-32-544:(OI)(CI)(IO)(F)",
                "*S-1-5-18:(F)",
                "*S-1-5-18:(OI)(CI)(IO)(F)",
                "*S-1-5-11:(M)",
                "*S-1-5-11:(OI)(CI)(IO)(M)",
                "*S-1-5-32-545:(RX)",
                "*S-1-5-32-545:(OI)(CI)(IO)(GR,GE)",
            ],
        );
        d
    }

    /// Whether a folder that is there is this user's and private: owned by
    /// the user, a protected ACL, nobody named but the user, SYSTEM and
    /// Administrators. Asking changes nothing.
    #[cfg(windows)]
    fn is_private(p: &Path) -> bool {
        p.is_dir() && storage::own_dir(p, true).is_ok()
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        let out = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(link).arg(target).output().unwrap();
        assert!(out.status.success(), "mklink /J: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[cfg(windows)]
    fn attributes(p: &Path) -> u32 {
        use std::os::windows::fs::MetadataExt;
        std::fs::symlink_metadata(p).unwrap().file_attributes()
    }

    #[cfg(windows)]
    #[test]
    fn at_a_drive_root_each_of_the_three_folders_is_private() {
        let s = scratch("private");
        let disk = drive_root(&s, "disk");
        let base = disk.join(VOLUME_DIR);
        let dir = make_staging(&base, KEY).expect("a staging folder");
        assert_eq!(dir, base.join("staging").join(KEY));
        for p in [&base, &base.join("staging"), &dir] {
            assert!(is_private(p), "{}: {}", p.display(), icacls(p, &[]));
        }
        assert_eq!(attributes(&base) & 0x6, 0x6, "hidden and system");
        // Asked again, it is the same folder, and what is in it stays.
        std::fs::write(dir.join("7.part"), b"data").unwrap();
        assert_eq!(make_staging(&base, KEY), Some(dir.clone()));
        assert_eq!(std::fs::read(dir.join("7.part")).unwrap(), b"data");
        // Another data folder of the same user: its own private folder.
        let other = make_staging(&base, "fedcba9876543210").unwrap();
        assert!(is_private(&other));
    }

    #[cfg(windows)]
    #[test]
    fn folders_an_earlier_build_left_open_are_closed_before_they_are_used() {
        let s = scratch("earlier");
        let disk = drive_root(&s, "disk");
        let base = disk.join(VOLUME_DIR);
        // As builds up to 9e0f4b83 made them: `.VoltGet` and `staging` with
        // what they inherit from the root, the last folder private.
        let dir = base.join("staging").join(KEY);
        std::fs::create_dir_all(&dir).unwrap();
        storage::restrict_to_owner(&dir).unwrap();
        std::fs::write(dir.join("3.part"), b"kept").unwrap();
        assert!(!is_private(&base) && !is_private(&base.join("staging")) && is_private(&dir));

        assert_eq!(make_staging(&base, KEY), Some(dir.clone()));
        for p in [&base, &base.join("staging"), &dir] {
            assert!(is_private(p), "{}: {}", p.display(), icacls(p, &[]));
        }
        assert_eq!(std::fs::read(dir.join("3.part")).unwrap(), b"kept");
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_under_our_key_that_was_never_private_is_not_used() {
        let s = scratch("planted-key");
        let disk = drive_root(&s, "disk");
        let base = disk.join(VOLUME_DIR);
        // What another account can make before the first download to this
        // volume, or put there after renaming ours aside: a folder under
        // this user's key, with a part file in it.
        let dir = base.join("staging").join(KEY);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("1.part"), b"planted").unwrap();
        let before = icacls(&dir, &[]);

        assert_eq!(make_staging(&base, KEY), None, "a folder that was never private is not adopted");
        assert_eq!(std::fs::read(dir.join("1.part")).unwrap(), b"planted", "and nothing in it is touched");
        assert_eq!(icacls(&dir, &[]), before, "nor its permissions");
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_planted_where_a_staging_folder_belongs_is_never_followed() {
        for planted in [0, 1, 2] {
            let s = scratch(&format!("junction{planted}"));
            let disk = drive_root(&s, "disk");
            // What the junction points at: a folder of this user's, with a file.
            let victim = s.0.join("victim");
            std::fs::create_dir_all(&victim).unwrap();
            std::fs::write(victim.join("mine.txt"), b"mine").unwrap();
            let before = icacls(&victim, &[]);
            let base = disk.join(VOLUME_DIR);
            let at = match planted {
                0 => base.clone(),
                1 => {
                    std::fs::create_dir(&base).unwrap();
                    base.join("staging")
                }
                _ => {
                    std::fs::create_dir_all(base.join("staging")).unwrap();
                    base.join("staging").join(KEY)
                }
            };
            junction(&at, &victim);
            assert_eq!(make_staging(&base, KEY), None, "a junction at level {planted} is refused");
            assert_eq!(icacls(&victim, &[]), before, "level {planted}: the folder behind the junction keeps its permissions");
            let inside: Vec<_> = std::fs::read_dir(&victim).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(inside, vec![std::ffi::OsString::from("mine.txt")], "level {planted}: nothing was made behind the junction");
            assert_ne!(attributes(&at) & 0x400, 0, "level {planted}: the junction was not removed either");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_others_can_take_things_out_of_holds_no_staging_folder() {
        let s = scratch("shared");
        // Full control for everyone (the root of a drive formatted
        // elsewhere), "delete subfolders and files" for every signed-in
        // user, and the right to change the permissions: in none of them,
        // and nothing is made there. (`choose` then tries the download
        // folder, and failing that keeps the download beside its file.)
        for (name, grant) in [("everyone-full", "*S-1-1-0:(OI)(CI)(F)"), ("users-delete-child", "*S-1-5-11:(DC)"), ("users-change-acl", "*S-1-5-11:(WDAC)")] {
            let folder = drive_root(&s, name);
            icacls(&folder, &["/grant", grant]);
            assert_eq!(make_staging(&folder.join(VOLUME_DIR), KEY), None, "{name}: {}", icacls(&folder, &[]));
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0, "{name}: nothing was made in it");
        }
    }

    #[cfg(windows)]
    #[test]
    fn recorded_staging_folders_are_checked_again_at_start_and_closed() {
        let s = scratch("recheck");
        let state = s.0.join("data");
        std::fs::create_dir_all(&state).unwrap();
        let key = owner_key(&state);
        // One as an earlier build made and recorded it: only the last
        // folder private.
        let base = drive_root(&s, "disk").join(VOLUME_DIR);
        let dir = base.join("staging").join(&key);
        std::fs::create_dir_all(&dir).unwrap();
        storage::restrict_to_owner(&dir).unwrap();
        std::fs::write(dir.join("4.part"), b"kept").unwrap();
        remember_root(&state, &dir);
        // One on a volume that is not there now.
        let unplugged = s.0.join("unplugged").join(VOLUME_DIR).join("staging").join(&key);
        remember_root(&state, &unplugged);
        // One where a folder that was never private stands under our key.
        let planted = drive_root(&s, "disk2").join(VOLUME_DIR).join("staging").join(&key);
        std::fs::create_dir_all(&planted).unwrap();
        std::fs::write(planted.join("4.part"), b"planted").unwrap();
        remember_root(&state, &planted);
        // And an entry that is no staging folder at all.
        let other = s.0.join("Documents");
        std::fs::create_dir_all(&other).unwrap();
        remember_root(&state, &other);
        let other_before = icacls(&other, &[]);

        assert_eq!(secure_known_roots(&state), vec![planted.clone()]);
        for p in [&base, &base.join("staging"), &dir] {
            assert!(is_private(p), "{}: {}", p.display(), icacls(p, &[]));
        }
        assert_eq!(std::fs::read(dir.join("4.part")).unwrap(), b"kept");
        assert!(!s.0.join("unplugged").exists(), "nothing is made for a volume that is not there");
        assert_eq!(std::fs::read(planted.join("4.part")).unwrap(), b"planted");
        assert!(!is_private(&planted));
        assert_eq!(icacls(&other, &[]), other_before);
        // Asked again: the same answer, nothing more to do.
        assert_eq!(secure_known_roots(&state), vec![planted]);
    }

    /// Audit run 3, F15: a recorded payload path is used again only as a
    /// folder made now would be ([`check_recorded`]).
    #[cfg(windows)]
    #[test]
    fn a_recorded_path_is_used_again_only_as_a_new_folder_would_be() {
        let s = scratch("recorded");
        let state = s.0.join("data");
        std::fs::create_dir_all(state.join(APP_STAGING_DIR)).unwrap();
        let key = owner_key(&state);
        // The data folder's own staging folder.
        assert_eq!(check_recorded(&state, &state.join(APP_STAGING_DIR).join("3.part")), Recorded::Good);
        // Three private folders of this user's: used, nothing changed.
        let base = drive_root(&s, "disk").join(VOLUME_DIR);
        let dir = make_staging(&base, &key).unwrap();
        let levels = [base.clone(), base.join("staging"), dir.clone()];
        std::fs::write(dir.join("3.part"), b"kept").unwrap();
        assert_eq!(check_recorded(&state, &dir.join("3.part")), Recorded::Good);
        assert_eq!(std::fs::read(dir.join("3.part")).unwrap(), b"kept");
        // Its last folder opened to others since: closed, and said so.
        icacls(&dir, &["/grant", "*S-1-5-11:(OI)(CI)(M)"]);
        assert!(!is_private(&dir));
        assert_eq!(check_recorded(&state, &dir.join("3.part")), Recorded::Closed);
        assert!(is_private(&dir), "{}", icacls(&dir, &[]));
        assert_eq!(check_recorded(&state, &dir.join("3.part")), Recorded::Good, "private from then on");
        // Gone while its volume is there: made again, private.
        std::fs::remove_dir_all(&base).unwrap();
        assert_eq!(check_recorded(&state, &dir.join("3.part")), Recorded::Good);
        for p in &levels {
            assert!(is_private(p), "{}: {}", p.display(), icacls(p, &[]));
        }
        // Its drive away: nothing can be said, and nothing is made.
        let away = s.0.join("unplugged").join(VOLUME_DIR).join("staging").join(&key).join("3.part");
        assert_eq!(check_recorded(&state, &away), Recorded::Away);
        assert!(!s.0.join("unplugged").exists());
        // A junction under the last folder's name: refused, not followed.
        let victim = s.0.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::rename(&dir, dir.with_extension("aside")).unwrap();
        junction(&dir, &victim);
        assert!(matches!(check_recorded(&state, &dir.join("3.part")), Recorded::Refused(_)));
        assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 0);
        // Records that name nothing VoltGet makes, or another data folder's
        // staging folder: refused, and nothing is made for them.
        let elsewhere = drive_root(&s, "disk2").join(VOLUME_DIR).join("staging").join("fedcba9876543210").join("3.part");
        for bad in [
            levels[1].join(&key).join("notes.txt"),
            levels[1].join(&key).join("..").join(&key).join("3.part"),
            PathBuf::from(format!(r".VoltGet\staging\{key}\3.part")),
            s.0.join("Documents").join("3.part"),
            elsewhere.clone(),
        ] {
            assert!(matches!(check_recorded(&state, &bad), Recorded::Refused(_)), "{}", bad.display());
        }
        assert!(!s.0.join("Documents").exists() && !s.0.join("disk2").join(VOLUME_DIR).exists());
        // Another data folder's key that this one made and listed (a data
        // folder moved since) is still its own.
        remember_root(&state, elsewhere.parent().unwrap());
        assert_eq!(check_recorded(&state, &elsewhere), Recorded::Good);
    }

    /// Another user's recorded staging folder is refused, and nothing in it
    /// or about it is changed. This computer has one account: the folders
    /// are the test user's own, judged as a stand-in user (a SID that names
    /// no account). For that user every folder here is someone else's, and
    /// the first one judged (the folder above `.VoltGet`) already refuses;
    /// the owner check of the last folder itself is `voltget-core`'s
    /// `storage::tests::a_recorded_last_folder_of_this_users_is_closed_and_another_users_is_refused`.
    #[cfg(windows)]
    #[test]
    fn another_users_recorded_staging_folder_is_refused_and_left_as_it_is() {
        const STAND_IN: &str = "S-1-5-21-1111111111-2222222222-3333333333-1999";
        let s = scratch("stand-in");
        let state = s.0.join("data");
        std::fs::create_dir_all(&state).unwrap();
        let key = owner_key(&state);
        let base = drive_root(&s, "disk").join(VOLUME_DIR);
        // As an earlier build left it: the two upper folders open.
        let dir = base.join("staging").join(&key);
        std::fs::create_dir_all(&dir).unwrap();
        storage::restrict_to_owner(&dir).unwrap();
        std::fs::write(dir.join("3.part"), b"theirs").unwrap();
        let levels = [base.clone(), base.join("staging"), dir.clone()];
        let before: Vec<String> = levels.iter().map(|p| icacls(p, &[])).collect();
        let found = check_recorded_with(&state, &dir.join("3.part"), &|b, k| storage::own_recorded_staging_for(b, k, STAND_IN));
        assert!(matches!(found, Recorded::Refused(_)), "{found:?}");
        assert_eq!(levels.iter().map(|p| icacls(p, &[])).collect::<Vec<_>>(), before, "nothing about it changed");
        assert_eq!(std::fs::read(dir.join("3.part")).unwrap(), b"theirs");
    }

    /// What a last folder that was open held for a download is removed by
    /// name only: a hard link to a file of the user's under the part's name
    /// loses that name and the file stays whole; a junction under the media
    /// folder's name is removed and the folder it points at stays.
    #[cfg(windows)]
    #[test]
    fn what_an_open_folder_held_for_a_download_is_removed_by_name_only() {
        let s = scratch("distrust");
        let state = s.0.join("data");
        let dest = s.0.join("Downloads").join("a.bin");
        let dir = s.0.join("key");
        std::fs::create_dir_all(&dir).unwrap();
        let mine = s.0.join("mine.txt");
        std::fs::write(&mine, b"the user's own").unwrap();
        std::fs::hard_link(&mine, dir.join("3.part")).unwrap();
        let elsewhere = s.0.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("seg1"), b"segment").unwrap();
        junction(&dir.join("3.media"), &elsewhere);
        let meta = meta_dir(&state, DownloadId(3));
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(ResumeStore::in_dir(&meta).manifest_path(), b"{}").unwrap();

        assert!(distrust(&state, DownloadId(3), &dir.join("3.part"), &dest));
        assert!(std::fs::symlink_metadata(dir.join("3.part")).is_err() && std::fs::symlink_metadata(dir.join("3.media")).is_err());
        assert_eq!(std::fs::read(&mine).unwrap(), b"the user's own");
        assert_eq!(std::fs::read(elsewhere.join("seg1")).unwrap(), b"segment");
        assert!(!ResumeStore::in_dir(&meta).manifest_path().exists(), "no byte of it is trusted");
        // A media folder of its own goes whole.
        std::fs::create_dir_all(dir.join("3.media").join("seg")).unwrap();
        assert!(distrust(&state, DownloadId(3), &dir.join("3.part"), &dest));
        assert!(!dir.join("3.media").exists());
    }

    #[test]
    fn owners_differ_by_data_folder_and_stay_the_same_for_one() {
        let s = scratch("owner");
        let (a, b) = (s.0.join("a"), s.0.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        assert_eq!(owner_key(&a), owner_key(&a));
        assert_ne!(owner_key(&a), owner_key(&b));
        assert_eq!(owner_key(&a).len(), 16);
    }

    #[test]
    fn a_legacy_partial_moves_to_staging_and_the_folder_is_left_clean() {
        let s = scratch("migrate");
        let state = s.0.join("data");
        let dest = s.0.join("Downloads").join("setup.zip");
        legacy(&dest, b"half of it");
        std::fs::write(s.0.join("Downloads").join("other.txt"), b"the user's").unwrap();

        let Migrated::To(payload) = migrate(&state, DownloadId(3), &dest) else { panic!("not migrated") };
        assert_eq!(std::fs::read(&payload).unwrap(), b"half of it");
        let meta = meta_dir(&state, DownloadId(3));
        assert_eq!(std::fs::read(ResumeStore::in_dir(&meta).manifest_path()).unwrap(), b"{\"manifest\":1}");
        assert_eq!(std::fs::read(ResumeStore::in_dir(&meta).backup_path()).unwrap(), b"{\"backup\":1}");
        // Until the payload is recorded, the old resume files stay.
        assert!(ResumeStore::for_destination(&dest).manifest_path().exists());
        finish_migration(&state, DownloadId(3));
        assert_eq!(beside(&dest), vec!["other.txt".to_string()]);
        assert!(!meta.join(INTENT).exists());
        assert_eq!(of(&state, DownloadId(3), Some(&payload)).part_path(&dest), payload);
    }

    #[test]
    fn a_stray_part_file_without_a_manifest_is_never_taken() {
        let s = scratch("stray");
        let dest = s.0.join("Downloads").join("x.bin");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(partial::part_path(&dest), b"not ours to move").unwrap();
        assert_eq!(migrate(&s.0.join("data"), DownloadId(1), &dest), Migrated::Kept);
        assert_eq!(std::fs::read(partial::part_path(&dest)).unwrap(), b"not ours to move");
    }

    #[test]
    fn a_crash_after_the_rename_goes_forward() {
        let s = scratch("fwd");
        let state = s.0.join("data");
        let dest = s.0.join("Downloads").join("a.iso");
        legacy(&dest, b"payload");
        // The migration ran up to the rename; the record was never updated.
        let Migrated::To(payload) = migrate(&state, DownloadId(9), &dest) else { panic!() };
        assert_eq!(recover(&state, DownloadId(9)), Some(payload.clone()));
        finish_migration(&state, DownloadId(9));
        assert!(beside(&dest).is_empty());
        assert_eq!(std::fs::read(payload).unwrap(), b"payload");
    }

    #[test]
    fn a_crash_before_the_rename_goes_back_and_nothing_beside_is_touched() {
        let s = scratch("back");
        let state = s.0.join("data");
        let dest = s.0.join("Downloads").join("b.iso");
        legacy(&dest, b"payload");
        // Step 1 done (copies + intent), the rename not.
        let meta = meta_dir(&state, DownloadId(4));
        let payload = choose(&state, &dest, DownloadId(4)).unwrap();
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::copy(ResumeStore::for_destination(&dest).manifest_path(), ResumeStore::in_dir(&meta).manifest_path()).unwrap();
        let intent = Intent { destination: dest.clone(), from: partial::part_path(&dest), payload: payload.clone() };
        std::fs::write(meta.join(INTENT), serde_json::to_vec(&intent).unwrap()).unwrap();

        assert_eq!(recover(&state, DownloadId(4)), None);
        assert!(!meta.exists());
        assert!(!payload.exists());
        assert_eq!(std::fs::read(partial::part_path(&dest)).unwrap(), b"payload");
        assert!(ResumeStore::for_destination(&dest).manifest_path().exists());
        assert!(has_legacy(&dest), "still resumable where it was");
    }

    /// A-02: the build before this one also moved what it found under the
    /// final name. Cut off in that, it may have moved a person's own file:
    /// that is put back where it was, or beside what is there by now, and
    /// never gone on with as the download's.
    #[test]
    fn a_file_an_earlier_build_moved_from_the_final_name_is_put_back() {
        for (n, taken) in [(5, false), (6, true)] {
            let s = scratch(&format!("put-back{n}"));
            let state = s.0.join("data");
            let dest = s.0.join("Downloads").join("e.iso");
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            let (meta, payload) = (meta_dir(&state, DownloadId(n)), choose(&state, &dest, DownloadId(n)).unwrap());
            std::fs::create_dir_all(&meta).unwrap();
            let intent = Intent { destination: dest.clone(), from: dest.clone(), payload: payload.clone() };
            std::fs::write(meta.join(INTENT), serde_json::to_vec(&intent).unwrap()).unwrap();
            std::fs::write(&payload, b"the user's own").unwrap();
            if taken {
                std::fs::write(&dest, b"another").unwrap();
            }
            assert_eq!(recover(&state, DownloadId(n)), None);
            let back = if taken { voltget_core::naming::numbered(&dest, 1) } else { dest.clone() };
            assert_eq!(std::fs::read(&back).unwrap(), b"the user's own");
            assert!(!taken || std::fs::read(&dest).unwrap() == b"another");
            assert!(!payload.exists() && !meta.exists());
        }
    }

    /// The note an earlier build made before it moved `dest`, a file it found
    /// under the final name, to `payload`.
    fn note_of_a_move(state: &Path, id: DownloadId, dest: &Path, payload: &Path) {
        let meta = meta_dir(state, id);
        std::fs::create_dir_all(&meta).unwrap();
        let intent = Intent { destination: dest.to_path_buf(), from: dest.to_path_buf(), payload: payload.to_path_buf() };
        std::fs::write(meta.join(INTENT), serde_json::to_vec(&intent).unwrap()).unwrap();
    }

    const THEIRS: &[u8] = b"the user's own";

    /// A-02: the folder it came from has gone since: it is made again.
    #[test]
    fn a_file_an_earlier_build_moved_is_put_back_though_its_folder_is_gone() {
        let s = scratch("no-folder");
        let state = s.0.join("data");
        let dest = s.0.join("Downloads").join("season").join("e.iso");
        let payload = choose(&state, &dest, DownloadId(10)).unwrap();
        note_of_a_move(&state, DownloadId(10), &dest, &payload);
        std::fs::write(&payload, THEIRS).unwrap();
        let _ = std::fs::remove_dir_all(s.0.join("Downloads"));
        assert_eq!(recover(&state, DownloadId(10)), None);
        assert_eq!(std::fs::read(&dest).unwrap(), THEIRS);
        assert!(!payload.exists() && !meta_dir(&state, DownloadId(10)).exists());
    }

    /// A-02: while it cannot be put back it is kept, whatever becomes of the
    /// download: finished, removed from the list, or neither.
    #[test]
    fn a_persons_file_in_staging_is_kept_until_it_can_go_back() {
        let s = scratch("kept");
        let state = s.0.join("data");
        let downloads = s.0.join("Downloads");
        let dest = downloads.join("e.iso");
        let id = DownloadId(11);
        std::fs::create_dir_all(&downloads).unwrap();
        let payload = choose(&state, &dest, id).unwrap();
        note_of_a_move(&state, id, &dest, &payload);
        std::fs::write(&payload, THEIRS).unwrap();
        // Nothing can be put into the download folder now.
        std::fs::remove_dir_all(&downloads).unwrap();
        std::fs::write(&downloads, b"in the way").unwrap();
        assert_eq!(recover(&state, id), None);
        let kept = |when: &str| assert_eq!(std::fs::read(&payload).ok().as_deref(), Some(THEIRS), "{when}");
        kept("still on the list");
        let (listed, none) = (std::collections::HashSet::from([id.0]), std::collections::HashSet::new());
        sweep_orphans(&state, &listed, &listed);
        kept("finished");
        drop_meta(&state, id);
        sweep_orphans(&state, &listed, &listed);
        kept("finished, and its own folder cleared");
        sweep_orphans(&state, &none, &none);
        kept("removed from the list");
        // It can go back: also when no download asks for it any more.
        std::fs::remove_file(&downloads).unwrap();
        sweep_orphans(&state, &none, &none);
        assert_eq!(std::fs::read(&dest).ok().as_deref(), Some(THEIRS), "it was not put back");
        assert!(!payload.exists() && !meta_dir(&state, id).exists());
    }

    /// A-02: with the drive it is on away, the note of whose file it is stays
    /// for the day the drive is back. Nor does an unfinished download beside
    /// the destination take the note's place.
    #[test]
    fn the_note_of_a_persons_file_stays_while_its_drive_is_away() {
        let s = scratch("away");
        let state = s.0.join("data");
        std::fs::create_dir_all(&state).unwrap();
        let dest = s.0.join("Downloads").join("e.iso");
        let id = DownloadId(12);
        let payload = s.0.join("drive").join(VOLUME_DIR).join("staging").join(owner_key(&state)).join("12.part");
        note_of_a_move(&state, id, &dest, &payload);
        let note = std::fs::read(meta_dir(&state, id).join(INTENT)).unwrap();
        let there = |when: &str| assert_eq!(std::fs::read(meta_dir(&state, id).join(INTENT)).ok().as_deref(), Some(&note[..]), "{when}");
        assert_eq!(recover(&state, id), None);
        there("after a start without the drive");
        legacy(&dest, b"half of it");
        assert_eq!(migrate(&state, id, &dest), Migrated::Kept);
        there("after a move was asked for");
        assert_eq!(std::fs::read(partial::part_path(&dest)).unwrap(), b"half of it");
    }

    /// A-02: the drive is back. Its staging folder is private, or an earlier
    /// build left it open to others: the file goes back from both.
    #[cfg(windows)]
    #[test]
    fn a_persons_file_goes_back_from_its_drive_open_folder_or_not() {
        for (n, open) in [(13, false), (14, true)] {
            let s = scratch(&format!("back-from-drive{n}"));
            let state = s.0.join("data");
            std::fs::create_dir_all(&state).unwrap();
            let id = DownloadId(n);
            let drive = drive_root(&s, "disk");
            let dest = drive.join("Downloads").join("e.iso");
            let dir = drive.join(VOLUME_DIR).join("staging").join(owner_key(&state));
            std::fs::create_dir_all(&dir).unwrap();
            if !open {
                storage::restrict_to_owner(&dir).unwrap();
            }
            let payload = dir.join(format!("{n}.part"));
            std::fs::write(&payload, THEIRS).unwrap();
            note_of_a_move(&state, id, &dest, &payload);
            assert_eq!(recover(&state, id), None);
            assert_eq!(std::fs::read(&dest).ok().as_deref(), Some(THEIRS), "open: {open}");
            assert!(!payload.exists() && !meta_dir(&state, id).exists());
        }
    }

    /// An earlier build's resume files whose part file is gone go once the
    /// download goes on in staging; another download's stay.
    #[tokio::test]
    async fn resume_files_without_their_part_go() {
        let s = scratch("leftover");
        let dest = s.0.join("Downloads").join("f.iso");
        legacy(&dest, b"payload");
        let url = "https://example.com/f.iso";
        let identity = voltget_core::probe::identity::ResourceIdentity {
            final_url: url.into(),
            size: 7,
            validator: voltget_core::probe::identity::Validator::Strong("\"v1\"".into()),
            content_type: None,
            range_capable: true,
        };
        let store = ResumeStore::for_destination(&dest);
        store.save_now(&voltget_core::resume::ResumeManifest::new("dl-7", url, identity, dest.clone())).unwrap();
        drop_leftover(&dest, url).await;
        assert!(store.manifest_path().exists(), "its part file is there: it is still resumable");
        std::fs::remove_file(partial::part_path(&dest)).unwrap();
        drop_leftover(&dest, "https://example.com/another.iso").await;
        assert!(store.manifest_path().exists(), "another download's");
        drop_leftover(&dest, url).await;
        assert!(!voltget_core::naming::path_in_use(&dest));
    }

    /// A-02: with the part file gone, a file under the final name is not
    /// taken for it, however sure the resume state is that a download is
    /// under way there.
    #[test]
    fn a_file_under_the_final_name_is_never_moved() {
        let s = scratch("theirs");
        let state = s.0.join("data");
        let dest = s.0.join("Downloads").join("d.iso");
        legacy(&dest, b"payload");
        std::fs::remove_file(partial::part_path(&dest)).unwrap();
        std::fs::write(&dest, b"the user's own").unwrap();
        let identity = voltget_core::probe::identity::ResourceIdentity {
            final_url: "https://example.com/d.iso".into(),
            size: 14,
            validator: voltget_core::probe::identity::Validator::Strong("\"v1\"".into()),
            content_type: None,
            range_capable: true,
        };
        let under_way = voltget_core::resume::ResumeManifest::new("dl-6", "https://example.com/d.iso", identity, dest.clone());
        ResumeStore::for_destination(&dest).save_now(&under_way).unwrap();

        assert!(!has_legacy(&dest));
        assert_eq!(migrate(&state, DownloadId(6), &dest), Migrated::Kept);
        assert_eq!(std::fs::read(&dest).unwrap(), b"the user's own");
        assert!(!meta_dir(&state, DownloadId(6)).exists());
    }

    #[test]
    fn a_failed_move_leaves_the_download_where_it_was() {
        let s = scratch("fail");
        let state = s.0.join("data");
        let dest = s.0.join("Downloads").join("c.iso");
        legacy(&dest, b"payload");
        // Something already holds the staging name: the move refuses to
        // replace it, and the migration is undone.
        let taken = choose(&state, &dest, DownloadId(5)).unwrap();
        std::fs::write(&taken, b"someone else's").unwrap();
        assert_eq!(migrate(&state, DownloadId(5), &dest), Migrated::Kept);
        assert_eq!(std::fs::read(&taken).unwrap(), b"someone else's");
        assert_eq!(std::fs::read(partial::part_path(&dest)).unwrap(), b"payload");
        assert!(!meta_dir(&state, DownloadId(5)).exists());
    }

    #[test]
    fn orphans_are_only_our_own_names_in_our_own_folders() {
        let s = scratch("sweep");
        let state = s.0.join("data");
        let app = state.join(APP_STAGING_DIR);
        std::fs::create_dir_all(&app).unwrap();
        for f in ["1.part", "2.part", "4.part", "notes.txt", "x.part"] {
            std::fs::write(app.join(f), b"").unwrap();
        }
        std::fs::create_dir_all(app.join("1.media")).unwrap();
        std::fs::create_dir_all(app.join("5.media").join("seg")).unwrap();
        for d in ["1", "2", "4", "keep"] {
            std::fs::create_dir_all(state.join(META_DIR).join(d)).unwrap();
        }
        // 3 is mid-migration: never swept.
        std::fs::create_dir_all(state.join(META_DIR).join("3")).unwrap();
        std::fs::write(state.join(META_DIR).join("3").join(INTENT), b"{}").unwrap();
        // 4 is finished and in the list: only what its payload left goes.
        let live = std::collections::HashSet::from([1u64, 4]);
        assert_eq!(sweep_orphans(&state, &live, &std::collections::HashSet::from([4u64])), 4);
        assert!(!app.join("4.part").exists() && state.join(META_DIR).join("4").exists());
        assert!(app.join("1.media").exists() && !app.join("5.media").exists());
        assert!(app.join("1.part").exists() && !app.join("2.part").exists());
        assert!(app.join("notes.txt").exists() && app.join("x.part").exists());
        assert!(state.join(META_DIR).join("1").exists() && !state.join(META_DIR).join("2").exists());
        assert!(state.join(META_DIR).join("keep").exists() && state.join(META_DIR).join("3").exists());
    }
}
