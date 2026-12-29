// SPDX-License-Identifier: AGPL-3.0-only
//! Which file a path names, beyond its name, size and time.
//!
//! Size and modification time say whether a file *looks* the same, and both
//! can be set: a file replaced by another of the same size, with its time put
//! back, passes a check made of them. NTFS knows more. Every file has an id
//! that stays with it for its life and is never given to a file that replaces
//! it, and a change time that moves on every change to the file or its
//! metadata, a time set by `SetFileTime` included. So a check that includes
//! them catches a replaced file, and an edit, even when size and time were
//! restored.
//!
//! It raises the bar; it is not a proof. A process running as the user can
//! write the change time back through the file-information API, and only
//! reading every byte again proves the content. What is checked with this is
//! a time-of-check guard, not a signature.

use std::io;
use std::path::Path;

/// What NTFS says about a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    /// The volume's serial number.
    pub volume: u64,
    /// The file's 128-bit id on that volume.
    pub id: u128,
    /// When the file or its metadata last changed, in 100 ns ticks.
    pub changed: i64,
    pub created: i64,
}

/// The id of the file at `path`, without following a link or junction.
/// Fails on a file system that has no stable ids to give (FAT32, exFAT).
#[cfg(windows)]
pub fn of(path: &Path) -> io::Result<FileId> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    // Attributes only, sharing everything: this must never stand in the way
    // of the user, the scanner or a download.
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let handle = file.as_raw_handle();
    // SAFETY: plain-old-data structures, zeroed and then filled by the call.
    let mut id: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: a live handle, and each buffer is the size the class needs.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle as _,
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        ) != 0
            && GetFileInformationByHandleEx(
                handle as _,
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            ) != 0
    };
    if !ok {
        return Err(io::Error::last_os_error());
    }
    let file_id = u128::from_le_bytes(id.FileId.Identifier);
    if file_id == 0 {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "this file system gives no file ids"));
    }
    Ok(FileId { volume: id.VolumeSerialNumber, id: file_id, changed: basic.ChangeTime, created: basic.CreationTime })
}

/// Linux: the device the file is on and its inode there, which stay with a
/// file for its life, and its change time (`ctime`), which the kernel moves
/// on every change to the file or its metadata and no program can set. An
/// inode number is given again once its file is gone, so the change time
/// (and the birth time, where the file system keeps one) is what tells a
/// replacement from the file it replaced. Times are in 100 ns ticks since
/// 1970 here; they are only ever compared with each other.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn of(path: &Path) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path)?;
    let ticks = |secs: i64, nanos: i64| secs.saturating_mul(10_000_000).saturating_add(nanos / 100);
    let created = m.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| ticks(d.as_secs() as i64, i64::from(d.subsec_nanos())));
    Ok(FileId { volume: m.dev(), id: u128::from(m.ino()), changed: ticks(m.ctime(), m.ctime_nsec()), created })
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn of(_path: &Path) -> io::Result<FileId> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "file ids are read on Windows and Linux only"))
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod linux_tests {
    use super::*;

    #[test]
    fn a_file_keeps_its_id_and_a_change_or_a_replacement_shows() {
        let dir = std::env::temp_dir().join(format!("voltget-file-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.bin");
        std::fs::write(&a, b"first").unwrap();
        let first = of(&a).unwrap();
        assert_eq!(of(&a).unwrap(), first, "asked twice, one answer");
        assert_ne!(first.volume, 0);
        // a second name of the same file is the same file (no app on Android may make one)
        #[cfg(not(target_os = "android"))]
        {
            let link = dir.join("a-link.bin");
            std::fs::hard_link(&a, &link).unwrap();
            let linked = of(&link).unwrap();
            assert_eq!((linked.volume, linked.id), (first.volume, first.id));
        }
        // another file is another file, on the same volume
        let b = dir.join("b.bin");
        std::fs::write(&b, b"first").unwrap();
        let other = of(&b).unwrap();
        assert_eq!(other.volume, first.volume);
        assert_ne!(other.id, first.id);
        // a rename keeps the id; a change moves the change time
        let renamed = dir.join("renamed.bin");
        std::fs::rename(&a, &renamed).unwrap();
        assert_eq!(of(&renamed).unwrap().id, first.id);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&renamed, b"second").unwrap();
        assert_ne!(of(&renamed).unwrap().changed, first.changed);
        // a link is not followed: it is a file of its own
        let sym = dir.join("sym");
        std::os::unix::fs::symlink(&renamed, &sym).unwrap();
        assert_ne!(of(&sym).unwrap().id, first.id);
        assert!(of(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Which file, and nothing else: its volume and its id there. Unlike
/// [`FileId`] it does not change while the file is written, so it can say
/// that the file at a path is still the one a handle was opened on: the
/// file a download wrote and verified is the one that takes the name
/// (audit run 3, F15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub volume: u64,
    pub id: u128,
}

impl Identity {
    /// The file an open handle is on. `None` where the file system gives no
    /// ids (FAT32, exFAT, some shares), and anywhere but Windows.
    #[cfg(windows)]
    pub fn of_open<F: std::os::windows::io::AsRawHandle>(file: &F) -> Option<Identity> {
        use windows_sys::Win32::Storage::FileSystem::{FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO};
        // SAFETY: a plain-old-data structure, zeroed and then filled by the
        // call; a live handle; the buffer is the size the class needs.
        let mut id: FILE_ID_INFO = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            GetFileInformationByHandleEx(file.as_raw_handle() as _, FileIdInfo, (&mut id as *mut FILE_ID_INFO).cast(), std::mem::size_of::<FILE_ID_INFO>() as u32)
        } != 0;
        let file_id = u128::from_le_bytes(id.FileId.Identifier);
        (ok && file_id != 0).then_some(Identity { volume: id.VolumeSerialNumber, id: file_id })
    }

    /// The same on Linux, from the open file itself: device and inode.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn of_open<F: std::os::fd::AsRawFd>(file: &F) -> Option<Identity> {
        // SAFETY: a plain-old-data structure filled by the call; a live descriptor.
        let mut st: libc::stat64 = unsafe { std::mem::zeroed() };
        let ok = unsafe { libc::fstat64(file.as_raw_fd(), &mut st) } == 0;
        (ok && st.st_ino != 0).then_some(Identity { volume: st.st_dev, id: u128::from(st.st_ino) })
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    pub fn of_open<F>(_file: &F) -> Option<Identity> {
        None
    }

    /// What is at `path` itself, a link or junction never followed. `None`
    /// when nothing is there, or the file system gives no ids.
    pub fn of_path(path: &Path) -> Option<Identity> {
        of(path).ok().map(|f| Identity { volume: f.volume, id: f.id })
    }

    /// Whether what is at `path` now is this file. An error when it could not
    /// be looked at: that says nothing about which file is there, and must
    /// never be taken for another file (102). Another program can be in the
    /// way for a moment (a scanner, a backup, a name taken away and put
    /// back), so a look that fails is repeated for about a second first; a
    /// look that succeeds is the answer, at once, either way. Blocks while it
    /// waits: not for an async thread.
    pub fn at(&self, path: &Path) -> io::Result<bool> {
        const FIRST_WAIT: std::time::Duration = std::time::Duration::from_millis(10);
        const REPEATS: u32 = 7;
        let mut tries = 0;
        loop {
            match of(path) {
                Ok(f) => return Ok(Identity { volume: f.volume, id: f.id } == *self),
                // No ids here: waiting changes nothing.
                Err(e) if e.kind() == io::ErrorKind::Unsupported => return Err(e),
                Err(e) if tries == REPEATS => {
                    tracing::warn!(path = %path.display(), error = %e, code = e.raw_os_error(), "the file could not be looked at");
                    return Err(e);
                }
                Err(_) => {
                    std::thread::sleep(FIRST_WAIT * (1 << tries));
                    tries += 1;
                }
            }
        }
    }
}

/// Whether a file on `path`'s volume can be held to its [`Identity`]: a
/// disk of this computer (fixed, removable, RAM disk). Not a network share:
/// what a server calls a file id need not stay with the file from one open
/// to the next, and a download that failed for that would be a worse fault
/// than the one the identity guards against. A share has its own accounts
/// and permissions, and no staging folder of VoltGet's at its root unless
/// it proves private. `false` on other systems.
#[cfg(windows)]
pub fn binds(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_RAMDISK: u32 = 6;
    let Some(root) = crate::storage::volume_root(path) else { return false };
    let wide: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: a NUL-terminated string that outlives the call.
    matches!(unsafe { GetDriveTypeW(wide.as_ptr()) }, DRIVE_REMOVABLE | DRIVE_FIXED | DRIVE_RAMDISK)
}

/// Linux: a file system of this computer whose inode numbers stay with the
/// file for its life. Named one by one: FAT and exFAT make numbers up and can
/// change them when the kernel forgets the file, and FUSE, NFS and SMB pass on
/// what their server says.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn binds(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    const KEEPS_INODES: [i64; 8] = [
        0xEF53,      // ext2, ext3, ext4
        0x5846_5342, // xfs
        0x9123_683E, // btrfs
        0xF2F5_2010, // f2fs
        0x0102_1994, // tmpfs
        0x2FC1_2FC1, // zfs
        0x794C_7630, // overlayfs
        0xCA45_1A4E, // bcachefs
    ];
    let kind = |p: &Path| {
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
        // SAFETY: a plain-old-data structure filled by the call; a
        // NUL-terminated string that outlives it.
        let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
        (unsafe { libc::statfs(c.as_ptr(), &mut fs) } == 0).then_some(fs.f_type as i64 & 0xFFFF_FFFF)
    };
    // The folder, which is there before the file is (and is never the link a
    // planted name would be).
    path.parent().and_then(kind).is_some_and(|k| KEEPS_INODES.contains(&k))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn binds(_path: &Path) -> bool {
    false
}

/// Whether the id of the file at `path` stays with it for its life, across
/// restarts, and is never another file's: enough, on its own, to say later
/// that this is the same file. A disk of this computer with NTFS or ReFS,
/// whose ids carry a sequence number. Not FAT or exFAT, which make ids up
/// from where the entry stands, and not a share.
#[cfg(windows)]
pub fn lasting(path: &Path, _id: &FileId) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    if !binds(path) {
        return false;
    }
    let Some(root) = crate::storage::volume_root(path) else { return false };
    let mut wide: Vec<u16> = root.as_os_str().encode_wide().collect();
    // The call wants the root with its separator.
    if wide.last() != Some(&(b'\\' as u16)) {
        wide.push(b'\\' as u16);
    }
    wide.push(0);
    let mut name = [0u16; 32];
    // SAFETY: a NUL-terminated string that outlives the call; the name buffer
    // is writable for its length, and everything not asked for is null.
    let ok = unsafe {
        GetVolumeInformationW(wide.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), name.as_mut_ptr(), name.len() as u32)
    } != 0;
    let name = String::from_utf16_lossy(&name[..name.iter().position(|c| *c == 0).unwrap_or(name.len())]);
    ok && (name.eq_ignore_ascii_case("NTFS") || name.eq_ignore_ascii_case("ReFS"))
}

/// Linux: a file system of this computer that keeps a file's birth time. An
/// inode number is given again once its file is gone, and the birth time is
/// what tells the two apart; it is no program's to set. Android gives no
/// birth time, and its shared storage is FUSE: never there.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn lasting(path: &Path, id: &FileId) -> bool {
    id.created != 0 && binds(path)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn lasting(_path: &Path, _id: &FileId) -> bool {
    false
}

/// Whether `path` itself is a symbolic link or a junction: a name that
/// leads to another file or folder. `false` when nothing is there.
pub fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_file_keeps_its_id_and_a_replacement_does_not_get_it() {
        let dir = std::env::temp_dir().join(format!("voltget-fileid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.bin");
        std::fs::write(&path, b"one").unwrap();
        let first = of(&path).unwrap();
        assert_eq!(of(&path).unwrap(), first, "reading it changes nothing");

        // Same size, same modification time, another file.
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let other = dir.join("b.bin");
        std::fs::write(&other, b"two").unwrap();
        std::fs::rename(&other, &path).unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(modified).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 3);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), modified, "the disguise is complete");
        let now = of(&path).unwrap();
        assert_ne!(now.id, first.id, "a replaced file is told apart");

        // Edited in place, time put back: the change time moved.
        let before = of(&path).unwrap();
        // Past the system clock's tick (up to ~16 ms), as any real edit is.
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&path, b"TWO").unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(modified).unwrap();
        let after = of(&path).unwrap();
        assert_eq!(after.id, before.id);
        assert_ne!(after.changed, before.changed, "an edit is told apart");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 102: the file, another file, and "could not be looked at" are three
    /// answers. The last was given as the second.
    #[test]
    fn a_file_that_cannot_be_looked_at_is_not_another_file() {
        let dir = std::env::temp_dir().join(format!("voltget-fileid-at-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, aside) = (dir.join("a.bin"), dir.join("aside.bin"));
        std::fs::write(&path, b"one").unwrap();
        std::fs::write(&aside, b"two").unwrap();
        let mine = Identity::of_path(&path).unwrap();
        assert!(mine.at(&path).unwrap());
        assert!(!mine.at(&aside).unwrap(), "another file is told apart, at once");
        assert_eq!(mine.at(&dir.join("missing")).unwrap_err().kind(), io::ErrorKind::NotFound);

        // Away for a moment, and back: waited for.
        std::fs::remove_file(&aside).unwrap();
        std::fs::rename(&path, &aside).unwrap();
        let back = std::thread::spawn({
            let (path, aside) = (path.clone(), aside.clone());
            move || {
                std::thread::sleep(std::time::Duration::from_millis(150));
                std::fs::rename(&aside, &path).unwrap();
            }
        });
        assert!(mine.at(&path).unwrap(), "the file that came back is the file");
        back.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
