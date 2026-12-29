// SPDX-License-Identifier: AGPL-3.0-only
//! Where an unfinished download lives, and how it becomes the finished file.
//!
//! An incomplete download is written to `<destination>.voltget-part`, never
//! to the destination itself, so a file with the final name is always a
//! finished one: Explorer, a media player or another program never find half
//! a file under the name the user will open. The part file sits beside the
//! destination — the same folder, so the same volume — and becomes the
//! destination with one rename when the last byte is on disk.
//!
//! Finishing never overwrites anything. The destination name is taken with a
//! hard link, which fails atomically if something now exists there, and the
//! part name is then dropped; a volume without hard links is given a rename
//! that refuses to replace (`MoveFileExW` without `REPLACE_EXISTING`). If the
//! name was taken in the meantime the file is finished as `name (1).ext`.
//!
//! A crash between taking the name and dropping the part name leaves one file
//! under both. The next attempt recognises it as the same file (volume and
//! file index) and only drops the part name, rather than finishing it a second
//! time as `name (1).ext`.
//!
//! A file under the final name is therefore never unfinished data, whatever
//! a resume manifest beside it says: nothing here moves, writes to or removes
//! it. (The oldest builds wrote under the final name itself. Nothing tells
//! such a half file from one the user put there since, so it stays where it
//! is and that download starts over: audit finding A-02.)
//!
//! Linux and Android have file systems with neither hard links nor a rename
//! that refuses to replace. There the name is reserved with a file of its own
//! first, and a crash before the rename over it leaves that file under the
//! final name. It holds a mark that says which download it is for, so the next
//! attempt of the same one takes the name back; without the whole mark it may
//! be anybody's, and stays.

use std::io;
use std::path::{Path, PathBuf};

use crate::file_id::Identity;
use crate::resume::ResumeStore;

/// The part file is not the file the download wrote and verified: another
/// stands under its name (audit run 3, F15). Carried in the `io::Error` a
/// bound finish fails with ([`was_replaced`]).
#[derive(Debug)]
pub struct Replaced;

impl std::fmt::Display for Replaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the unfinished file was replaced by another file before it could take its name; it was not published")
    }
}

impl std::error::Error for Replaced {}

fn replaced() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, Replaced)
}

/// Whether a finish failed because the part file was not the bound one.
pub fn was_replaced(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<Replaced>())
}

/// That the file at `part` is still `bound`: [`Replaced`] when another is
/// there, and the error itself when it could not be looked at (gone, or
/// another program in the way): refused either way, but only the first is
/// said to be a replacement (102). The path itself is asked, never what a
/// link there points at. Blocks: [`Identity::at`].
pub fn still(part: &Path, bound: &Identity) -> io::Result<()> {
    if bound.at(part)? {
        Ok(())
    } else {
        Err(replaced())
    }
}

/// That an open handle is on `bound`: [`Replaced`] otherwise. Nothing to
/// compare with `None`. What the checks before publishing read is read
/// through such a handle, so what is checked is the file that is published.
pub fn opened_is(file: &std::fs::File, bound: Option<&Identity>) -> io::Result<()> {
    match bound {
        Some(b) if Identity::of_open(file) != Some(*b) => Err(replaced()),
        _ => Ok(()),
    }
}

/// What an unfinished download's file name ends with.
pub const PART_SUFFIX: &str = ".voltget-part";

/// The part file of a download whose finished file is `destination`.
pub fn part_path(destination: &Path) -> PathBuf {
    let mut s = destination.as_os_str().to_os_string();
    s.push(PART_SUFFIX);
    PathBuf::from(s)
}

/// Where the file a download published is now, if it is still `destination`
/// or one of the numbered names [`finalize`] gives (`name (1)` to
/// `name (99)`), recognised by its file id and length (ENG-061).
///
/// The folder is listed once, and only names that are there are looked at: a
/// server that is off, or a slow share, is asked once and not ten thousand
/// times.
///
/// Where a file is told by what it holds (no lasting ids), two of those names
/// can hold the same: the user had this very file already. Which of them the
/// download made cannot be said then, and none is taken for it.
pub fn find_published(destination: &Path, published: &crate::resume::PublishedFile) -> Option<PathBuf> {
    let folder = destination.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let there: Option<std::collections::HashSet<std::ffi::OsString>> = std::fs::read_dir(folder).ok().map(|d| d.flatten().map(|e| e.file_name()).collect());
    // As far as `finalize` numbers (`naming::first_free`, 9999): a file
    // published as `name (100)` was otherwise never found again (audit
    // run 3).
    let numbered = (1..=9999)
        .map(|n| crate::naming::numbered(destination, n))
        .filter(|p| there.as_ref().is_some_and(|there| p.file_name().is_some_and(|name| there.contains(name))));
    // The plain name in any case: a folder may be one that cannot be listed.
    let mut found = std::iter::once(destination.to_path_buf()).chain(numbered).filter(|p| published.is(p));
    let first = found.next()?;
    if published.sample.is_some() && found.next().is_some() {
        tracing::warn!(file = %first.display(), "more than one file here is what the download finished as; none is taken for its own");
        return None;
    }
    Some(first)
}

/// The finished file `published` says `part` became before the last stop,
/// with what the stop left of `part` gone: on one volume a second name of the
/// finished file itself, across volumes what the finished copy was made from.
/// `None`: that file is nowhere, and the part is as it was.
///
/// The second name must not stay: whoever opened it to write a download again
/// would write through it into the finished file.
pub(crate) fn adopt_published(destination: &Path, part: &Path, published: &crate::resume::PublishedFile) -> Option<PathBuf> {
    let path = find_published(destination, published)?;
    if std::fs::symlink_metadata(part).is_ok() {
        // Told by what it holds, an equal file the user had looks the same.
        // But on one volume the part would be gone with the finish, and
        // across volumes the copy it makes would have its name.
        if published.sample.is_some() && !same_file(&path, part) {
            let folder = path.parent().unwrap_or(Path::new("."));
            let one_volume = part.parent().is_some_and(|p| crate::storage::same_volume(p, folder) || crate::storage::volume_root(p).is_some_and(|r| cfg!(windows) && crate::storage::volume_root(folder) == Some(r)));
            if one_volume || std::fs::symlink_metadata(copy_path(part, folder)).is_ok() {
                return None;
            }
        }
        tracing::info!(file = %path.display(), one_file = same_file(&path, part), "the file was finished before the last stop; its part name is removed");
        drop_part_name(part);
    }
    Some(path)
}

/// Remove the name `part` of a file that has its finished name. A scanner may
/// have it open for a moment (Windows refuses then): waited for, at most a
/// second. A name that still stays is no failure of the download, and nothing
/// writes through it later ([`let_go_if_shared`]).
fn drop_part_name(part: &Path) {
    for wait in [0, 50, 100, 250, 600] {
        std::thread::sleep(std::time::Duration::from_millis(wait));
        match std::fs::remove_file(part) {
            Ok(()) => return,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) if wait == 600 => tracing::warn!(part = %part.display(), error = %e, "a finished file's part name could not be removed"),
            Err(_) => {}
        }
    }
}

/// Before anything is written to `part`: when the file there has another name
/// as well, this one is removed and the part starts over. The other name can
/// be a finished file, whose part name could not be removed in its time, and
/// what is written to the one is written to the other. `true`: it was so.
pub(crate) fn let_go_if_shared(part: &Path) -> io::Result<bool> {
    if crate::file_id::is_link(part) || !part.is_file() || crate::disk::link_count(part).is_none_or(|n| n <= 1) {
        return Ok(false);
    }
    tracing::warn!(part = %part.display(), "the unfinished file is another file's second name; the name is let go, and the download starts over");
    std::fs::remove_file(part)?;
    Ok(true)
}

/// Turn the finished part file into the destination, or into the first free
/// numbered name beside it. Returns where the file now is.
pub fn finalize(destination: &Path) -> io::Result<PathBuf> {
    finalize_from(&part_path(destination), destination)
}

/// [`finalize`] for a part file kept anywhere: a staged download's payload
/// ([`crate::storage`]) as well as one beside the destination. On the same
/// volume, which is where a download is staged, this is a rename. When the
/// destination has since moved to another volume it is a copy that never
/// replaces anything, and the part is removed only once the copy is whole
/// and on disk.
pub fn finalize_from(part: &Path, destination: &Path) -> io::Result<PathBuf> {
    finalize_bound(part, destination, None)
}

/// [`finalize_from`], bound to one file (audit run 3, F15). The session
/// verifies a part file and then gives it its name by path; between the two
/// (for a pre-download, as long as its Add window stays open) whoever can
/// reach the folder could put another file under the part's name. With
/// `bound`, the identity of the file the download wrote and verified, the
/// name is given to that file or to none:
///
/// - the file at the part path is asked for its identity first, and a
///   different one is refused ([`Replaced`]) before anything is linked;
/// - a hard link, once made, is checked again at the destination, and
///   removed when it is not the bound file: the check and the link are two
///   steps, and this closes the gap between them;
/// - a copy across volumes reads from a handle whose identity was checked,
///   never from the path a second time.
///
/// Nothing of someone else's is removed or changed on a refusal. `None`
/// (no file ids on this file system) finishes by path, as before.
pub fn finalize_bound(part: &Path, destination: &Path, bound: Option<Identity>) -> io::Result<PathBuf> {
    finalize_telling(part, destination, bound, &mut |_| Ok(()))
}

/// What a finish across volumes tells before the copy it made takes the
/// name: where the whole, synced copy is ([`finalize_telling`]).
pub type OnCopied<'a> = &'a mut dyn FnMut(&Path) -> io::Result<()>;

/// [`finalize_bound`], saying so before a copy takes the name. A finish
/// across volumes publishes a file that is not the part file: another
/// identity, which whoever keeps the record of what was published (the resume
/// manifest, ENG-061) has to write down before that file can be found under
/// the finished name. `copied` is given the path the whole copy is under,
/// after its bytes are on disk and before the rename; an error from it leaves
/// the part as it was and no file under the finished name. Not called for a
/// finish on one volume, where the part itself becomes the file.
pub fn finalize_telling(part: &Path, destination: &Path, bound: Option<Identity>, copied: OnCopied) -> io::Result<PathBuf> {
    let copied = std::cell::RefCell::new(copied);
    finalize_with(part, destination, bound, |from, to, bound| {
        place_new_linking(from, to, bound, |a, b| std::fs::hard_link(a, b), rename_no_replace, &mut |copy| (copied.borrow_mut())(copy))
    })
}

/// How many free-looking names a file system may refuse before the finish
/// gives up (B-37): each is tried twice, then the next number is.
const REFUSED_FREE_NAMES: usize = 3;

/// [`finalize_bound`] with the step that gives the name passed in, so a test
/// can stand in for a file system that refuses a name nothing uses (Android's
/// shared storage, B-37).
fn finalize_with(
    part: &Path,
    destination: &Path,
    bound: Option<Identity>,
    place: impl Fn(&Path, &Path, Option<&Identity>) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let part = part.to_path_buf();
    // A staged download's folder may not exist yet: nothing was written
    // beside the file, and a category folder chosen from the origin's name
    // is made when the file arrives in it.
    if let Some(folder) = destination.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut target = destination.to_path_buf();
    // Names the file system refused although nothing but this download's own
    // files used them, with how often (B-37).
    let mut refused: Vec<(PathBuf, u8)> = Vec::new();
    for _ in 0..10_000 {
        match place(&part, &target, bound.as_ref()) {
            Ok(()) => {
                // The new name is durable before the download is called
                // done (ENG-060); the part's own folder too when it was
                // staged elsewhere, for the name it lost.
                let folder = target.parent().unwrap_or(Path::new("."));
                crate::disk::sync_dir(folder);
                if let Some(staged) = part.parent().filter(|p| *p != folder) {
                    crate::disk::sync_dir(staged);
                }
                return Ok(target);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let others = |p: &Path| used_by_others(p, &part, bound.as_ref());
                if !others(&target) {
                    // Refused, yet nothing stands there but this download's
                    // own files: on Android's shared storage the media store
                    // can hold a name a moment longer than the file system
                    // does. Tried once more, then left for the next number.
                    match refused.iter_mut().find(|(p, _)| *p == target) {
                        Some((_, n)) => *n += 1,
                        None => refused.push((target.clone(), 1)),
                    }
                    tracing::warn!(name = %target.display(), error = %e, "the file system refused a name that nothing else uses");
                    if refused.iter().filter(|(_, n)| *n >= 2).count() >= REFUSED_FREE_NAMES {
                        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the file system refused every free name to finish the download under"));
                    }
                }
                // Another file, another download's part or resume record, or
                // a name refused twice: the first name none of those holds.
                // This download's own part and resume record never count:
                // they are what is being given the name (B-37).
                target = crate::naming::first_free(destination, |p| refused.iter().any(|(r, n)| r == p && *n >= 2) || others(p));
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free name to finish the download under"))
}

/// Whether anything but this download's own unfinished files uses the name
/// `name`: a file (or a link) there, or another download's part file or
/// resume record beside it. Ours are the part being finished, `part`, when it
/// is the part beside `name` and still the file this run wrote (`bound`;
/// without file ids, by path), the resume record beside it with it, and what
/// an earlier finish of it reserved the name with ([`reserved_for`]).
/// Anything else is someone else's, and is never given up (B-37).
fn used_by_others(name: &Path, part: &Path, bound: Option<&Identity>) -> bool {
    if std::fs::symlink_metadata(name).is_ok() && !reserved_for(part, name) {
        return true;
    }
    let beside = part_path(name);
    let ours = beside == part && bound.is_none_or(|b| b.at(&beside).unwrap_or(false));
    if ours {
        return false;
    }
    beside.exists() || ResumeStore::for_destination(name).manifest_path().exists()
}

/// Give `from` the name `to`, never replacing another file there
/// (`AlreadyExists` then). A `to` that is already `from` under a second name
/// — an earlier attempt ended between the two steps — only loses the `from`
/// name.
pub fn place_new(from: &Path, to: &Path) -> io::Result<()> {
    place_new_linking(from, to, None, |a, b| std::fs::hard_link(a, b), rename_no_replace, &mut |_| Ok(()))
}

/// [`place_new`] for one file only ([`finalize_bound`]), with the hard link and the rename that never replaces
/// passed in, so a test can stand in for a file system that refuses links
/// (FAT, exFAT, FUSE, SMB, Android's shared storage), or one that has no
/// `RENAME_NOREPLACE` either, on any host.
fn place_new_linking(
    from: &Path,
    to: &Path,
    bound: Option<&Identity>,
    link: impl Fn(&Path, &Path) -> io::Result<()>,
    rename: fn(&Path, &Path) -> io::Result<()>,
    copied: OnCopied,
) -> io::Result<()> {
    if let Some(bound) = bound {
        still(from, bound)?;
    }
    let placed = place(from, to, bound, &link, rename, &mut *copied);
    match placed {
        // An earlier attempt's link: only when it is the bound file's.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && same_file(from, to) && bound.is_none_or(|b| b.at(to).unwrap_or(false)) => {
            drop_part_name(from);
            Ok(())
        }
        // An earlier attempt's reservation of the name, for this same file:
        // freed, and the name is asked for again.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && reserved_for(from, to) && std::fs::remove_file(to).is_ok() => {
            tracing::info!(name = %to.display(), "the name was reserved for this file before the last stop; it is taken again");
            place(from, to, bound, &link, rename, copied)
        }
        other => other,
    }
}

/// Move `part` to `target` without ever replacing a file at `target`. With
/// `bound`, only that file ends up there.
fn place(
    part: &Path,
    target: &Path,
    bound: Option<&Identity>,
    link: impl Fn(&Path, &Path) -> io::Result<()>,
    rename_no_replace: fn(&Path, &Path) -> io::Result<()>,
    copied: OnCopied,
) -> io::Result<()> {
    match link(part, target) {
        Ok(()) => {
            if let Some(bound) = bound {
                if let Err(e) = still(target, bound) {
                    // Another file stood under the part's name when the
                    // link was made, or it cannot be told which did. The
                    // name just given is taken back (it was made here, a
                    // moment ago); the file stays where it is, under the
                    // part's name.
                    let _ = std::fs::remove_file(target);
                    return Err(e);
                }
                if let Err(e) = still(part, bound) {
                    // The right file has its name; what stands under the
                    // part's name now is not it, or cannot be looked at, and
                    // is not removed.
                    tracing::warn!(part = %part.display(), error = %e, "the finished file has its name, but its part name no longer leads to it; what is there is left alone");
                    return Ok(());
                }
            }
            // The file has its name: that is a finish, whether or not the
            // other name can be removed at once.
            drop_part_name(part);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(e) if crosses_volumes(&e) => copy_no_replace(part, target, bound, copied),
        // No hard links on this volume (FAT32, exFAT, some network shares).
        Err(_) => match rename_no_replace(part, target) {
            Err(e) if crosses_volumes(&e) => copy_no_replace(part, target, bound, copied),
            Ok(()) => match bound.map_or(Ok(()), |bound| still(target, bound)) {
                Err(e) => {
                    // Put back under the part's name, where it was.
                    let _ = rename_no_replace(target, part);
                    Err(e)
                }
                Ok(()) => Ok(()),
            },
            other => other,
        },
    }
}

/// The error a link or rename gives across volumes.
pub fn crosses_volumes(e: &io::Error) -> bool {
    // ERROR_NOT_SAME_DEVICE on Windows, EXDEV elsewhere.
    let code = if cfg!(windows) { 17 } else { 18 };
    e.raw_os_error() == Some(code)
}

/// What the copy a finish across volumes makes is called until it is whole
/// ([`copy_path`]).
pub const COPY_SUFFIX: &str = ".voltget-copy";

/// Where the copy of `part` is written in `folder` before it takes the
/// finished name. The name comes from the part file itself (its path, its id
/// and its length), so the copy an interrupted finish left behind is known
/// for this download's own: no other download, and nothing but VoltGet, has a
/// file of that name. The volume is not in it: Linux may number a volume
/// anew at the next start.
pub fn copy_path(part: &Path, folder: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(part.as_os_str().as_encoded_bytes());
    h.update(crate::file_id::of(part).map_or(0, |f| f.id).to_le_bytes());
    h.update(std::fs::symlink_metadata(part).map_or(0, |m| m.len()).to_le_bytes());
    let mut name = String::with_capacity(16 + COPY_SUFFIX.len());
    for b in &h.finalize()[..8] {
        name.push_str(&format!("{b:02x}"));
    }
    name.push_str(COPY_SUFFIX);
    folder.join(name)
}

/// Remove the copy an interrupted finish of `part` left in `destination`'s
/// folder ([`copy_path`]). Asked before the part itself is thrown away.
pub fn discard_copy(part: &Path, destination: &Path) {
    if !part.is_file() {
        return;
    }
    if let Some(folder) = destination.parent() {
        let _ = std::fs::remove_file(copy_path(part, folder));
    }
}

/// Finish `part` as `target` on another volume, never replacing a file there:
/// the bytes are copied to a file of this download's own beside `target`
/// ([`copy_path`]), flushed to disk and measured, and only then does that
/// file take the name, in one step. So a file under the finished name is a
/// whole one here too, whenever the copy is interrupted. The part is dropped
/// last, once the name is on disk; a failure before that removes the copy
/// and leaves the part as it was, so it can be finished again.
fn copy_no_replace(part: &Path, target: &Path, bound: Option<&Identity>, copied: OnCopied) -> io::Result<()> {
    // A name that is taken is known before the bytes are copied for nothing.
    if std::fs::symlink_metadata(target).is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    // The file that is read is the bound one: asked of the handle the copy
    // reads from, so no other file can be put under the name in between.
    let mut from = std::fs::File::open(part)?;
    if let Some(bound) = bound {
        opened_is(&from, Some(bound))?;
        still(part, bound)?;
    }
    let size = from.metadata()?.len();
    let copy = copy_path(part, target.parent().unwrap_or(Path::new(".")));
    let open = || std::fs::OpenOptions::new().write(true).create_new(true).open(&copy);
    let mut out = match open() {
        // An earlier attempt was interrupted (its name says whose it is): it
        // may hold any part of the bytes, so it is made again.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(&copy)?;
            open()?
        }
        other => other?,
    };
    // The file the bytes go into, by its id: what takes the name is held to
    // it, as the part was.
    let written_to = if crate::file_id::binds(&copy) { Identity::of_open(&out) } else { None };
    // A copy of the bytes is not a copy of the file's streams: its mark of
    // the web goes first, so the copy is never there without it (ENG-067).
    if let Err(e) = crate::motw::copy(part, &copy) {
        tracing::debug!(error = %e, "the part file's mark of the web could not be carried across volumes");
    }
    let whole = (|| -> io::Result<()> {
        let n = io::copy(&mut from, &mut out)?;
        out.sync_all()?;
        if n != size || out.metadata()?.len() != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("the copy across volumes is {n} bytes long, not {size}")));
        }
        Ok(())
    })();
    drop(out);
    drop(from);
    let named = whole
        .and_then(|()| copied(&copy))
        .and_then(|()| written_to.map_or(Ok(()), |id| still(&copy, &id)))
        .and_then(|()| rename_no_replace(&copy, target));
    if let Err(e) = named {
        // Only ever the file made above: another put under its name since is
        // not removed.
        if written_to.is_none_or(|id| id.at(&copy).unwrap_or(false)) {
            let _ = std::fs::remove_file(&copy);
        }
        return Err(e);
    }
    tracing::info!(to = %target.display(), "finished a download across volumes by copying it");
    // The name is on disk before the only other copy of the bytes goes.
    crate::disk::sync_dir(target.parent().unwrap_or(Path::new(".")));
    if let Err(e) = std::fs::remove_file(part) {
        // The download is finished all the same; its staging folder is swept
        // at the next start.
        tracing::warn!(part = %part.display(), error = %e, "the finished file has its name on the other volume, but the part file could not be removed");
    }
    Ok(())
}

/// Whether `a` and `b` are one file under two names.
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    match (crate::file_id::of(a), crate::file_id::of(b)) {
        (Ok(x), Ok(y)) => x.volume == y.volume && x.id == y.id && x.id != 0,
        _ => false,
    }
}

/// Rename, failing with `AlreadyExists` rather than replacing a file at `to`.
/// One call, so there is no moment when `to` exists but is not the file.
#[cfg(windows)]
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
    // Any length: a deep download folder passes MAX_PATH (ENG-064).
    let wide = crate::long_path::wide;
    let (f, t) = (wide(from), wide(to));
    // SAFETY: both are NUL-terminated wide strings that outlive the call.
    if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), MOVEFILE_WRITE_THROUGH) } != 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    // ERROR_FILE_EXISTS and ERROR_ALREADY_EXISTS both map to AlreadyExists.
    Err(e)
}

/// Linux: one `renameat2(RENAME_NOREPLACE)` call, so there is no moment when
/// `to` exists but is not the file (I7). Called through `syscall`, so it does
/// not depend on the C library's wrapper. A kernel without the call (`ENOSYS`)
/// or a file system without the flag (`EINVAL`: some FUSE and network file
/// systems, exactly where hard links are missing too) gets the two-step
/// version; every other error, `EEXIST` included, is returned as it is.
///
/// There the name has to be reserved first. The reservation is marked
/// ([`reserve`]), so the next finish of the same file knows one that a forced
/// stop left there ([`reserved_for`]).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    match renameat2_no_replace(from, to) {
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSYS) | Some(libc::EINVAL)) => reserve_then_rename(from, to),
        other => other,
    }
}

/// `renameat2(AT_FDCWD, from, AT_FDCWD, to, RENAME_NOREPLACE)`.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn renameat2_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a file name holds a NUL byte"))
    };
    let (f, t) = (c(from)?, c(to)?);
    // SAFETY: both are NUL-terminated strings that outlive the call; the
    // other arguments are plain integers of the kernel's signature.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            f.as_ptr(),
            libc::AT_FDCWD,
            t.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Other Unix systems: the two-step version.
#[cfg(all(not(windows), not(any(target_os = "linux", target_os = "android"))))]
pub fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    reserve_then_rename(from, to)
}

/// Reserve the name atomically, then rename over the reservation, which is
/// ours.
#[cfg(not(windows))]
fn reserve_then_rename(from: &Path, to: &Path) -> io::Result<()> {
    reserve(from, to)?;
    std::fs::rename(from, to).inspect_err(|_| {
        let _ = std::fs::remove_file(to);
    })
}

/// Take the name `to` with a file made for it, which holds the mark of
/// `from`. A stop before the mark is in it leaves an empty file that nobody
/// can tell from a person's own.
#[cfg(not(windows))]
#[doc(hidden)]
pub fn reserve(from: &Path, to: &Path) -> io::Result<()> {
    use std::io::Write;
    let mut kept = std::fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    // A disk too full for the mark still has room for the rename over it.
    let _ = kept.write_all(reservation(from, to).as_bytes());
    Ok(())
}

/// What the file that keeps the name `to` for `from` holds. It names both, so
/// no other download's finish takes it for its own.
#[cfg(not(windows))]
fn reservation(from: &Path, to: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(from.as_os_str().as_encoded_bytes());
    h.update([0u8]);
    h.update(to.as_os_str().as_encoded_bytes());
    let mut mark = String::from("VoltGet reserved this name: ");
    for b in &h.finalize()[..16] {
        mark.push_str(&format!("{b:02x}"));
    }
    mark.push('\n');
    mark
}

/// Whether what is at `name` is only what [`reserve`] put there for `part`,
/// or for its copy across volumes, before a forced stop: a plain file with
/// that mark, whole, and nothing else in it. An empty file is not, nor one
/// that anything was added to: it may be a person's.
#[cfg(not(windows))]
pub fn reserved_for(part: &Path, name: &Path) -> bool {
    use std::io::Read;
    let mark = reservation(part, name);
    // Every mark is of one length. A link is not followed.
    if !std::fs::symlink_metadata(name).is_ok_and(|m| m.is_file() && m.len() == mark.len() as u64) {
        return false;
    }
    let Ok(file) = std::fs::File::open(name) else { return false };
    let mut held = Vec::new();
    if (&file).take(mark.len() as u64 + 1).read_to_end(&mut held).is_err() {
        return false;
    }
    let copy = copy_path(part, name.parent().unwrap_or(Path::new(".")));
    let ours = held == mark.as_bytes() || held == reservation(&copy, name).as_bytes();
    // And it is still the file that was read.
    ours && opened_is(&file, Identity::of_path(name).as_ref()).is_ok()
}

/// Nothing reserves a name on Windows.
#[cfg(windows)]
pub fn reserved_for(_part: &Path, _name: &Path) -> bool {
    false
}

/// Throw away a download's unfinished data wherever it is kept: its part
/// file and resume state, staged or beside the destination. Never a finished
/// file, and never anything else in a staging folder.
pub async fn discard_staged(staging: &crate::storage::Staging, destination: &Path) {
    match staging {
        crate::storage::Staging::Beside => discard(destination).await,
        crate::storage::Staging::Staged { payload, meta } => {
            let (part, to) = (payload.clone(), destination.to_path_buf());
            let _ = tokio::task::spawn_blocking(move || discard_copy(&part, &to)).await;
            let _ = tokio::fs::remove_file(payload).await;
            let _ = staging.resume_store(destination).clear().await;
            // Its own folder only, and only once it is empty.
            let _ = tokio::fs::remove_dir(meta).await;
        }
    }
}

/// Throw away an unfinished download's data: its part file and resume state.
/// Never the file under the final name, finished or not (A-02).
pub async fn discard(destination: &Path) {
    let _ = tokio::fs::remove_file(part_path(destination)).await;
    let _ = ResumeStore::for_destination(destination).clear().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voltget-partial-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_finished_part_becomes_the_destination() {
        let d = dir("finish");
        let dest = d.join("report.pdf");
        std::fs::write(part_path(&dest), b"all of it").unwrap();
        assert_eq!(finalize(&dest).unwrap(), dest);
        assert_eq!(std::fs::read(&dest).unwrap(), b"all of it");
        assert!(!part_path(&dest).exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn finishing_never_overwrites_a_file_that_appeared_meanwhile() {
        let d = dir("taken");
        let dest = d.join("report.pdf");
        std::fs::write(&dest, b"someone else's").unwrap();
        std::fs::write(part_path(&dest), b"ours").unwrap();
        let landed = finalize(&dest).unwrap();
        assert_eq!(landed, d.join("report (1).pdf"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"someone else's");
        assert_eq!(std::fs::read(&landed).unwrap(), b"ours");
        let _ = std::fs::remove_dir_all(d);
    }

    /// Not on Android: it lets no app make a second name of a file, so a finish there never leaves this behind.
    #[cfg(not(target_os = "android"))]
    #[test]
    fn a_finish_interrupted_after_taking_the_name_is_completed_not_duplicated() {
        let d = dir("relink");
        let dest = d.join("movie.mkv");
        std::fs::write(part_path(&dest), b"the whole film").unwrap();
        // The crash: the name was taken, the part name never dropped.
        std::fs::hard_link(part_path(&dest), &dest).unwrap();
        assert_eq!(finalize(&dest).unwrap(), dest);
        assert!(!part_path(&dest).exists());
        assert!(!d.join("movie (1).mkv").exists(), "no second copy");
        assert_eq!(std::fs::read(&dest).unwrap(), b"the whole film");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_rename_without_hard_links_never_replaces() {
        let d = dir("norepl");
        let (from, to) = (d.join("a.part"), d.join("a.bin"));
        std::fs::write(&from, b"ours").unwrap();
        std::fs::write(&to, b"theirs").unwrap();
        assert_eq!(rename_no_replace(&from, &to).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&to).unwrap(), b"theirs");
        std::fs::remove_file(&to).unwrap();
        rename_no_replace(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"ours");
        let _ = std::fs::remove_dir_all(d);
    }

    /// I7: the one-call rename and the two-step fallback agree: neither ever
    /// replaces an existing destination, and both move the file when the name
    /// is free.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn renameat2_and_its_fallback_both_refuse_an_existing_destination() {
        let d = dir("renameat2");
        type Rename = fn(&Path, &Path) -> io::Result<()>;
        let ways: [(&str, Rename); 2] = [("renameat2", renameat2_no_replace), ("fallback", reserve_then_rename)];
        for (tag, rename) in ways {
            let (from, to) = (d.join(format!("{tag}.part")), d.join(format!("{tag}.bin")));
            std::fs::write(&from, b"ours").unwrap();
            std::fs::write(&to, b"theirs").unwrap();
            match rename(&from, &to) {
                // A file system without RENAME_NOREPLACE: the public function
                // takes the fallback, tested in the next round.
                Err(e) if tag == "renameat2" && matches!(e.raw_os_error(), Some(libc::ENOSYS) | Some(libc::EINVAL)) => {
                    let _ = std::fs::remove_dir_all(&d);
                    return;
                }
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{tag}"),
                Ok(()) => panic!("{tag} replaced an existing file"),
            }
            assert_eq!(std::fs::read(&to).unwrap(), b"theirs", "{tag}");
            assert_eq!(std::fs::read(&from).unwrap(), b"ours", "{tag}");
            std::fs::remove_file(&to).unwrap();
            rename(&from, &to).unwrap();
            assert_eq!(std::fs::read(&to).unwrap(), b"ours", "{tag}");
            assert!(!from.exists(), "{tag}");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    /// I7: a rename that fails leaves nothing at the destination name: no
    /// placeholder, no partial file.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn nothing_is_left_at_the_name_when_the_rename_fails() {
        let d = dir("renamefail");
        let to = d.join("never.bin");
        // The source does not exist: the rename fails.
        let e = rename_no_replace(&d.join("missing.part"), &to).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(std::fs::symlink_metadata(&to).is_err(), "nothing was left at the name");
        let _ = std::fs::remove_dir_all(d);
    }

    /// A-02: only the part file is ever unfinished data. What stands under the
    /// final name stays, whatever the resume state beside it says.
    #[tokio::test]
    async fn a_file_under_the_final_name_is_never_thrown_away() {
        let d = dir("theirs");
        let dest = d.join("big.iso");
        let url = "https://example.com/big.iso";
        let identity = crate::probe::identity::ResourceIdentity {
            final_url: url.into(),
            size: 8,
            validator: crate::probe::identity::Validator::Strong("\"v1\"".into()),
            content_type: None,
            range_capable: true,
        };
        let store = ResumeStore::for_destination(&dest);
        let under_way = crate::resume::ResumeManifest::new("dl-1", url, identity, dest.clone());
        // The part file is gone or still there; the resume state says the
        // download is under way, or cannot be read.
        for (part, readable) in [(false, true), (true, true), (false, false)] {
            std::fs::write(&dest, b"the user's own").unwrap();
            if part {
                std::fs::write(part_path(&dest), b"half").unwrap();
            }
            store.save_now(&under_way).unwrap();
            if !readable {
                std::fs::write(store.manifest_path(), b"{}").unwrap();
            }
            discard(&dest).await;
            assert_eq!(std::fs::read(&dest).unwrap(), b"the user's own", "part {part}, readable {readable}");
            assert!(!part_path(&dest).exists() && !store.manifest_path().exists(), "part {part}, readable {readable}: the download's own data goes");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_staged_payload_becomes_the_destination_and_leaves_nothing_behind() {
        let d = dir("staged");
        let stage = d.join(".staging");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::create_dir_all(d.join("dl")).unwrap();
        let payload = stage.join("42.part");
        std::fs::write(&payload, b"every byte").unwrap();
        let dest = d.join("dl").join("film.mkv");
        assert_eq!(finalize_from(&payload, &dest).unwrap(), dest);
        assert_eq!(std::fs::read(&dest).unwrap(), b"every byte");
        assert!(!payload.exists());
        // Only the finished file is in the destination folder.
        let names: Vec<_> = std::fs::read_dir(d.join("dl")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("film.mkv")]);

        // A name taken since: the staged file finishes beside it, numbered.
        std::fs::write(&payload, b"second").unwrap();
        let second = finalize_from(&payload, &dest).unwrap();
        assert_eq!(second, d.join("dl").join("film (1).mkv"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"every byte");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_copy_never_replaces_a_file_and_keeps_the_part_when_it_cannot() {
        let d = dir("copy");
        let part = d.join("1.part");
        std::fs::write(&part, b"payload").unwrap();
        let taken = d.join("taken.bin");
        std::fs::write(&taken, b"someone else's").unwrap();
        let e = copy_no_replace(&part, &taken, None, &mut |_| Ok(())).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&taken).unwrap(), b"someone else's");
        assert_eq!(std::fs::read(&part).unwrap(), b"payload");
        copy_no_replace(&part, &d.join("free.bin"), None, &mut |_| Ok(())).unwrap();
        assert_eq!(std::fs::read(d.join("free.bin")).unwrap(), b"payload");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(d);
    }

    /// A copy across volumes carries the part's mark of the web, which a copy
    /// of its bytes alone would drop (ENG-067).
    #[cfg(windows)]
    #[test]
    fn a_copy_carries_the_mark_of_the_web() {
        let d = dir("copy-mark");
        let part = d.join("1.part");
        std::fs::write(&part, b"payload").unwrap();
        crate::motw::mark(&part, Some("https://files.example.com/a?sig=1"), None).unwrap();
        let to = d.join("marked.bin");
        copy_no_replace(&part, &to, None, &mut |_| Ok(())).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"payload");
        assert_eq!(crate::motw::read(&to).unwrap().as_deref(), Some("[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://files.example.com/\r\n"));
        // An unmarked part gives an unmarked copy: nothing is invented.
        std::fs::write(&part, b"plain").unwrap();
        copy_no_replace(&part, &d.join("plain.bin"), None, &mut |_| Ok(())).unwrap();
        assert_eq!(crate::motw::read(&d.join("plain.bin")).unwrap(), None);
        let _ = std::fs::remove_dir_all(d);
    }

    /// What another volume's finish leaves where: a link or rename that says
    /// "another volume" stands in for one, so this runs on any computer.
    fn across(part: &Path, dest: &Path, bound: Option<Identity>, copied: OnCopied) -> io::Result<PathBuf> {
        let other_volume = |_: &Path, _: &Path| Err(io::Error::from_raw_os_error(if cfg!(windows) { 17 } else { 18 }));
        let copied = std::cell::RefCell::new(copied);
        finalize_with(part, dest, bound, |f: &Path, t: &Path, b: Option<&Identity>| {
            place_new_linking(f, t, b, other_volume, rename_no_replace, &mut |copy| (copied.borrow_mut())(copy))
        })
    }

    fn names_in(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    /// F02: across volumes nothing is ever under the finished name but the
    /// whole file. While the bytes are copied they are under a name of the
    /// download's own; what they are is told before the name is given.
    #[test]
    fn a_finish_across_volumes_shows_the_name_only_once_the_file_is_whole() {
        let d = dir("across");
        let (stage, out) = (d.join("stage"), d.join("out"));
        std::fs::create_dir_all(&stage).unwrap();
        let part = stage.join("5.part");
        let body: Vec<u8> = (0..700_001u32).map(|i| (i % 253) as u8).collect();
        std::fs::write(&part, &body).unwrap();
        let dest = out.join("film.mkv");
        let mut told = None;
        let landed = across(&part, &dest, Identity::of_path(&part), &mut |copy| {
            assert!(std::fs::symlink_metadata(&dest).is_err(), "nothing under the finished name yet");
            assert_eq!(std::fs::read(copy).unwrap(), body, "the copy is whole when it is told");
            assert!(part.exists(), "the part is still there");
            told = crate::resume::PublishedFile::of(copy);
            Ok(())
        })
        .unwrap();
        assert_eq!(landed, dest);
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(names_in(&out), vec!["film.mkv"], "only the finished file");
        assert!(!part.exists());
        if let Some(told) = told {
            assert!(told.is(&dest), "what was told is the file that has the name");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    /// F02: a copy cut short (a crash, a normal Exit) leaves no file under
    /// the finished name and the part whole; the next finish makes the copy
    /// again and leaves nothing of the first. A copy that cannot be recorded
    /// gives no name either.
    #[test]
    fn a_copy_cut_short_is_made_again_and_leaves_nothing() {
        let d = dir("across-cut");
        let (stage, out) = (d.join("stage"), d.join("out"));
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let part = stage.join("6.part");
        std::fs::write(&part, b"every byte of it").unwrap();
        let dest = out.join("a.bin");
        // What a crash half-way leaves: this download's own copy, short.
        std::fs::write(copy_path(&part, &out), b"every by").unwrap();
        // Another program's files, one of them named like a copy.
        std::fs::write(out.join(format!("0123456789abcdef{COPY_SUFFIX}")), b"not ours").unwrap();
        std::fs::write(out.join("notes.txt"), b"a person's").unwrap();

        let e = across(&part, &dest, None, &mut |_| Err(io::Error::other("the record could not be written"))).unwrap_err();
        assert!(e.to_string().contains("could not be written"));
        assert!(!dest.exists() && !copy_path(&part, &out).exists());
        assert_eq!(std::fs::read(&part).unwrap(), b"every byte of it", "the part is as it was");

        std::fs::write(copy_path(&part, &out), b"every by").unwrap();
        assert_eq!(across(&part, &dest, None, &mut |_| Ok(())).unwrap(), dest);
        assert_eq!(std::fs::read(&dest).unwrap(), b"every byte of it");
        assert_eq!(names_in(&out), vec![format!("0123456789abcdef{COPY_SUFFIX}"), "a.bin".into(), "notes.txt".into()]);

        // Thrown away instead of finished again: the copy goes with the part.
        std::fs::write(&part, b"another").unwrap();
        std::fs::write(copy_path(&part, &out), b"ano").unwrap();
        discard_copy(&part, &out.join("b.bin"));
        assert!(!copy_path(&part, &out).exists());
        assert_eq!(std::fs::read(out.join(format!("0123456789abcdef{COPY_SUFFIX}"))).unwrap(), b"not ours");
        let _ = std::fs::remove_dir_all(d);
    }

    /// A payload staged on one volume, finished on another: set
    /// VOLTGET_TEST_SECOND_VOLUME to a folder on a different volume from the
    /// temp folder (e.g. `D:oltget-qa`). It is created and removed.
    #[test]
    #[ignore = "needs VOLTGET_TEST_SECOND_VOLUME on another volume"]
    fn a_payload_on_another_volume_is_finished_by_copying() {
        let Ok(other) = std::env::var("VOLTGET_TEST_SECOND_VOLUME") else { return };
        let other = PathBuf::from(other).join(format!("x-{}", std::process::id()));
        std::fs::create_dir_all(&other).unwrap();
        let d = dir("xvol");
        assert!(!crate::storage::same_volume(&d, &other), "the two folders must be on different volumes");
        let payload = d.join("7.part");
        let body: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&payload, &body).unwrap();
        let dest = other.join("big.bin");
        assert_eq!(finalize_from(&payload, &dest).unwrap(), dest);
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert!(!payload.exists());

        // The name is taken now: the copy lands beside it and replaces nothing.
        let second: Vec<u8> = body.iter().map(|b| b ^ 0xff).collect();
        std::fs::write(&payload, &second).unwrap();
        let landed = finalize_from(&payload, &dest).unwrap();
        assert_eq!(landed, other.join("big (1).bin"));
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(std::fs::read(&landed).unwrap(), second);
        assert!(!payload.exists());
        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(d);
    }

    // Audit run 3 (RC2 c374b0d0): code-quality: find_published stops at name (99) while first_free goes to 9999. Written to fail on RC2 and pass once fixed.
    #[test]
    fn a_file_published_past_name_99_is_still_recognised() {
        let d = dir("numbered-100");
        let dest = d.join("report.pdf");
        let far = crate::naming::numbered(&dest, 100);
        std::fs::write(&far, b"published").unwrap();
        let Some(published) = crate::resume::PublishedFile::of(&far) else {
            let _ = std::fs::remove_dir_all(d);
            return; // no file ids on this file system
        };
        let found = find_published(&dest, &published);
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(found, Some(far), "finalize can publish up to name (9999)");
    }

    /// Where a file is told by what it holds, an equal file the user had is
    /// never taken for the download's: not when both are there, and not when
    /// the part shows that the finish never happened.
    #[test]
    fn an_equal_file_of_the_users_is_not_taken_for_the_downloads() {
        let d = dir("equal");
        let (dest, part) = (d.join("setup.exe"), d.join("7.part"));
        let numbered = crate::naming::numbered(&dest, 1);
        std::fs::write(&numbered, b"the same bytes").unwrap();
        let by_content = crate::resume::PublishedFile { volume: 0, id: "0".into(), len: 14, created: 0, sample: Some(crate::resume::sample(&numbered).unwrap()), growing: false };
        assert_eq!(adopt_published(&dest, &part, &by_content), Some(numbered.clone()), "one, and no part: it is the file");
        // Stopped before the part took a name: the file there is another.
        std::fs::write(&part, b"the same bytes").unwrap();
        assert_eq!(adopt_published(&dest, &part, &by_content), None);
        assert!(part.exists(), "the part is still what the download has");
        std::fs::remove_file(&part).unwrap();
        // Two of them: which is the download's cannot be said.
        std::fs::write(&dest, b"the same bytes").unwrap();
        assert_eq!(adopt_published(&dest, &part, &by_content), None);
        assert_eq!(find_published(&d.join("not a folder").join("setup.exe"), &by_content), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Audit run 3, F15: with the identity of the file a download wrote,
    /// only that file takes the name. Another put under the part's name is
    /// refused, and nothing of either is changed or removed.
    #[cfg(windows)]
    #[test]
    fn only_the_bound_file_takes_the_name() {
        let d = dir("bound");
        let dest = d.join("setup.exe");
        let part = part_path(&dest);
        let aside = d.join("aside");
        std::fs::write(&part, b"what was downloaded").unwrap();
        let bound = Identity::of_path(&part).expect("an id on this volume");
        let opened = std::fs::File::open(&part).unwrap();
        assert!(opened_is(&opened, Some(&bound)).is_ok() && opened_is(&opened, None).is_ok());
        drop(opened);

        std::fs::rename(&part, &aside).unwrap();
        std::fs::write(&part, b"something else entirely").unwrap();
        let e = finalize_bound(&part, &dest, Some(bound)).unwrap_err();
        assert!(was_replaced(&e), "{e}");
        assert!(!dest.exists(), "the destination is untouched");
        assert_eq!(std::fs::read(&part).unwrap(), b"something else entirely");
        assert_eq!(std::fs::read(&aside).unwrap(), b"what was downloaded");
        assert!(opened_is(&std::fs::File::open(&part).unwrap(), Some(&bound)).is_err(), "a handle on the other file is told apart");
        assert!(!was_replaced(&io::Error::other("disk full")));
        // Nothing under the name is not "another file" (102): refused, but
        // as what it is.
        std::fs::rename(&part, d.join("planted")).unwrap();
        for e in [still(&part, &bound).unwrap_err(), finalize_bound(&part, &dest, Some(bound)).unwrap_err()] {
            assert!(!was_replaced(&e) && e.kind() == io::ErrorKind::NotFound, "{e}");
        }
        assert!(!dest.exists());
        std::fs::rename(d.join("planted"), &part).unwrap();

        // The bound file back under its name: it is published.
        std::fs::remove_file(&part).unwrap();
        std::fs::rename(&aside, &part).unwrap();
        assert_eq!(finalize_bound(&part, &dest, Some(bound)).unwrap(), dest);
        assert_eq!(std::fs::read(&dest).unwrap(), b"what was downloaded");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    // B-37 (d4, 2026-12-17): on Android's shared storage a finish was refused
    // the plain name although nothing stood there, and the retry counted the
    // download's own part file as using it, so it landed as `long (1).bin`.

    /// A stand-in for the file system: refuses `name` with "already exists"
    /// `times` times, then gives names as the real one does.
    fn refusing(name: PathBuf, times: usize) -> impl Fn(&Path, &Path, Option<&Identity>) -> io::Result<()> {
        let left = std::sync::atomic::AtomicUsize::new(times);
        move |from, to, bound| {
            if to == name && left.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                left.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the media store still holds this name"));
            }
            place_new_linking(from, to, bound, |a, b| std::fs::hard_link(a, b), rename_no_replace, &mut |_| Ok(()))
        }
    }

    /// A file system that refuses hard links (FAT, exFAT, FUSE, SMB), with a
    /// person's file at the name: the download takes the next number and the
    /// person's bytes stay as they are; with the name free, the download
    /// takes it (s3-tunnel, B-37). `rename` is the rename that never replaces
    /// the finish falls back to.
    fn no_link_keeps_a_persons_file(tag: &str, rename: fn(&Path, &Path) -> io::Result<()>) {
        let d = dir(tag);
        let refuse = |_: &Path, _: &Path| Err(io::Error::new(io::ErrorKind::Unsupported, "no hard links here"));
        let finish = |part: &Path, dest: &Path| {
            finalize_with(part, dest, Identity::of_path(part), |f: &Path, t: &Path, b: Option<&Identity>| place_new_linking(f, t, b, refuse, rename, &mut |_| Ok(())))
        };
        let dest = d.join("long.bin");
        std::fs::write(&dest, b"a person keeps this").unwrap();
        let part = part_path(&dest);
        std::fs::write(&part, b"the whole download").unwrap();
        let landed = finish(&part, &dest).unwrap();
        assert_eq!(landed, d.join("long (1).bin"), "{tag}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"a person keeps this", "{tag}: the person's file is unchanged");
        assert_eq!(std::fs::read(&landed).unwrap(), b"the whole download", "{tag}");
        assert!(!part.exists(), "{tag}");
        let free = d.join("free.bin");
        let part = part_path(&free);
        std::fs::write(&part, b"another download").unwrap();
        assert_eq!(finish(&part, &free).unwrap(), free, "{tag}");
        assert_eq!(std::fs::read(&free).unwrap(), b"another download", "{tag}");
        let _ = std::fs::remove_dir_all(d);
    }

    /// Hard link refused, the one-call rename that never replaces there
    /// (`renameat2(RENAME_NOREPLACE)`; `MoveFileExW` without replacing).
    #[test]
    fn without_hard_links_a_persons_file_at_the_name_is_never_replaced() {
        no_link_keeps_a_persons_file("b37-nolink", rename_no_replace);
    }

    /// Hard link refused and no `RENAME_NOREPLACE` either (`EINVAL`/`ENOSYS`):
    /// the placeholder made with `O_EXCL`, then the rename over it.
    #[cfg(not(windows))]
    #[test]
    fn without_hard_links_or_noreplace_a_persons_file_at_the_name_is_never_replaced() {
        no_link_keeps_a_persons_file("b37-nolink-reserved", reserve_then_rename);
    }

    /// A finish on a file system with neither hard links nor
    /// `RENAME_NOREPLACE`: the name is reserved, then renamed over.
    #[cfg(not(windows))]
    fn finish_reserving(part: &Path, dest: &Path) -> io::Result<PathBuf> {
        let refuse = |_: &Path, _: &Path| Err(io::Error::new(io::ErrorKind::Unsupported, "no hard links here"));
        finalize_with(part, dest, Identity::of_path(part), |f: &Path, t: &Path, b: Option<&Identity>| {
            place_new_linking(f, t, b, refuse, reserve_then_rename, &mut |_| Ok(()))
        })
    }

    /// A-14: a forced stop after the name was reserved and before the rename
    /// over it leaves VoltGet's file under the final name. The next finish of
    /// the same download takes the name back: no `name (1)` beside a file
    /// that is not the download.
    #[cfg(not(windows))]
    #[test]
    fn a_name_reserved_before_a_forced_stop_is_taken_back_by_the_same_download() {
        let d = dir("reserved");
        let dest = d.join("film.mkv");
        let part = part_path(&dest);
        std::fs::write(&part, b"the whole film").unwrap();
        // The stop: this much was done and no more.
        reserve(&part, &dest).unwrap();
        assert_eq!(finish_reserving(&part, &dest).unwrap(), dest);
        assert_eq!(std::fs::read(&dest).unwrap(), b"the whole film");
        assert_eq!(names_in(&d), vec!["film.mkv"], "only the finished file");

        // The same under a number, the plain name being a person's.
        let dest = d.join("report.pdf");
        std::fs::write(&dest, b"a person keeps this").unwrap();
        let part = part_path(&dest);
        std::fs::write(&part, b"the whole report").unwrap();
        reserve(&part, &d.join("report (1).pdf")).unwrap();
        assert_eq!(finish_reserving(&part, &dest).unwrap(), d.join("report (1).pdf"));
        assert_eq!(std::fs::read(d.join("report (1).pdf")).unwrap(), b"the whole report");
        assert_eq!(std::fs::read(&dest).unwrap(), b"a person keeps this");

        // Across volumes the name is reserved for the copy.
        let stage = d.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let part = stage.join("7.part");
        std::fs::write(&part, b"the whole song").unwrap();
        let dest = d.join("song.flac");
        reserve(&copy_path(&part, &d), &dest).unwrap();
        assert_eq!(across(&part, &dest, Identity::of_path(&part), &mut |_| Ok(())).unwrap(), dest);
        assert_eq!(std::fs::read(&dest).unwrap(), b"the whole song");
        assert_eq!(names_in(&d), vec!["film.mkv", "report (1).pdf", "report.pdf", "song.flac", "stage"]);
        let _ = std::fs::remove_dir_all(d);
    }

    /// A-14: only the whole mark, for this very file and name, shows that the
    /// file there is VoltGet's own. A person's empty file, another download's
    /// reservation, one cut short or added to, and a link are all left as
    /// they are, and the download takes the next number.
    #[cfg(not(windows))]
    #[test]
    fn a_file_not_shown_to_be_our_reservation_is_never_removed() {
        let d = dir("not-reserved");
        for tag in ["empty", "another", "elsewhere", "cut", "added", "link"] {
            let dest = d.join(format!("{tag}.bin"));
            let part = part_path(&dest);
            std::fs::write(&part, b"the whole download").unwrap();
            let mark = reservation(&part, &dest);
            let there: Vec<u8> = match tag {
                "empty" => Vec::new(),
                "another" => reservation(&d.join("9.part"), &dest).into_bytes(),
                "elsewhere" => reservation(&part, &d.join("other.bin")).into_bytes(),
                "cut" => mark.as_bytes()[..mark.len() / 2].to_vec(),
                "added" => format!("{mark}mine").into_bytes(),
                _ => mark.into_bytes(),
            };
            if tag == "link" {
                let real = d.join("real.txt");
                std::fs::write(&real, &there).unwrap();
                std::os::unix::fs::symlink(&real, &dest).unwrap();
            } else {
                std::fs::write(&dest, &there).unwrap();
            }
            let landed = finish_reserving(&part, &dest).unwrap();
            assert_eq!(landed, d.join(format!("{tag} (1).bin")), "{tag}");
            assert_eq!(std::fs::read(&landed).unwrap(), b"the whole download", "{tag}");
            assert_eq!(std::fs::read(&dest).unwrap(), there, "{tag}: what was there is unchanged");
            assert_eq!(crate::file_id::is_link(&dest), tag == "link", "{tag}");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    /// A download resumed beside its file: its part and resume record stand
    /// at the name. Refused once, it is given the plain name on the retry:
    /// its own files are not "someone else's" (B-37).
    #[test]
    fn a_retry_beside_the_downloads_own_part_and_resume_record_keeps_the_plain_name() {
        let d = dir("b37-own");
        let dest = d.join("long.bin");
        let part = part_path(&dest);
        std::fs::write(&part, b"the whole download").unwrap();
        let record = ResumeStore::for_destination(&dest).manifest_path().to_path_buf();
        std::fs::write(&record, b"{}").unwrap();
        let bound = Identity::of_path(&part);
        let landed = finalize_with(&part, &dest, bound, refusing(dest.clone(), 1)).unwrap();
        assert_eq!(landed, dest, "the plain name, not a numbered one");
        assert_eq!(std::fs::read(&dest).unwrap(), b"the whole download");
        assert!(!part.exists());
        assert!(!d.join("long (1).bin").exists());
        let _ = std::fs::remove_dir_all(d);
    }

    /// A name the file system keeps refusing with nothing there (a stale
    /// media store entry): tried twice, then the file is finished whole
    /// under the next number, and nothing is left at the refused name.
    #[test]
    fn a_name_refused_twice_with_nothing_there_finishes_under_the_next_number() {
        let d = dir("b37-stale");
        let dest = d.join("long.bin");
        let part = part_path(&dest);
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
        std::fs::write(&part, &body).unwrap();
        let landed = finalize_with(&part, &dest, Identity::of_path(&part), refusing(dest.clone(), usize::MAX)).unwrap();
        assert_eq!(landed, d.join("long (1).bin"));
        assert_eq!(std::fs::read(&landed).unwrap(), body, "the finished file is the part, byte for byte");
        assert!(std::fs::symlink_metadata(&dest).is_err(), "nothing at the refused name");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(d);
    }

    /// A file system that refuses every name: the finish fails, keeps the
    /// part as it was to be finished again, and leaves no file behind.
    #[test]
    fn a_file_system_that_refuses_every_name_keeps_the_part() {
        let d = dir("b37-every");
        let dest = d.join("long.bin");
        let part = part_path(&dest);
        std::fs::write(&part, b"kept").unwrap();
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let e = finalize_with(&part, &dest, None, |_: &Path, _: &Path, _: Option<&Identity>| {
            tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(io::Error::new(io::ErrorKind::AlreadyExists, "refused"))
        })
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(tries.load(std::sync::atomic::Ordering::SeqCst), 2 * REFUSED_FREE_NAMES, "each free name twice, then it stops");
        assert_eq!(std::fs::read(&part).unwrap(), b"kept");
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("long.bin.voltget-part")]);
        let _ = std::fs::remove_dir_all(d);
    }

    /// Real conflicts still count: a user's file at the name, another
    /// download's part at the next, another's resume record at the one after.
    /// None of them is touched, and the finish takes the first name free of all.
    #[test]
    fn genuine_conflicts_are_passed_over_and_left_alone() {
        let d = dir("b37-genuine");
        let dest = d.join("long.bin");
        std::fs::write(&dest, b"the user's own file").unwrap();
        let other_part = part_path(&d.join("long (1).bin"));
        std::fs::write(&other_part, b"another download, under way").unwrap();
        let other_record = ResumeStore::for_destination(d.join("long (2).bin")).manifest_path().to_path_buf();
        std::fs::write(&other_record, b"{\"another\": true}").unwrap();
        let part = part_path(&dest);
        std::fs::write(&part, b"ours").unwrap();
        let landed = finalize_bound(&part, &dest, Identity::of_path(&part)).unwrap();
        assert_eq!(landed, d.join("long (3).bin"));
        assert_eq!(std::fs::read(&landed).unwrap(), b"ours");
        assert_eq!(std::fs::read(&dest).unwrap(), b"the user's own file");
        assert_eq!(std::fs::read(&other_part).unwrap(), b"another download, under way");
        assert_eq!(std::fs::read(&other_record).unwrap(), b"{\"another\": true}");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(d);
    }

    /// Another download's part file beside the name, while ours is staged
    /// elsewhere: it is not ours, so a retry passes over that name even when
    /// the file system refused it with nothing finished there.
    #[test]
    fn another_downloads_part_at_the_name_is_never_taken_for_our_own() {
        let d = dir("b37-theirs");
        let dest = d.join("long.bin");
        let theirs = part_path(&dest);
        std::fs::write(&theirs, b"theirs, under way").unwrap();
        let staged = d.join("staging");
        std::fs::create_dir_all(&staged).unwrap();
        let ours = staged.join("7.part");
        std::fs::write(&ours, b"ours").unwrap();
        let landed = finalize_with(&ours, &dest, Identity::of_path(&ours), refusing(dest.clone(), 1)).unwrap();
        assert_eq!(landed, d.join("long (1).bin"));
        assert_eq!(std::fs::read(&landed).unwrap(), b"ours");
        assert_eq!(std::fs::read(&theirs).unwrap(), b"theirs, under way");
        let _ = std::fs::remove_dir_all(d);
    }

    /// Downloads with one file name finishing at once: each takes a name of
    /// its own, none replaces another, and every file is its own part.
    #[test]
    fn downloads_with_one_name_finishing_at_once_each_keep_their_own_file() {
        let d = dir("b37-concurrent");
        let dest = d.join("long.bin");
        let parts: Vec<(PathBuf, Vec<u8>)> = (0..8u8)
            .map(|i| {
                let folder = d.join(format!("staged-{i}"));
                std::fs::create_dir_all(&folder).unwrap();
                let part = folder.join("payload.part");
                let body = vec![i; 50_000 + usize::from(i)];
                std::fs::write(&part, &body).unwrap();
                (part, body)
            })
            .collect();
        let gate = std::sync::Arc::new(std::sync::Barrier::new(parts.len()));
        let landed: Vec<(PathBuf, Vec<u8>)> = std::thread::scope(|s| {
            let runs: Vec<_> = parts
                .iter()
                .map(|(part, body)| {
                    let (gate, dest) = (gate.clone(), dest.clone());
                    s.spawn(move || {
                        gate.wait();
                        (finalize_bound(part, &dest, Identity::of_path(part)).unwrap(), body.clone())
                    })
                })
                .collect();
            runs.into_iter().map(|r| r.join().unwrap()).collect()
        });
        let mut names: Vec<_> = landed.iter().map(|(p, _)| p.clone()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), parts.len(), "every download has a name of its own");
        for (path, body) in &landed {
            assert_eq!(&std::fs::read(path).unwrap(), body, "{}", path.display());
        }
        assert!(parts.iter().all(|(p, _)| !p.exists()));
        let _ = std::fs::remove_dir_all(d);
    }

    /// A completed download keeps its bytes: a later one with the same name,
    /// refused once at a free-looking moment and finishing after a real
    /// conflict, never writes over it.
    #[test]
    fn a_completed_file_is_never_changed_by_a_later_finish() {
        let d = dir("b37-completed");
        let dest = d.join("long.bin");
        let first: Vec<u8> = (0..200_000u32).map(|i| (i % 241) as u8).collect();
        std::fs::write(part_path(&dest), &first).unwrap();
        assert_eq!(finalize(&dest).unwrap(), dest);
        let before = std::fs::read(&dest).unwrap();
        let second: Vec<u8> = first.iter().map(|b| b ^ 0x5a).collect();
        let part = part_path(&dest);
        std::fs::write(&part, &second).unwrap();
        let landed = finalize_with(&part, &dest, Identity::of_path(&part), refusing(d.join("long (1).bin"), 1)).unwrap();
        assert_eq!(landed, d.join("long (1).bin"));
        assert_eq!(std::fs::read(&dest).unwrap(), before, "the completed file is unchanged");
        assert_eq!(std::fs::read(&landed).unwrap(), second);
        let _ = std::fs::remove_dir_all(d);
    }

    /// After a refusal the part is still asked for its identity: a file put
    /// under the part's name meanwhile is refused, not published (F15).
    #[test]
    fn a_part_replaced_between_tries_is_refused_after_a_refusal() {
        let d = dir("b37-replaced");
        let dest = d.join("long.bin");
        let part = part_path(&dest);
        std::fs::write(&part, b"what was downloaded").unwrap();
        let Some(bound) = Identity::of_path(&part) else {
            let _ = std::fs::remove_dir_all(d);
            return; // no file ids on this file system
        };
        let aside = d.join("aside");
        let swap = |from: &Path, to: &Path, b: Option<&Identity>| {
            if to == dest && part.exists() && b.is_some_and(|b| b.at(&part).unwrap_or(false)) {
                std::fs::rename(&part, &aside).unwrap();
                std::fs::write(&part, b"something else").unwrap();
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "refused"));
            }
            place_new_linking(from, to, b, |a, b| std::fs::hard_link(a, b), rename_no_replace, &mut |_| Ok(()))
        };
        let e = finalize_with(&part, &dest, Some(bound), swap).unwrap_err();
        assert!(was_replaced(&e), "{e}");
        assert!(std::fs::symlink_metadata(&dest).is_err() && std::fs::symlink_metadata(d.join("long (1).bin")).is_err(), "nothing published");
        assert_eq!(std::fs::read(&part).unwrap(), b"something else");
        assert_eq!(std::fs::read(&aside).unwrap(), b"what was downloaded");
        let _ = std::fs::remove_dir_all(d);
    }
}
