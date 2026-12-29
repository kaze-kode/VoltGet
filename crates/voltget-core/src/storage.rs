// SPDX-License-Identifier: AGPL-3.0-only
//! Where an unfinished download keeps its bytes and its resume state.
//!
//! Two layouts:
//!
//! * [`Staging::Staged`], the current one. The payload (the part file) is in
//!   an app-owned staging folder **on the same volume as the destination**,
//!   named by the download's immutable id, and the resume state (manifest,
//!   backup, written journal) is in the app's data folder, also by id. The
//!   destination folder only ever holds finished files: no `.voltget-part`,
//!   no `.voltget-resume.*`. Same volume, because a 100 GB download to `D:`
//!   staged on `C:` could fill the system drive and would finish with a
//!   100 GB copy instead of a rename.
//! * [`Staging::Beside`], the layout of earlier builds, kept for downloads
//!   that could not be moved (see the app's migration) and as the fallback
//!   when no staging folder can be made: `<destination>.voltget-part` and
//!   `<destination>.voltget-resume.*`. Nothing is ever lost by falling back.
//!
//! The engine does not choose: the caller (the app) decides per download and
//! puts the answer in the request. The Windows pieces a caller needs to make
//! a staging folder are here: the volume a path is on, hiding a folder, and
//! a folder only its owner (and the system) can open.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::resume::ResumeStore;

/// The file name of the resume manifest inside a staged download's
/// metadata folder, and its companions.
pub const META_MANIFEST: &str = "resume.json";
pub const META_TEMP: &str = "resume.tmp";
pub const META_BACKUP: &str = "resume.bak";
pub const META_WRITTEN: &str = "written.json";
pub const META_WRITTEN_TEMP: &str = "written.tmp";

/// The folder VoltGet makes at a volume root (or in a destination folder)
/// for staging: `<volume>\.VoltGet\staging\<owner>`.
pub const VOLUME_DIR: &str = ".VoltGet";

/// In a data folder: the staging folders it has used outside itself.
pub const STAGING_ROOTS_FILE: &str = "staging-roots.json";

/// Whether `dir` is shaped like a staging folder VoltGet made:
/// `…\.VoltGet\staging\<16 hex digits>`. Nothing else is ever removed as
/// one, whatever a list names.
pub fn is_owned_staging_dir(dir: &Path) -> bool {
    let parts: Vec<String> = dir.components().rev().take(3).map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    matches!(parts.as_slice(), [owner, staging, base]
        if owner.len() == 16 && owner.bytes().all(|b| b.is_ascii_hexdigit())
            && staging.eq_ignore_ascii_case("staging")
            && base.eq_ignore_ascii_case(VOLUME_DIR))
}

/// Remove the staging folders a data folder recorded on other volumes (the
/// uninstaller's "delete the application data"), and the `.VoltGet` and
/// `staging` folders above each when that leaves them empty. Only folders
/// [`is_owned_staging_dir`] accepts; anything else in the list is skipped.
/// The data folder itself is the caller's to remove. Returns what went.
pub fn remove_recorded_staging(state_dir: &Path) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = std::fs::read(state_dir.join(STAGING_ROOTS_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let mut removed = Vec::new();
    for dir in roots {
        if !is_owned_staging_dir(&dir) {
            tracing::warn!(dir = %dir.display(), "not a VoltGet staging folder; left alone");
            continue;
        }
        if std::fs::remove_dir_all(&dir).is_ok() {
            removed.push(dir.clone());
        }
        // `staging`, then `.VoltGet`: only if nothing else is in them
        // (another user's staging folder, say).
        for up in dir.ancestors().skip(1).take(2) {
            if std::fs::remove_dir(up).is_err() {
                break;
            }
        }
    }
    removed
}

/// Where an unfinished download lives. See the module notes.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Staging {
    /// Beside the destination, as earlier builds kept it.
    #[default]
    Beside,
    /// The payload in an app-owned staging folder on the destination's
    /// volume; the resume state in the app's data folder.
    Staged { payload: PathBuf, meta: PathBuf },
}

impl Staging {
    /// The part file of a download whose finished file is `destination`.
    pub fn part_path(&self, destination: &Path) -> PathBuf {
        match self {
            Staging::Beside => crate::partial::part_path(destination),
            Staging::Staged { payload, .. } => payload.clone(),
        }
    }

    /// Its resume state.
    pub fn resume_store(&self, destination: &Path) -> ResumeStore {
        match self {
            Staging::Beside => ResumeStore::for_destination(destination),
            Staging::Staged { meta, .. } => ResumeStore::in_dir(meta),
        }
    }

    pub fn is_staged(&self) -> bool {
        matches!(self, Staging::Staged { .. })
    }

    /// Make the folders a staged download writes into. Nothing for
    /// [`Staging::Beside`]: its folder is the destination's.
    ///
    /// A payload folder shaped like a staging folder outside the data
    /// folder (`…\.VoltGet\staging\<key>`, [`is_owned_staging_dir`]) is
    /// never simply made, or taken as it is found (audit run 3, F15; F2
    /// item 2): it goes through [`own_volume_staging`], the checks a new
    /// one gets. A recorded folder that has gone is made again, private and
    /// the user's own, or not at all; one that is there has to be three
    /// private folders of this user already, or it is an error and the
    /// session does not start in it (nothing in it is read, written or
    /// removed). The strict form on purpose: the app checks a recorded path
    /// before it hands it over ([`own_recorded_staging`]), closes a legacy
    /// folder of the user's own there and throws away what it held, and
    /// keeps a download whose folder fails elsewhere; by the time a session
    /// prepares, an honest folder is private. This is the same check where
    /// the folder is used, for every caller of the Core.
    pub fn prepare(&self) -> std::io::Result<()> {
        if let Staging::Staged { payload, meta } = self {
            if let Some(dir) = payload.parent() {
                match volume_staging_parts(dir) {
                    Some((base, key)) => {
                        own_volume_staging(base, key)?;
                    }
                    None => std::fs::create_dir_all(dir)?,
                }
            }
            std::fs::create_dir_all(meta)?;
        }
        Ok(())
    }
}

/// Linux, read only (F2 item 3): whether the folders a recorded staged
/// payload lies in (`<base>/staging/<owner>`, [`is_owned_staging_dir`]) are
/// still this user's own and private, and the folder above them still this
/// user's alone to write in. Nothing is made, changed or removed.
///
/// - `Ok(true)`: all three are there, real folders (never a link), this
///   user's, nobody else may write in them and nobody else may read the last
///   one; the payload, when there, is a regular file of this user's (never a
///   link).
/// - `Ok(false)`: one of them is gone (and with it everything below it); the
///   ones that are there pass. The caller may make them again
///   ([`Staging::prepare`]).
/// - an error: one of them is a link, a file, another user's, or open to
///   others, or the folder above is: the payload must not be taken up again.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn staged_chain_as(payload: &Path, me: u32) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let refused = |p: &Path, why: &str| std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{}: {why}", p.display()));
    let dir = payload.parent().ok_or_else(|| refused(payload, "no folder"))?;
    if !is_owned_staging_dir(dir) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{}: not a VoltGet staging folder", dir.display())));
    }
    let staging = dir.parent().ok_or_else(|| refused(dir, "no folder above"))?;
    let base = staging.parent().ok_or_else(|| refused(staging, "no folder above"))?;
    let above = base.parent().ok_or_else(|| refused(base, "no folder above"))?;
    match std::fs::metadata(above) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, format!("{}: not there (a disk that is not mounted?)", above.display())))
        }
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    if !only_owner_writes_as(above, me) {
        return Err(refused(above, "others can write in it, or it is not this user's"));
    }
    for (folder, loose) in [(base, 0o022), (staging, 0o022), (dir, 0o077)] {
        let m = match std::fs::symlink_metadata(folder) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
            Ok(m) => m,
        };
        if m.file_type().is_symlink() {
            return Err(refused(folder, "a link"));
        }
        if !m.is_dir() {
            return Err(refused(folder, "not a folder"));
        }
        if m.uid() != me {
            return Err(refused(folder, "another user's folder"));
        }
        if m.mode() & loose != 0 {
            return Err(refused(folder, "open to others"));
        }
    }
    match std::fs::symlink_metadata(payload) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
        Ok(m) if !m.file_type().is_file() => Err(refused(payload, "not a regular file")),
        Ok(m) if m.uid() != me => Err(refused(payload, "another user's file")),
        Ok(_) => Ok(true),
    }
}

/// Linux: the checks before a finished part file is given its name (F2 item
/// 3). Read only: one `lstat` of the part, and for a payload in a staging
/// folder outside the data folder the folders' checks of [`own_volume_staging`].
/// The part has to be a regular file: never a link, which
/// `link()` would publish as the link itself rather than follow. A part that
/// is not there is left to the publish step to report.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn publishable(part: &Path) -> std::io::Result<()> {
    // SAFETY: no arguments, cannot fail.
    publishable_as(part, unsafe { libc::geteuid() })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn publishable_as(part: &Path, me: u32) -> std::io::Result<()> {
    let refused = |why: &str| std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{}: {why}; the file was not published", part.display()));
    // No owner check here: a part kept beside its file on a disk whose files
    // all show one owner (FAT, NTFS mounted by root) is still ours. In a
    // staging folder the owner is checked below, as it was when it was made.
    match std::fs::symlink_metadata(part) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(m) if !m.file_type().is_file() => return Err(refused("the unfinished data is not a regular file (a link?)")),
        Ok(_) => {}
    }
    if part.parent().is_some_and(is_owned_staging_dir) {
        match staged_chain_as(part, me) {
            Ok(true) => {}
            Ok(false) => return Err(refused("its staging folder is gone")),
            Err(e) => return Err(std::io::Error::new(e.kind(), format!("the staging folder changed ({e}); the file was not published"))),
        }
    }
    Ok(())
}

/// Elsewhere: nothing to check here (Windows holds the verified file open
/// until it is published, `disk::open_guard`).
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn publishable(_part: &Path) -> std::io::Result<()> {
    Ok(())
}

/// `<base>` and `<key>` of a folder shaped `<base>\staging\<key>` with
/// `<base>` named `.VoltGet` ([`is_owned_staging_dir`]).
pub fn volume_staging_parts(dir: &Path) -> Option<(&Path, &str)> {
    if !is_owned_staging_dir(dir) {
        return None;
    }
    Some((dir.parent()?.parent()?, dir.file_name()?.to_str()?))
}

/// `<base>\staging\<key>` as a staging folder outside the data folder
/// has to be on Windows, made where it is not there. A private last folder
/// is not enough. Whoever made a folder above it owns that folder, and can
/// rename `<key>` aside whatever its ACL says; `.VoltGet` and `staging`,
/// made at a volume root, inherit an ACL that lets every signed-in user
/// rename them; a folder someone else made under this user's key stays
/// theirs to reopen after it is made "private"; and a junction planted
/// under one of the three names would be followed. So:
///
/// - the folder `<base>` is made in must not let anyone else rename or
///   remove what this user makes there ([`only_owner_replaces`]). A data
///   drive's root as Windows formats it passes. A folder that gives
///   everyone full control does not;
/// - each of the three folders is made on its own, private from the start,
///   and has to be a real folder of this user ([`own_dir`]). `.VoltGet` or
///   `staging` of this user's that an earlier build left open is made
///   private; `<key>`, the one the payloads lie in, has to be private
///   already.
///
/// This is the rule for a folder chosen for a new download, and for one a
/// session prepares ([`Staging::prepare`]). A folder a download recorded at
/// an earlier start is taken up by the app through
/// [`own_recorded_staging`], which differs in one point only (`<key>`).
///
/// The volume (the folder `<base>` is in) not being there is an error of
/// kind `NotFound`, and nothing is made.
///
/// Nothing is made or changed in a place that fails a check, and nothing
/// is removed there. An error says which folder failed and why.
#[cfg(windows)]
pub fn own_volume_staging(base: &Path, key: &str) -> std::io::Result<PathBuf> {
    win::own_volume_staging_as(base, key, &win::Sid::current_user()?, false).map(|(dir, _)| dir)
}

/// On Linux: the same three folders under the same rules, in mode bits. The
/// folder `<base>` is in has to be this user's alone to write in
/// ([`only_owner_writes`]); in one that is shared (`/tmp`, a group's folder)
/// there is no staging folder and the download is kept beside its file.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn own_volume_staging(base: &Path, key: &str) -> std::io::Result<PathBuf> {
    // SAFETY: no arguments, cannot fail.
    own_volume_staging_as(base, key, unsafe { libc::geteuid() }, false).map(|(dir, _)| dir)
}

/// `adopt_key`: a `<key>` of this user's that is open is closed and accepted
/// ([`own_recorded_staging`]) rather than refused. What comes back with the
/// folder is whether it had to be closed.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn own_volume_staging_as(base: &Path, key: &str, me: u32, adopt_key: bool) -> std::io::Result<(PathBuf, bool)> {
    let denied = |dir: &Path, why: &str| std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{}: {why}", dir.display()));
    let above = base.parent().ok_or_else(|| denied(base, "no folder above it"))?;
    // A disk that is not mounted is said so, and nothing is made for it.
    std::fs::metadata(above)?;
    if !only_owner_writes_as(above, me) {
        return Err(denied(above, "others can write in this folder (or it is not this user's), so no staging folder is kept in it"));
    }
    let staging = base.join("staging");
    let dir = staging.join(key);
    // Top down: a folder is judged only once the one above it is ours.
    own_dir_as(base, false, me)?;
    own_dir_as(&staging, false, me)?;
    let closed = own_dir_found_as(&dir, true, me, adopt_key)?;
    Ok((dir, closed))
}

/// Elsewhere: `<base>/staging/<key>` made, as before.
#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn own_volume_staging(base: &Path, key: &str) -> std::io::Result<PathBuf> {
    let fresh = !base.exists();
    let dir = base.join("staging").join(key);
    std::fs::create_dir_all(&dir)?;
    if fresh {
        let _ = hide(base);
    }
    Ok(dir)
}

/// A staging folder outside the data folder that a download recorded at an
/// earlier start, taken up again (audit run 3, F15: every reuse of a saved
/// path is checked again). The checks of [`own_volume_staging`], with one
/// difference, the owner's decision for the honest legacy case:
///
/// - `.VoltGet` and `staging` of this user's that are open to others (every
///   build before b5c3e438 left them with the volume root's ACL) are
///   closed, as for a new download;
/// - `<key>` that is this user's own but open to others is closed too, and
///   used, where a new download refuses it. The record says this user's
///   VoltGet made that folder; an open one can only be a folder the user
///   (or a tool of theirs) opened since, as no build left it so. What is
///   *in* it is another matter: while it was open others could put files
///   there, under a part's name too. So `true` comes back, and the caller
///   must not trust what the folder held for the download: the app removes
///   the download's own entries (names only, never through a link) and
///   starts it from its first byte;
/// - a `<key>` another user owns, a junction or link under any of the three
///   names, a folder above that lets others rename what is in it: refused,
///   as for a new download, and nothing there is changed.
///
/// `Ok((dir, closed))`: `closed` is whether `<key>` had to be closed now.
#[cfg(windows)]
pub fn own_recorded_staging(base: &Path, key: &str) -> std::io::Result<(PathBuf, bool)> {
    win::own_volume_staging_as(base, key, &win::Sid::current_user()?, true).map(|(dir, key)| (dir, key == win::Owned::Closed))
}

/// [`own_recorded_staging`], judged for the user `sid` (text form) rather
/// than the one running VoltGet. For tests: this computer has one account,
/// so "another user's folder" is a folder of the test's user asked about
/// as a stand-in user ([`own_dir`] has the same seam inside this crate).
#[cfg(windows)]
#[doc(hidden)]
pub fn own_recorded_staging_for(base: &Path, key: &str, sid: &str) -> std::io::Result<(PathBuf, bool)> {
    win::own_volume_staging_as(base, key, &win::Sid::parse(sid)?, true).map(|(dir, key)| (dir, key == win::Owned::Closed))
}

/// On Linux: the same.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn own_recorded_staging(base: &Path, key: &str) -> std::io::Result<(PathBuf, bool)> {
    // SAFETY: no arguments, cannot fail.
    own_volume_staging_as(base, key, unsafe { libc::geteuid() }, true)
}

/// [`own_recorded_staging`], judged for the user `uid` (tests: this machine
/// may have one account).
#[cfg(any(target_os = "linux", target_os = "android"))]
#[doc(hidden)]
pub fn own_recorded_staging_for(base: &Path, key: &str, uid: u32) -> std::io::Result<(PathBuf, bool)> {
    own_volume_staging_as(base, key, uid, true)
}

/// Elsewhere: made as before, never closed.
#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn own_recorded_staging(base: &Path, key: &str) -> std::io::Result<(PathBuf, bool)> {
    own_volume_staging(base, key).map(|dir| (dir, false))
}

/// The root of the volume `path` is on, as Windows mounts it: `D:\`, a
/// mounted folder such as `D:\Mounted\`, or `\\server\share\`. `path` need
/// not exist, only its volume. `None` when Windows cannot tell (the drive is
/// not there).
#[cfg(windows)]
pub fn volume_root(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
    // Any length (ENG-064); the answer then comes back verbatim too, and is
    // given back in the ordinary form callers compare with.
    let wide = crate::long_path::wide(path);
    let mut out = vec![0u16; 1024];
    // SAFETY: `wide` is NUL-terminated; `out` is writable for its length.
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), out.as_mut_ptr(), out.len() as u32) };
    if ok == 0 {
        return None;
    }
    let len = out.iter().position(|&c| c == 0).unwrap_or(out.len());
    let root = crate::long_path::ordinary(PathBuf::from(std::ffi::OsString::from_wide(&out[..len])));
    root.exists().then_some(root)
}

#[cfg(not(windows))]
pub fn volume_root(path: &Path) -> Option<PathBuf> {
    path.ancestors().last().map(Path::to_path_buf)
}

/// Whether two existing folders are on one volume: the volume serial of
/// each, which a drive letter and a mounted folder of the same volume share.
pub fn same_volume(a: &Path, b: &Path) -> bool {
    match (crate::file_id::of(a), crate::file_id::of(b)) {
        (Ok(x), Ok(y)) => x.volume == y.volume && x.volume != 0,
        _ => false,
    }
}

/// Hide a folder VoltGet made (Hidden + System, like `$RECYCLE.BIN`), so
/// Explorer's default view does not show it. Presentation only: what keeps
/// other users out is [`restrict_to_owner`].
#[cfg(windows)]
pub fn hide(dir: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM};
    let wide = crate::long_path::wide(dir);
    // SAFETY: `wide` is a NUL-terminated path.
    if unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn hide(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Give a folder VoltGet made a protected ACL: full control for the user
/// running VoltGet, SYSTEM and Administrators, and nobody else; inherited by
/// what is made inside it. A staging folder at a volume root would otherwise
/// inherit that root's ACL, which on a data drive often lets every user in.
#[cfg(windows)]
pub fn restrict_to_owner(dir: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, SetFileSecurityW, TokenUser, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let err = std::io::Error::last_os_error;
    // SAFETY (whole block): every buffer is sized from what Windows asked
    // for, every out-pointer is valid, and each allocation Windows makes
    // (the SID string, the descriptor) is freed with LocalFree once used.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(err());
        }
        let mut need = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut need);
        let mut buf = vec![0u8; need as usize];
        let got = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), need, &mut need);
        windows_sys::Win32::Foundation::CloseHandle(token);
        if got == 0 {
            return Err(err());
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_w: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid_w) == 0 {
            return Err(err());
        }
        let len = (0..).take_while(|&i| *sid_w.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(sid_w, len));
        LocalFree(sid_w.cast());

        // P: protected (nothing inherited from the parent); OICI: files and
        // folders inside inherit it; FA: full access.
        let sddl = format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        let sddl_w: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl_w.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
            return Err(err());
        }
        let path_w = crate::long_path::wide(dir);
        let ok = SetFileSecurityW(path_w.as_ptr(), DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, sd);
        LocalFree(sd.cast());
        if ok == 0 {
            return Err(err());
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn restrict_to_owner(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Linux: `dir` as a folder only the user running VoltGet can change, made
/// (mode 0700) if it is not there. It has to be a real folder, never a link
/// to one, and this user's own; one that group or others could write in is
/// made private first. `private` asks for more, as the folder the payloads
/// lie in needs: nobody else may read it either. The folder is opened
/// without following a link and judged through that handle, so what was
/// checked is what was changed. An error means: do not use it.
///
/// What the mode bits cannot say is who may rename the folder itself: that
/// is the folder above, which the caller has to have checked first
/// ([`only_owner_writes`], or this function on the way down).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn own_dir(dir: &Path, private: bool) -> std::io::Result<()> {
    // SAFETY: no arguments, cannot fail.
    own_dir_as(dir, private, unsafe { libc::geteuid() })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn own_dir_as(dir: &Path, private: bool, me: u32) -> std::io::Result<()> {
    own_dir_found_as(dir, private, me, true).map(|_| ())
}

/// [`own_dir_as`], saying whether an open folder had to be closed. Without
/// `close`, one that was there open is refused and left as it is.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn own_dir_found_as(dir: &Path, private: bool, me: u32, close: bool) -> std::io::Result<bool> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    let denied = |why: &str| std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{}: {why}", dir.display()));
    let made = match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };
    // A link in its place fails here (ELOOP), and so does a file (ENOTDIR).
    let handle = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC).open(dir)?;
    let loose = if private { 0o077 } else { 0o022 };
    let meta = handle.metadata()?;
    if !meta.is_dir() {
        return Err(denied("not a folder"));
    }
    if meta.uid() != me {
        return Err(denied("another user's folder"));
    }
    if meta.mode() & loose != 0 {
        if !close && !made {
            return Err(denied("open to other users, so never a staging folder VoltGet made"));
        }
        handle.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        // A file system that keeps no modes of its own says yes and changes
        // nothing.
        if handle.metadata()?.mode() & loose != 0 {
            return Err(denied("it cannot be made private on this file system"));
        }
        return Ok(!made);
    }
    Ok(false)
}

/// Linux: whether only the user running VoltGet decides what `dir` holds:
/// it is this user's folder, and neither its group nor others can write in
/// it. Anyone who can write in a folder can rename what is in it, so a
/// private folder made inside one that fails this is not private for long.
/// (A group only this user is in cannot be told from one others are in
/// without reading the whole user database, so a group that may write
/// counts as others.)
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn only_owner_writes(dir: &Path) -> bool {
    // SAFETY: no arguments, cannot fail.
    only_owner_writes_as(dir, unsafe { libc::geteuid() })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn only_owner_writes_as(dir: &Path, me: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(dir).map(|m| m.is_dir() && m.uid() == me && m.mode() & 0o022 == 0).unwrap_or(false)
}

/// Windows: `dir` as a folder of the user running VoltGet that nobody else
/// can open, change, rename or remove, made if it is not there. Private is
/// what VoltGet's own folders carry: a protected ACL (nothing inherited)
/// with full access for the user, SYSTEM and Administrators, and no entry
/// for anyone else.
///
/// - A folder that is not there is made with that ACL, and owned by the
///   user, in one step: there is no moment in which someone else could
///   open it.
/// - One that is there has to be a real folder, never a junction or a link,
///   and the user's own (or Administrators', as one made while elevated
///   is). A folder's owner can rewrite its ACL whenever they like, so
///   someone else's folder is never used, whatever its ACL says now.
/// - With `private` false, an own folder that is open to others is made
///   private: earlier builds left `.VoltGet` and `staging` with the ACL
///   they inherited from the volume root. With `private` true, as for the
///   folder the payloads lie in, it has to be private already. Earlier
///   builds made that one private too, so one that is not was never
///   VoltGet's, and others may have put files of their own into it.
///
/// The folder is opened without following a link, and judged and changed
/// through that one handle: what was checked is what was changed. An error
/// means: do not use it. Nothing that fails a check is changed.
///
/// A folder's own ACL does not decide alone who may rename it: the folder
/// above has a say ([`only_owner_replaces`], or this function on the way
/// down).
#[cfg(windows)]
pub fn own_dir(dir: &Path, private: bool) -> std::io::Result<()> {
    win::own_dir_as(dir, private, &win::Sid::current_user()?)
}

/// Windows: whether what the user running VoltGet makes in `dir` stays where
/// it is, because nobody else can rename or remove it from there. Others may
/// well be allowed to make things of their own in `dir` (on a data drive's
/// root every user usually is). What they must not have is the right to
/// delete or rename what is not theirs (`FILE_DELETE_CHILD`, which "Full
/// control" includes and "Modify" does not), nor a way to give it to
/// themselves: owning `dir`, or the right to change its ACL or its owner.
/// SYSTEM, Administrators and TrustedInstaller are not "others". A folder
/// without an ACL (FAT, exFAT) lets everyone do everything.
///
/// A private folder made inside a folder that fails this is not private for
/// long: it can be renamed aside and another put in its place.
#[cfg(windows)]
pub fn only_owner_replaces(dir: &Path) -> bool {
    win::Sid::current_user().map(|me| win::only_owner_replaces_as(dir, &me)).unwrap_or(false)
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::io;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, GENERIC_ALL, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW, GetSecurityInfo, SDDL_REVISION_1,
        SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        AclSizeInformation, GetAce, GetAclInformation, GetLengthSid, GetSecurityDescriptorControl, GetTokenInformation, SetKernelObjectSecurity,
        TokenUser, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, GetFileInformationByHandle, RemoveDirectoryW, BY_HANDLE_FILE_INFORMATION, FILE_ALL_ACCESS,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const SYSTEM: &str = "S-1-5-18";
    const ADMINISTRATORS: &str = "S-1-5-32-544";
    const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

    /// ACE types and the one flag read here (`winnt.h`).
    const ACE_ALLOWED: u8 = 0;
    const ACE_DENIED: u8 = 1;
    const ACE_INHERIT_ONLY: u8 = 0x08;

    /// A security identifier, copied out of wherever Windows had it.
    #[derive(Clone, PartialEq, Eq)]
    pub(super) struct Sid(Vec<u32>);

    impl Sid {
        /// SAFETY: `sid` must point at a valid SID.
        unsafe fn copy_of(sid: PSID) -> Sid {
            // 8 bytes and 4 for each sub-authority: whole words, and a
            // buffer of words has the alignment a SID needs.
            let len = GetLengthSid(sid) as usize;
            let mut words = vec![0u32; len.div_ceil(4)];
            std::ptr::copy_nonoverlapping(sid.cast::<u8>(), words.as_mut_ptr().cast::<u8>(), len);
            Sid(words)
        }

        pub(super) fn parse(text: &str) -> io::Result<Sid> {
            let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
            let mut sid: PSID = std::ptr::null_mut();
            // SAFETY: a NUL-terminated string and a valid out-pointer; the
            // SID Windows allocates is copied, then freed.
            unsafe {
                if ConvertStringSidToSidW(wide.as_ptr(), &mut sid) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let copy = Sid::copy_of(sid);
                LocalFree(sid.cast());
                Ok(copy)
            }
        }

        /// The user this process runs as.
        pub(super) fn current_user() -> io::Result<Sid> {
            // SAFETY: the buffer is the size Windows asked for, and the SID
            // it holds is copied before the buffer goes.
            unsafe {
                let mut token: HANDLE = std::ptr::null_mut();
                if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut need = 0u32;
                GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut need);
                // Words, for the alignment of the structure read from it.
                let mut buf = vec![0u64; (need as usize).div_ceil(8)];
                let got = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), need, &mut need);
                let e = io::Error::last_os_error();
                CloseHandle(token);
                if got == 0 {
                    return Err(e);
                }
                Ok(Sid::copy_of((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid))
            }
        }

        pub(super) fn text(&self) -> io::Result<String> {
            let mut out: *mut u16 = std::ptr::null_mut();
            // SAFETY: a valid SID; the string Windows allocates is NUL-
            // terminated, copied, then freed.
            unsafe {
                if ConvertSidToStringSidW(self.as_ptr(), &mut out) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let len = (0..).take_while(|&i| *out.add(i) != 0).count();
                let text = String::from_utf16_lossy(std::slice::from_raw_parts(out, len));
                LocalFree(out.cast());
                Ok(text)
            }
        }

        fn as_ptr(&self) -> PSID {
            self.0.as_ptr() as PSID
        }
    }

    /// The descriptor of a folder of VoltGet's own: owned by `user`, and a
    /// protected ACL with full access for `user`, SYSTEM and Administrators
    /// that what is made inside inherits.
    struct Descriptor(PSECURITY_DESCRIPTOR);

    impl Descriptor {
        fn private_to(user: &Sid) -> io::Result<Descriptor> {
            let sid = user.text()?;
            Descriptor::from_sddl(&format!("O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"))
        }

        fn from_sddl(sddl: &str) -> io::Result<Descriptor> {
            let wide: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: a NUL-terminated string and a valid out-pointer.
            if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(wide.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Descriptor(sd))
        }
    }

    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: allocated by Windows for us, freed once.
            unsafe { LocalFree(self.0.cast()) };
        }
    }

    /// One entry of an ACL. `sid` is `None` for a kind of entry not read
    /// here (an object or callback entry), which is then never trusted.
    struct Ace {
        kind: u8,
        inherit_only: bool,
        mask: u32,
        sid: Option<Sid>,
    }

    /// What a folder's descriptor says, as far as it is judged here.
    struct Security {
        owner: Sid,
        /// The ACL takes nothing from the folder above.
        protected: bool,
        /// `None`: no ACL at all, which lets everyone do everything.
        dacl: Option<Vec<Ace>>,
    }

    impl Security {
        /// As VoltGet makes its own folders: nothing inherited, full access
        /// for `me`, and nobody named but `me`, SYSTEM and Administrators.
        fn private_to(&self, me: &Sid, system: &Sid, admins: &Sid) -> bool {
            let Some(aces) = &self.dacl else { return false };
            self.protected
                && aces.iter().all(|a| a.kind == ACE_ALLOWED && a.sid.as_ref().is_some_and(|s| s == me || s == system || s == admins))
                && aces.iter().any(|a| {
                    a.sid.as_ref() == Some(me) && !a.inherit_only && (a.mask & FILE_ALL_ACCESS == FILE_ALL_ACCESS || a.mask & GENERIC_ALL != 0)
                })
        }
    }

    struct Handle(HANDLE);

    impl Handle {
        /// Open what is at `wide`, sharing everything (this must never stand
        /// in the way of the user or of a download). With `follow` false it
        /// is the thing itself, never what a junction or link points at.
        fn open(wide: &[u16], access: u32, follow: bool) -> io::Result<Handle> {
            let flags = FILE_FLAG_BACKUP_SEMANTICS | if follow { 0 } else { FILE_FLAG_OPEN_REPARSE_POINT };
            // SAFETY: a NUL-terminated path; the other arguments are plain values.
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    access,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    flags,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(Handle(handle))
        }

        fn attributes(&self) -> io::Result<u32> {
            // SAFETY: a live handle and a zeroed plain-old-data structure for the call to fill.
            unsafe {
                let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
                if GetFileInformationByHandle(self.0, &mut info) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(info.dwFileAttributes)
            }
        }

        fn security(&self) -> io::Result<Security> {
            // SAFETY: a live handle and valid out-pointers. The owner and
            // the ACL point into the descriptor Windows allocates, which is
            // freed only after everything read from it is copied.
            unsafe {
                let mut owner: PSID = std::ptr::null_mut();
                let mut dacl: *mut ACL = std::ptr::null_mut();
                let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
                let rc = GetSecurityInfo(
                    self.0,
                    SE_FILE_OBJECT,
                    OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                    &mut owner,
                    std::ptr::null_mut(),
                    &mut dacl,
                    std::ptr::null_mut(),
                    &mut sd,
                );
                if rc != 0 {
                    return Err(io::Error::from_raw_os_error(rc as i32));
                }
                let read = (|| {
                    if owner.is_null() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "a folder without an owner"));
                    }
                    let (mut control, mut revision) = (0u16, 0u32);
                    if GetSecurityDescriptorControl(sd, &mut control, &mut revision) == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let aces = if dacl.is_null() { None } else { Some(aces_of(dacl)?) };
                    Ok(Security { owner: Sid::copy_of(owner), protected: control & SE_DACL_PROTECTED != 0, dacl: aces })
                })();
                LocalFree(sd.cast());
                read
            }
        }

        /// Replace the folder's ACL by `descriptor`'s, protected or not.
        /// Needs a handle opened with `WRITE_DAC`.
        fn set_dacl(&self, descriptor: &Descriptor, protection: u32) -> io::Result<()> {
            // SAFETY: a live handle and a valid descriptor.
            if unsafe { SetKernelObjectSecurity(self.0, DACL_SECURITY_INFORMATION | protection, descriptor.0) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: opened by us, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// SAFETY: `dacl` must point at a valid ACL.
    unsafe fn aces_of(dacl: *const ACL) -> io::Result<Vec<Ace>> {
        let mut size: ACL_SIZE_INFORMATION = std::mem::zeroed();
        let asked = std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32;
        if GetAclInformation(dacl, (&mut size as *mut ACL_SIZE_INFORMATION).cast(), asked, AclSizeInformation) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut aces = Vec::with_capacity(size.AceCount as usize);
        for i in 0..size.AceCount {
            let mut ace: *mut c_void = std::ptr::null_mut();
            if GetAce(dacl, i, &mut ace) == 0 {
                return Err(io::Error::last_os_error());
            }
            let header = *ace.cast::<ACE_HEADER>();
            let inherit_only = header.AceFlags & ACE_INHERIT_ONLY != 0;
            // An allowing and a denying entry have one layout: the header,
            // the rights, then the SID.
            aces.push(if header.AceType == ACE_ALLOWED || header.AceType == ACE_DENIED {
                let entry = ace.cast::<ACCESS_ALLOWED_ACE>();
                let sid = std::ptr::addr_of_mut!((*entry).SidStart).cast::<c_void>();
                Ace { kind: header.AceType, inherit_only, mask: (*entry).Mask, sid: Some(Sid::copy_of(sid)) }
            } else {
                Ace { kind: header.AceType, inherit_only, mask: 0, sid: None }
            });
        }
        Ok(aces)
    }

    /// How [`own_dir_found_as`] found a folder it accepted.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Owned {
        /// Not there: made now, private.
        Made,
        /// There, this user's, and private already.
        Private,
        /// There, this user's, open to others: made private now.
        Closed,
    }

    pub(super) fn own_dir_as(dir: &Path, private: bool, me: &Sid) -> io::Result<()> {
        own_dir_found_as(dir, private, me).map(|_| ())
    }

    pub(super) fn own_dir_found_as(dir: &Path, private: bool, me: &Sid) -> io::Result<Owned> {
        let wide = crate::long_path::wide(dir);
        let ours = Descriptor::private_to(me)?;
        let attributes =
            SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: ours.0, bInheritHandle: 0 };
        // SAFETY: a NUL-terminated path, and a descriptor that outlives the call.
        let made = if unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) } != 0 {
            true
        } else {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
            false
        };
        let checked = check_own(dir, &wide, private, made, me, &ours);
        if checked.is_err() && made {
            // What was made here and cannot be used does not stay.
            // SAFETY: a NUL-terminated path.
            unsafe { RemoveDirectoryW(wide.as_ptr()) };
        }
        checked
    }

    fn check_own(dir: &Path, wide: &[u16], private: bool, made: bool, me: &Sid, ours: &Descriptor) -> io::Result<Owned> {
        let denied = |why: &str| io::Error::new(io::ErrorKind::PermissionDenied, format!("{}: {why}", dir.display()));
        // With the right to change the ACL where we have it (a folder's
        // owner always has); otherwise only to look at it.
        let (handle, can_change) = match Handle::open(wide, READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES, false) {
            Ok(h) => (h, true),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => (Handle::open(wide, READ_CONTROL | FILE_READ_ATTRIBUTES, false)?, false),
            Err(e) => return Err(e),
        };
        let attributes = handle.attributes()?;
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(denied("a junction or a link, not a folder"));
        }
        if attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(denied("not a folder"));
        }
        let (system, admins) = (Sid::parse(SYSTEM)?, Sid::parse(ADMINISTRATORS)?);
        let security = handle.security()?;
        if security.owner != *me && security.owner != admins {
            return Err(denied("another user's folder"));
        }
        if security.private_to(me, &system, &admins) {
            return Ok(if made { Owned::Made } else { Owned::Private });
        }
        if private && !made {
            return Err(denied("open to other users, so never a staging folder VoltGet made"));
        }
        if !can_change {
            return Err(denied("open to other users, and its permissions are not ours to change"));
        }
        handle.set_dacl(ours, PROTECTED_DACL_SECURITY_INFORMATION)?;
        // A file system that keeps no ACLs says yes and changes nothing.
        if !handle.security()?.private_to(me, &system, &admins) {
            return Err(denied("it cannot be made private on this file system"));
        }
        Ok(if made { Owned::Made } else { Owned::Closed })
    }

    /// `<base>\staging\<key>` for `me` (see [`super::own_volume_staging`]).
    /// `adopt_key`: a `<key>` of `me`'s own that is open is closed and
    /// accepted ([`super::own_recorded_staging`]) rather than refused. What
    /// comes back with the folder is how `<key>` was found.
    pub(super) fn own_volume_staging_as(base: &Path, key: &str, me: &Sid, adopt_key: bool) -> io::Result<(std::path::PathBuf, Owned)> {
        let denied = |dir: &Path, why: &str| io::Error::new(io::ErrorKind::PermissionDenied, format!("{}: {why}", dir.display()));
        let above = base.parent().ok_or_else(|| denied(base, "no folder above it"))?;
        // A volume that is not there (a drive unplugged) is said so, and
        // nothing is made for it.
        std::fs::metadata(above)?;
        if !only_owner_replaces_as(above, me) {
            return Err(denied(above, "others can rename or remove what is made in this folder, so no staging folder is kept in it"));
        }
        let fresh = std::fs::symlink_metadata(base).is_err();
        let staging = base.join("staging");
        let dir = staging.join(key);
        // Top down: a folder is judged only once the one above it is ours
        // and private, so nobody can change what is under it meanwhile.
        own_dir_as(base, false, me)?;
        own_dir_as(&staging, false, me)?;
        let found = own_dir_found_as(&dir, !adopt_key, me)?;
        if fresh {
            let _ = super::hide(base);
        }
        Ok((dir, found))
    }

    pub(super) fn only_owner_replaces_as(dir: &Path, me: &Sid) -> bool {
        let judged = (|| -> io::Result<bool> {
            // The folder a path leads to: a download folder may itself be a
            // junction the user set up.
            let handle = Handle::open(&crate::long_path::wide(dir), READ_CONTROL | FILE_READ_ATTRIBUTES, true)?;
            if handle.attributes()? & FILE_ATTRIBUTE_DIRECTORY == 0 {
                return Ok(false);
            }
            let trusted = [me.clone(), Sid::parse(SYSTEM)?, Sid::parse(ADMINISTRATORS)?, Sid::parse(TRUSTED_INSTALLER)?];
            let security = handle.security()?;
            if !trusted.contains(&security.owner) {
                return Ok(false);
            }
            let Some(aces) = security.dacl else { return Ok(false) };
            // Rights over what others made here, or over the ACL itself.
            let takes = FILE_DELETE_CHILD | WRITE_DAC | WRITE_OWNER | GENERIC_ALL;
            Ok(!aces.iter().any(|a| {
                // An inherit-only entry is for what is made inside, not for
                // this folder; a denying entry gives nothing.
                !a.inherit_only
                    && a.kind != ACE_DENIED
                    && match &a.sid {
                        Some(sid) => !trusted.contains(sid) && a.mask & takes != 0,
                        None => true,
                    }
            }))
        })();
        judged.unwrap_or(false)
    }

    /// For tests: replace a folder's ACL by the one `sddl` describes
    /// (`D:P…` protected, `D:…` not).
    #[cfg(test)]
    pub(super) fn set_dacl(dir: &Path, sddl: &str) -> io::Result<()> {
        use windows_sys::Win32::Security::UNPROTECTED_DACL_SECURITY_INFORMATION;
        let handle = Handle::open(&crate::long_path::wide(dir), READ_CONTROL | WRITE_DAC, false)?;
        let protection = if sddl.starts_with("D:P") { PROTECTED_DACL_SECURITY_INFORMATION } else { UNPROTECTED_DACL_SECURITY_INFORMATION };
        handle.set_dacl(&Descriptor::from_sddl(sddl)?, protection)
    }

    /// For tests: a folder's owner and ACL as text.
    #[cfg(test)]
    pub(super) fn describe(dir: &Path) -> String {
        let handle = Handle::open(&crate::long_path::wide(dir), READ_CONTROL, false).unwrap();
        let security = handle.security().unwrap();
        let aces = security.dacl.map(|aces| {
            let entry = |a: &Ace| {
                let sid = a.sid.as_ref().map(|s| s.text().unwrap()).unwrap_or_default();
                format!("{}:{}{:#x}:{sid}", a.kind, if a.inherit_only { "io:" } else { "" }, a.mask)
            };
            aces.iter().map(entry).collect::<Vec<_>>().join(" ")
        });
        format!("owner {} protected {} acl {aces:?}", security.owner.text().unwrap(), security.protected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voltget-storage-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn beside_keeps_the_layout_of_earlier_builds() {
        let dest = Path::new(r"C:\Downloads\film.mkv");
        assert_eq!(Staging::Beside.part_path(dest), PathBuf::from(r"C:\Downloads\film.mkv.voltget-part"));
        assert!(Staging::Beside
            .resume_store(dest)
            .manifest_path()
            .to_string_lossy()
            .ends_with("film.mkv.voltget-resume.json"));
    }

    #[test]
    fn staged_puts_nothing_beside_the_destination() {
        let d = dir("staged");
        let s = Staging::Staged { payload: d.join("stage").join("7.part"), meta: d.join("meta").join("7") };
        let dest = d.join("downloads").join("film.mkv");
        assert_eq!(s.part_path(&dest), d.join("stage").join("7.part"));
        assert_eq!(s.resume_store(&dest).manifest_path(), d.join("meta").join("7").join(META_MANIFEST));
        for p in s.resume_store(&dest).written_paths() {
            assert!(!p.starts_with(d.join("downloads")), "{}", p.display());
        }
        s.prepare().unwrap();
        assert!(d.join("stage").is_dir() && d.join("meta").join("7").is_dir());
        let _ = std::fs::remove_dir_all(&d);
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

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_folder_of_ours_is_made_private_and_one_left_open_is_closed() {
        let d = dir("own");
        // Made new: private whatever the umask.
        let made = d.join("made");
        own_dir(&made, false).unwrap();
        assert_eq!(mode(&made), 0o700);
        own_dir(&made, true).unwrap();
        // One an earlier build left open to its group, or to everyone.
        for (name, was) in [("group", 0o775), ("all", 0o777)] {
            let p = d.join(name);
            std::fs::create_dir(&p).unwrap();
            chmod(&p, was);
            own_dir(&p, false).unwrap();
            assert_eq!(mode(&p), 0o700, "{name}");
        }
        // Readable by others is enough above the payloads and not for them.
        let readable = d.join("readable");
        std::fs::create_dir(&readable).unwrap();
        chmod(&readable, 0o755);
        own_dir(&readable, false).unwrap();
        assert_eq!(mode(&readable), 0o755, "a folder nobody else can write in is left as it is");
        own_dir(&readable, true).unwrap();
        assert_eq!(mode(&readable), 0o700);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_link_a_file_or_another_users_folder_is_never_taken_for_ours() {
        let d = dir("notours");
        // A link to a folder of ours: not followed, and the folder it points
        // at keeps its mode and stays empty.
        let target = d.join("target");
        std::fs::create_dir(&target).unwrap();
        chmod(&target, 0o755);
        let link = d.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for private in [false, true] {
            assert!(own_dir(&link, private).is_err(), "a link is refused");
        }
        assert_eq!(mode(&target), 0o755, "what the link points at was not touched");
        // A link that points nowhere, and a file.
        let dangling = d.join("dangling");
        std::os::unix::fs::symlink(d.join("nothing-here"), &dangling).unwrap();
        assert!(own_dir(&dangling, true).is_err());
        assert!(!d.join("nothing-here").exists(), "nothing was made through the link");
        let file = d.join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(own_dir(&file, true).is_err());
        // Someone else's folder: the same folder, asked about as another
        // user. Its mode is not changed either.
        // SAFETY: no arguments, cannot fail.
        let me = unsafe { libc::geteuid() };
        let theirs = d.join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        chmod(&theirs, 0o777);
        let e = own_dir_as(&theirs, true, me.wrapping_add(1)).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        assert_eq!(mode(&theirs), 0o777);
        // A folder that cannot be made: its parent is not there.
        assert!(own_dir(&d.join("no").join("parent"), true).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn only_a_folder_nobody_else_can_write_in_is_ours_alone() {
        let d = dir("alone");
        // SAFETY: no arguments, cannot fail.
        let me = unsafe { libc::geteuid() };
        for (m, ours) in [(0o700, true), (0o755, true), (0o750, true), (0o775, false), (0o777, false), (0o1777, false), (0o757, false)] {
            chmod(&d, m);
            assert_eq!(only_owner_writes(&d), ours, "{m:o}");
        }
        chmod(&d, 0o755);
        assert!(!only_owner_writes_as(&d, me.wrapping_add(1)), "another user's folder");
        assert!(!only_owner_writes(&d.join("not-there")));
        std::fs::write(d.join("file"), b"x").unwrap();
        assert!(!only_owner_writes(&d.join("file")), "a file is no folder");
        // The system's shared temporary folder, unless this is root's own.
        if me != 0 {
            assert!(!only_owner_writes(Path::new("/tmp")));
            assert!(!only_owner_writes(Path::new("/")));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `<d>/disk/.VoltGet/staging/<key>/7.part`, made as the app makes it.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn staged_payload(d: &Path) -> PathBuf {
        let disk = d.join("disk");
        std::fs::create_dir_all(&disk).unwrap();
        chmod(&disk, 0o755);
        let dir = disk.join(VOLUME_DIR).join("staging").join("0123456789abcdef");
        Staging::Staged { payload: dir.join("7.part"), meta: d.join("meta").join("7") }.prepare().unwrap();
        std::fs::write(dir.join("7.part"), b"data").unwrap();
        dir.join("7.part")
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_staging_folder_made_again_by_prepare_is_private_all_the_way_down() {
        let d = dir("prepare");
        let payload = staged_payload(&d);
        let dir = payload.parent().unwrap();
        for p in [dir.parent().unwrap().parent().unwrap(), dir.parent().unwrap(), dir] {
            assert_eq!(mode(p), 0o700, "{}", p.display());
        }
        assert!(staged_chain_as(&payload, unsafe { libc::geteuid() }).unwrap());
        // In a folder others can write in: refused, and nothing is made.
        let shared = d.join("shared");
        std::fs::create_dir(&shared).unwrap();
        chmod(&shared, 0o777);
        let s = Staging::Staged { payload: shared.join(VOLUME_DIR).join("staging").join("0123456789abcdef").join("7.part"), meta: d.join("meta").join("8") };
        assert!(s.prepare().is_err());
        assert_eq!(std::fs::read_dir(&shared).unwrap().count(), 0, "nothing was made in it");
        // A link where the last folder belongs: refused, not followed.
        let victim = d.join("victim");
        std::fs::create_dir(&victim).unwrap();
        chmod(&victim, 0o755);
        std::fs::rename(dir, d.join("aside")).unwrap();
        std::os::unix::fs::symlink(&victim, dir).unwrap();
        assert!(Staging::Staged { payload: payload.clone(), meta: d.join("meta").join("7") }.prepare().is_err());
        assert_eq!(mode(&victim), 0o755, "what the link points at was not touched");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_staged_payload_is_only_published_from_a_folder_that_is_still_private() {
        let d = dir("publishable");
        // SAFETY: no arguments, cannot fail.
        let me = unsafe { libc::geteuid() };
        let payload = staged_payload(&d);
        publishable(&payload).unwrap();
        // Not there yet: left to the publish step to report.
        publishable(&payload.with_file_name("8.part")).unwrap();
        // Another user's payload, folder or folder above.
        assert!(publishable_as(&payload, me.wrapping_add(1)).is_err());
        assert!(staged_chain_as(&payload, me.wrapping_add(1)).is_err());
        // Opened to others, at each level.
        let dir = payload.parent().unwrap().to_path_buf();
        for (p, open, back) in [(d.join("disk"), 0o775, 0o755), (dir.parent().unwrap().parent().unwrap().to_path_buf(), 0o777, 0o700), (dir.clone(), 0o750, 0o700)] {
            chmod(&p, open);
            assert!(publishable(&payload).is_err(), "{} {open:o}", p.display());
            assert_eq!(mode(&p), open, "the check changes nothing");
            chmod(&p, back);
        }
        publishable(&payload).unwrap();
        // The part file replaced by a link (`link()` would publish the link
        // itself): refused, and what it points at is untouched.
        let victim = d.join("victim.bin");
        std::fs::write(&victim, b"theirs").unwrap();
        std::fs::remove_file(&payload).unwrap();
        std::os::unix::fs::symlink(&victim, &payload).unwrap();
        assert!(publishable(&payload).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"theirs");
        // A part kept beside its file: only the part itself is checked.
        let beside = d.join("disk").join("film.mkv.voltget-part");
        std::fs::write(&beside, b"x").unwrap();
        publishable(&beside).unwrap();
        std::fs::remove_file(&beside).unwrap();
        std::os::unix::fs::symlink(&victim, &beside).unwrap();
        assert!(publishable(&beside).is_err());
        // The folders gone under it.
        std::fs::remove_file(&payload).unwrap();
        std::fs::remove_dir_all(d.join("disk").join(VOLUME_DIR)).unwrap();
        assert!(!staged_chain_as(&payload, unsafe { libc::geteuid() }).unwrap(), "gone, not refused");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_and_its_child_are_on_one_volume() {
        let d = dir("volume");
        std::fs::create_dir_all(d.join("inner")).unwrap();
        assert!(same_volume(&d, &d.join("inner")));
        assert!(volume_root(&d).is_some());
        assert!(d.starts_with(volume_root(&d).unwrap()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn only_voltgets_own_staging_folders_are_removed() {
        let d = dir("remove");
        let state = d.join("data");
        std::fs::create_dir_all(&state).unwrap();
        let ours = d.join("vol").join(VOLUME_DIR).join("staging").join("0123456789abcdef");
        let other_user = d.join("vol").join(VOLUME_DIR).join("staging").join("fedcba9876543210");
        let not_ours = d.join("vol").join("Downloads");
        for p in [&ours, &other_user, &not_ours] {
            std::fs::create_dir_all(p).unwrap();
            std::fs::write(p.join("1.part"), b"x").unwrap();
        }
        std::fs::write(state.join(STAGING_ROOTS_FILE), serde_json::to_vec(&vec![&ours, &not_ours]).unwrap()).unwrap();
        assert_eq!(remove_recorded_staging(&state), vec![ours.clone()]);
        assert!(!ours.exists());
        // Another owner's folder, and so its parents, stay; so does anything
        // the list names that is not a staging folder.
        assert!(other_user.join("1.part").exists());
        assert!(not_ours.join("1.part").exists());

        // a path of the system the test runs on: `\` separates folders on Windows only
        let on_volume = |rest: &[&str]| rest.iter().fold(PathBuf::from(if cfg!(windows) { r"D:\" } else { "/mnt/data" }), |p, part| p.join(part));
        assert!(is_owned_staging_dir(&on_volume(&[".VoltGet", "staging", "e4cfc0e4ce95e5e9"])));
        assert!(!is_owned_staging_dir(&on_volume(&[".VoltGet", "staging", "short"])));
        assert!(!is_owned_staging_dir(&on_volume(&["Downloads", "staging", "e4cfc0e4ce95e5e9"])));
        assert!(!is_owned_staging_dir(&on_volume(&[])));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_last_owner_takes_the_empty_folders_with_it() {
        let d = dir("parents");
        let state = d.join("data");
        std::fs::create_dir_all(&state).unwrap();
        let ours = d.join("vol").join(VOLUME_DIR).join("staging").join("0123456789abcdef");
        std::fs::create_dir_all(&ours).unwrap();
        std::fs::write(state.join(STAGING_ROOTS_FILE), serde_json::to_vec(&vec![&ours]).unwrap()).unwrap();
        remove_recorded_staging(&state);
        assert!(!d.join("vol").join(VOLUME_DIR).exists(), "the empty .VoltGet folder goes too");
        assert!(d.join("vol").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_restricted_hidden_folder_is_still_ours_to_use() {
        let d = dir("acl");
        let s = d.join("staging");
        std::fs::create_dir_all(&s).unwrap();
        restrict_to_owner(&s).unwrap();
        hide(&s).unwrap();
        std::fs::write(s.join("1.part"), b"ours").unwrap();
        assert_eq!(std::fs::read(s.join("1.part")).unwrap(), b"ours");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            let attrs = std::fs::metadata(&s).unwrap().file_attributes();
            assert_eq!(attrs & 0x6, 0x6, "hidden and system");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        let out = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(link).arg(target).output().unwrap();
        assert!(out.status.success(), "mklink /J: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[cfg(windows)]
    fn is_reparse_point(p: &Path) -> bool {
        use std::os::windows::fs::MetadataExt;
        std::fs::symlink_metadata(p).unwrap().file_attributes() & 0x400 != 0
    }

    /// A user that is not the one running the tests (it names no account).
    #[cfg(windows)]
    fn someone_else() -> win::Sid {
        win::Sid::parse("S-1-5-21-1111111111-2222222222-3333333333-1999").unwrap()
    }

    /// Every signed-in user may modify, as a folder made at a data drive's
    /// root inherits it.
    #[cfg(windows)]
    const OPEN_TO_USERS: &str = "D:(A;OICI;0x1301bf;;;AU)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
    #[cfg(windows)]
    const OPEN_TO_EVERYONE: &str = "D:P(A;OICI;FA;;;WD)";

    #[cfg(windows)]
    #[test]
    fn a_folder_of_ours_is_made_private_and_one_left_open_is_closed() {
        let d = dir("own");
        let me = win::Sid::current_user().unwrap().text().unwrap();
        // Made new: private from the start, and ours.
        let made = d.join("made");
        own_dir(&made, false).unwrap();
        let ours = win::describe(&made);
        assert!(ours.starts_with(&format!("owner {me} protected true")), "{ours}");
        assert!(ours.contains(&format!("0:0x1f01ff:{me}")), "full access for the user: {ours}");
        for broad in ["S-1-5-11", "S-1-1-0", "S-1-5-32-545"] {
            assert!(!ours.contains(&format!(":{broad}")), "no entry for {broad}: {ours}");
        }
        // Private already: good for the payloads too, and usable.
        own_dir(&made, true).unwrap();
        std::fs::write(made.join("1.part"), b"ours").unwrap();
        assert_eq!(std::fs::read(made.join("1.part")).unwrap(), b"ours");
        // What is made inside inherits it.
        std::fs::create_dir(made.join("7.media")).unwrap();
        assert!(!win::describe(&made.join("7.media")).contains(":S-1-5-11"));
        // The payload folder itself, made new.
        own_dir(&d.join("payloads"), true).unwrap();
        assert_eq!(win::describe(&d.join("payloads")), ours);

        // One that was there and is open to others: with what it inherited,
        // with every signed-in user allowed to modify (what an earlier
        // build's `.VoltGet` got from a data drive's root), with everyone.
        for (name, acl) in [("inherited", None), ("users", Some(OPEN_TO_USERS)), ("everyone", Some(OPEN_TO_EVERYONE))] {
            let p = d.join(name);
            std::fs::create_dir(&p).unwrap();
            if let Some(acl) = acl {
                win::set_dacl(&p, acl).unwrap();
            }
            let before = win::describe(&p);
            // As the folder the payloads lie in it is refused and left alone.
            assert_eq!(own_dir(&p, true).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied, "{name}");
            assert_eq!(win::describe(&p), before, "{name}");
            // Above the payloads it is closed, and is then as one made new.
            own_dir(&p, false).unwrap();
            assert_eq!(win::describe(&p), ours, "{name}");
            own_dir(&p, true).unwrap();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_a_file_or_another_users_folder_is_never_taken_for_ours() {
        use std::io::ErrorKind::PermissionDenied;
        let d = dir("notours");
        // A junction to a folder of ours: not followed. The folder it points
        // at keeps its ACL and stays empty, and the junction stays too.
        let target = d.join("target");
        std::fs::create_dir(&target).unwrap();
        win::set_dacl(&target, OPEN_TO_USERS).unwrap();
        let before = win::describe(&target);
        let link = d.join("link");
        junction(&link, &target);
        for private in [false, true] {
            let e = own_dir(&link, private).unwrap_err();
            assert_eq!(e.kind(), PermissionDenied, "{e}");
            assert!(e.to_string().contains("junction"), "{e}");
        }
        assert_eq!(win::describe(&target), before, "what the junction points at was not touched");
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        assert!(is_reparse_point(&link));
        // A junction to a private folder of ours is still a junction.
        own_dir(&target, false).unwrap();
        assert!(own_dir(&link, true).is_err());
        // One that points nowhere: nothing is made through it.
        let gone = d.join("gone");
        std::fs::create_dir(&gone).unwrap();
        let dangling = d.join("dangling");
        junction(&dangling, &gone);
        std::fs::remove_dir(&gone).unwrap();
        for private in [false, true] {
            assert!(own_dir(&dangling, private).is_err());
        }
        assert!(!gone.exists() && is_reparse_point(&dangling));
        // A file.
        let file = d.join("file");
        std::fs::write(&file, b"x").unwrap();
        for private in [false, true] {
            assert_eq!(own_dir(&file, private).unwrap_err().kind(), PermissionDenied);
        }
        assert_eq!(std::fs::read(&file).unwrap(), b"x");

        // Someone else's folder: the same folder, asked about as another
        // user. Open to everyone, so it could be written to, and its ACL
        // could be rewritten: it is refused all the same, and not changed.
        let theirs = d.join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        win::set_dacl(&theirs, OPEN_TO_EVERYONE).unwrap();
        let before = win::describe(&theirs);
        for private in [false, true] {
            let e = win::own_dir_as(&theirs, private, &someone_else()).unwrap_err();
            assert_eq!(e.kind(), PermissionDenied, "{e}");
            assert!(e.to_string().contains("another user's folder"), "{e}");
        }
        assert_eq!(win::describe(&theirs), before);
        // And one whose ACL names nobody but the right three: its owner
        // could rewrite that ACL tomorrow.
        let e = win::own_dir_as(&target, true, &someone_else()).unwrap_err();
        assert!(e.to_string().contains("another user's folder"), "{e}");

        // A folder that cannot be made: its parent is not there.
        assert!(own_dir(&d.join("no").join("parent"), true).is_err());
        assert!(!d.join("no").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A data drive's root as Windows formats it: every signed-in user may
    /// modify (so make, and rename, folders there); only the system has
    /// full control.
    #[cfg(windows)]
    const DRIVE_ROOT: &str = "D:P(A;;FA;;;BA)(A;OICIIO;GA;;;BA)(A;;FA;;;SY)(A;OICIIO;GA;;;SY)(A;;0x1301bf;;;AU)(A;OICIIO;SDGXGWGR;;;AU)(A;;0x1200a9;;;BU)(A;OICIIO;GXGR;;;BU)";

    /// Audit run 3, F15 (F2 item 2): a session prepares a recorded staging
    /// folder outside the data folder only as a new one is made. Gone: made
    /// again, each of the three folders private. A junction at any of the
    /// three names, or a last folder open to others: an error, and nothing
    /// is made, changed or removed there or behind it. (Before: a plain
    /// `create_dir_all`, which made the folders with the root's open ACL,
    /// went through a junction, and took any folder it found.)
    #[cfg(windows)]
    #[test]
    fn a_recorded_staging_folder_is_prepared_only_as_a_new_one_is_made() {
        let d = dir("prepare");
        const KEY: &str = "0123456789abcdef";
        let disk = |name: &str| {
            let p = d.join(name);
            std::fs::create_dir_all(&p).unwrap();
            win::set_dacl(&p, DRIVE_ROOT).unwrap();
            p
        };
        let staged = |disk: &Path| Staging::Staged {
            payload: disk.join(VOLUME_DIR).join("staging").join(KEY).join("7.part"),
            meta: d.join("meta").join("7"),
        };
        let me = win::Sid::current_user().unwrap().text().unwrap();

        // Gone (the user removed `.VoltGet`): made again, private.
        let gone = disk("gone");
        staged(&gone).prepare().unwrap();
        for p in [gone.join(VOLUME_DIR), gone.join(VOLUME_DIR).join("staging"), gone.join(VOLUME_DIR).join("staging").join(KEY)] {
            let found = win::describe(&p);
            assert!(found.starts_with(&format!("owner {me} protected true")) && !found.contains(":S-1-5-11"), "{}: {found}", p.display());
        }
        // Asked again: the same, and what is in it stays.
        std::fs::write(gone.join(VOLUME_DIR).join("staging").join(KEY).join("7.part"), b"kept").unwrap();
        staged(&gone).prepare().unwrap();
        assert_eq!(std::fs::read(gone.join(VOLUME_DIR).join("staging").join(KEY).join("7.part")).unwrap(), b"kept");

        // A junction at each level, to a folder of the user's.
        for level in 0..3 {
            let disk = disk(&format!("junction{level}"));
            let victim = d.join(format!("victim{level}"));
            std::fs::create_dir_all(&victim).unwrap();
            std::fs::write(victim.join("mine.txt"), b"mine").unwrap();
            let before = win::describe(&victim);
            let base = disk.join(VOLUME_DIR);
            let at = [base.clone(), base.join("staging"), base.join("staging").join(KEY)][level].clone();
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            junction(&at, &victim);
            assert!(staged(&disk).prepare().is_err(), "level {level}: a junction is refused");
            let inside: Vec<_> = std::fs::read_dir(&victim).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(inside, vec![std::ffi::OsString::from("mine.txt")], "level {level}: nothing was made behind the junction");
            assert_eq!(win::describe(&victim), before, "level {level}: what the junction points at keeps its ACL");
            assert!(is_reparse_point(&at), "level {level}: the junction stays");
        }

        // A last folder open to others (another user's folder can be no
        // better: the owner check comes first, see the stand-in tests).
        let open = disk("open");
        let key = open.join(VOLUME_DIR).join("staging").join(KEY);
        std::fs::create_dir_all(&key).unwrap();
        std::fs::write(key.join("7.part"), b"planted").unwrap();
        let before = stored(&key);
        assert!(staged(&open).prepare().is_err(), "an open last folder is refused");
        assert_eq!(stored(&key), before, "and left as it is");
        assert_eq!(std::fs::read(key.join("7.part")).unwrap(), b"planted");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A folder's owner and entries, as [`win::describe`] gives them, without
    /// its "protected" flag. That flag is not only the folder's own: once
    /// the folder above is closed (as `prepare` closes this user's open
    /// `.VoltGet` and `staging`), Windows reports a folder below whose
    /// inherited entries no longer match it as protected, though nothing
    /// was written to it (observed on this computer with
    /// `SetKernelObjectSecurity` on a parent and `GetSecurityInfo` on its
    /// child: control 0x8004 before, 0x9004 after).
    #[cfg(windows)]
    fn stored(p: &Path) -> String {
        let found = win::describe(p);
        let protected = found.find(" protected ").expect("describe's format");
        let acl = found.find(" acl ").expect("describe's format");
        format!("{}{}", &found[..protected], &found[acl..])
    }

    /// Audit run 3, F15: the owner's rule for a recorded last folder
    /// (`<key>`). This user's own and open: closed, accepted, and said so,
    /// where a new download refuses it. Another user's: refused and left as
    /// it is. This computer has one account, so "another user" is a
    /// stand-in SID that names no account, asking about a folder of the
    /// test's user: to the stand-in it is someone else's folder.
    #[cfg(windows)]
    #[test]
    fn a_recorded_last_folder_of_this_users_is_closed_and_another_users_is_refused() {
        const KEY: &str = "0123456789abcdef";
        let d = dir("recorded");
        let disk = d.join("disk");
        std::fs::create_dir_all(&disk).unwrap();
        win::set_dacl(&disk, DRIVE_ROOT).unwrap();
        let base = disk.join(VOLUME_DIR);
        let key = base.join("staging").join(KEY);
        std::fs::create_dir_all(&key).unwrap();
        std::fs::write(key.join("7.part"), b"ours").unwrap();
        assert!(own_dir(&key, true).is_err(), "open, as the drive root's ACL leaves it");
        assert!(own_volume_staging(&base, KEY).is_err(), "a new download refuses it");
        assert!(own_dir(&key, true).is_err(), "and changes nothing");
        assert_eq!(own_recorded_staging(&base, KEY).unwrap(), (key.clone(), true), "a recorded one is closed, and that is said");
        for p in [&base, &base.join("staging"), &key] {
            own_dir(p, true).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        }
        assert_eq!(own_recorded_staging(&base, KEY).unwrap(), (key.clone(), false), "private from then on");
        assert_eq!(own_volume_staging(&base, KEY).unwrap(), key);
        assert_eq!(std::fs::read(key.join("7.part")).unwrap(), b"ours", "the folder's files are the caller's to judge");

        // Another user's last folder, open to everyone: never adopted, and
        // not changed (the check `own_volume_staging_as` makes of `<key>`
        // when it adopts).
        let theirs = d.join("theirs");
        std::fs::create_dir(&theirs).unwrap();
        win::set_dacl(&theirs, OPEN_TO_EVERYONE).unwrap();
        let before = win::describe(&theirs);
        let e = win::own_dir_found_as(&theirs, false, &someone_else()).unwrap_err();
        assert!(e.to_string().contains("another user's folder"), "{e}");
        assert_eq!(win::describe(&theirs), before);
        // The whole recorded path, judged for the stand-in: refused, nothing changed.
        let levels = [base.clone(), base.join("staging"), key.clone()];
        let acls: Vec<String> = levels.iter().map(|p| win::describe(p)).collect();
        assert!(win::own_volume_staging_as(&base, KEY, &someone_else(), true).is_err());
        assert_eq!(levels.iter().map(|p| win::describe(p)).collect::<Vec<_>>(), acls);

        // Its volume away: said so, nothing made.
        let away = d.join("away").join(VOLUME_DIR);
        assert_eq!(own_recorded_staging(&away, KEY).unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert!(!d.join("away").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(windows)]
    #[test]
    fn what_we_make_stays_only_where_nobody_else_can_take_it_away() {
        let d = dir("replaces");
        // A new folder in the user's profile.
        assert!(only_owner_replaces(&d), "{}", win::describe(&d));
        let cases = [
            // A data drive's root as Windows formats it: every signed-in
            // user may modify, only the system has full control.
            ("D:P(A;;FA;;;BA)(A;OICIIO;GA;;;BA)(A;;FA;;;SY)(A;OICIIO;GA;;;SY)(A;;0x1301bf;;;AU)(A;OICIIO;SDGXGWGR;;;AU)(A;;0x1200a9;;;BU)(A;OICIIO;GXGR;;;BU)", true),
            // Full control for everyone only on what is made inside.
            ("D:P(A;OICI;FA;;;SY)(A;OICI;0x1301bf;;;AU)(A;OICIIO;FA;;;WD)", true),
            // A denying entry gives nobody anything.
            ("D:P(D;OICI;WD;;;WD)(A;OICI;0x1301bf;;;AU)(A;OICI;FA;;;SY)", true),
            // Full control for everyone: the root of a drive formatted elsewhere.
            ("D:P(A;OICI;FA;;;WD)", false),
            // Modify plus "delete subfolders and files".
            ("D:P(A;OICI;FA;;;SY)(A;OICI;0x1301ff;;;AU)", false),
            // Modify plus "change permissions", and plus "take ownership".
            ("D:P(A;OICI;FA;;;SY)(A;OICI;0x1701bf;;;AU)", false),
            ("D:P(A;OICI;FA;;;SY)(A;OICI;0x1b01bf;;;BU)", false),
            // No ACL at all.
            ("D:NO_ACCESS_CONTROL", false),
        ];
        for (i, (acl, ours)) in cases.iter().enumerate() {
            let p = d.join(format!("case{i}"));
            std::fs::create_dir(&p).unwrap();
            win::set_dacl(&p, acl).unwrap();
            assert_eq!(only_owner_replaces(&p), *ours, "{acl}: {}", win::describe(&p));
            // Another user's folder is never ours to rely on, whatever it allows.
            assert!(!win::only_owner_replaces_as(&p, &someone_else()), "{acl}");
            let _ = win::set_dacl(&p, OPEN_TO_EVERYONE);
        }
        assert!(!only_owner_replaces(&d.join("not-there")));
        std::fs::write(d.join("file"), b"x").unwrap();
        assert!(!only_owner_replaces(&d.join("file")), "a file is no folder");
        let _ = std::fs::remove_dir_all(&d);
    }
}
