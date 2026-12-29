// SPDX-License-Identifier: AGPL-3.0-only
//! The disk, as the folder rules and the free-space check need it.

use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_NO_MORE_FILES, ERROR_WRITE_PROTECT, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::*;

use super::reg::wide;
use crate::scope::{DriveKind, FolderProbe, Writable};

/// The real disk.
pub struct DiskProbe;

fn drive_root(path: &Path) -> Option<String> {
    let s = path.to_string_lossy();
    let b = s.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| format!("{}:\\", (b[0] as char).to_ascii_uppercase()))
}

impl FolderProbe for DiskProbe {
    fn drive_kind(&self, path: &Path) -> DriveKind {
        let Some(root) = drive_root(path) else { return DriveKind::Missing };
        let w = wide(&root);
        match unsafe { GetDriveTypeW(w.as_ptr()) } {
            3 => DriveKind::Fixed,
            4 => DriveKind::Remote,
            2 | 5 => DriveKind::Removable,
            0 | 1 => DriveKind::Missing,
            _ => DriveKind::Other,
        }
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    /// `None` when Windows refuses the listing, or an entry cannot be read:
    /// never "empty" for a folder nobody could look into (audit run 3, F4).
    fn entries(&self, path: &Path) -> Option<Vec<String>> {
        std::fs::read_dir(path).ok()?.map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned())).collect()
    }

    /// Create (and at once delete) a file in `dir`. The real question is
    /// whether *this* user can, which only Windows can answer.
    fn writable(&self, dir: &Path) -> Writable {
        let probe = dir.join(format!(".voltget-setup-probe-{}-{}", std::process::id(), nonce()));
        let w = wide(&probe.to_string_lossy());
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                FILE_GENERIC_WRITE,
                0,
                std::ptr::null(),
                CREATE_NEW,
                FILE_ATTRIBUTE_TEMPORARY | FILE_ATTRIBUTE_HIDDEN | FILE_FLAG_DELETE_ON_CLOSE,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return match unsafe { GetLastError() } {
                ERROR_WRITE_PROTECT => Writable::ReadOnly,
                ERROR_ACCESS_DENIED => Writable::Denied,
                _ => Writable::Denied,
            };
        }
        unsafe { CloseHandle(h) };
        Writable::Yes
    }
}

fn nonce() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

/// The nearest folder of `path` that exists.
pub fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut p = Some(path);
    while let Some(d) = p {
        if d.is_dir() {
            return Some(d.to_path_buf());
        }
        p = d.parent();
    }
    None
}

/// Bytes this user may still write on the volume holding `path`.
pub fn free_bytes(path: &Path) -> Option<u64> {
    let dir = existing_ancestor(path)?;
    let w = wide(&dir.to_string_lossy());
    let mut free = 0u64;
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(free)
}

/// Whether `path` itself is a reparse point (junction, symbolic link, mount
/// point, or any other redirection). Never follows it.
pub fn is_reparse_point(path: &Path) -> bool {
    let w = wide(&path.to_string_lossy());
    let a = unsafe { GetFileAttributesW(w.as_ptr()) };
    a != INVALID_FILE_ATTRIBUTES && a & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// The path Windows really opens for an existing `path`, in long DOS form.
pub fn final_path(path: &Path) -> Option<PathBuf> {
    let w = wide(&path.to_string_lossy());
    let h = unsafe { CreateFileW(w.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, std::ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut buf = vec![0u16; 32768];
    let n = unsafe { GetFinalPathNameByHandleW(h, buf.as_mut_ptr(), buf.len() as u32, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS) };
    unsafe { CloseHandle(h) };
    if n == 0 || n as usize >= buf.len() {
        return None;
    }
    let s = String::from_utf16_lossy(&buf[..n as usize]);
    Some(PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s)))
}

/// The destination is exactly what it says: the existing part of `dir`
/// resolves to itself (no junction, symbolic link, SUBST drive or 8.3 short
/// name on the way), and nothing of it is a reparse point. A privileged write
/// can then only land where the folder rules allowed.
pub fn check_canonical(dir: &Path) -> Result<(), String> {
    let existing = existing_ancestor(dir).ok_or_else(|| format!("{} is on a drive that is not there", dir.display()))?;
    let mut p = Some(existing.as_path());
    while let Some(d) = p {
        if d.parent().is_some() && is_reparse_point(d) {
            return Err(format!("{} is a link to another location", d.display()));
        }
        p = d.parent();
    }
    let real = final_path(&existing).ok_or_else(|| format!("cannot resolve {}", existing.display()))?;
    if !crate::scope::same_path(&real, &existing) {
        return Err(format!("{} resolves to {}", existing.display(), real.display()));
    }
    Ok(())
}

/// Create the folder `path` (its parent exists) with the security descriptor
/// `sddl` from its first moment: there is no instant at which it carries the
/// permissions of the folder above it. Fails if something is there already.
pub fn create_dir_locked(path: &Path, sddl: &str) -> std::io::Result<()> {
    let w = wide(&path.to_string_lossy());
    let ok = super::acl::with_descriptor(sddl, |sd| {
        let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
        unsafe { CreateDirectoryW(w.as_ptr(), &sa) != 0 }
    })
    .map_err(std::io::Error::other)?;
    if ok {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Create the new file `path`, for writing, with the security descriptor
/// `sddl` from its first moment. Fails if something is there already.
pub fn create_new_locked(path: &Path, sddl: &str) -> std::io::Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    let w = wide(&path.to_string_lossy());
    let h = super::acl::with_descriptor(sddl, |sd| {
        let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
        unsafe { CreateFileW(w.as_ptr(), GENERIC_WRITE, 0, &sa, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut()) }
    })
    .map_err(std::io::Error::other)?;
    if h == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a valid handle this function just opened and gives away.
    Ok(unsafe { std::fs::File::from_raw_handle(h as _) })
}

/// A handle, closed when dropped.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Open `path` itself: a link is opened as the link, never followed.
fn open_no_follow(path: &Path, access: u32, share: u32) -> std::io::Result<Handle> {
    let w = wide(&path.to_string_lossy());
    let h = unsafe { CreateFileW(w.as_ptr(), access, share, std::ptr::null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, std::ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(Handle(h))
    }
}

fn handle_attributes(h: &Handle) -> Option<u32> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    (unsafe { GetFileInformationByHandle(h.0, &mut info) } != 0).then_some(info.dwFileAttributes)
}

/// The names and attributes of what the open folder `h` holds.
fn list_handle(h: &Handle) -> std::io::Result<Vec<(String, u32)>> {
    // 64 KiB, aligned for FILE_FULL_DIR_INFO.
    let mut buf = vec![0u64; 8192];
    let mut out = Vec::new();
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        let ok = unsafe { GetFileInformationByHandleEx(h.0, class, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32) };
        if ok == 0 {
            let e = std::io::Error::last_os_error();
            return if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) { Ok(out) } else { Err(e) };
        }
        class = FileFullDirectoryInfo;
        let base = buf.as_ptr().cast::<u8>();
        let mut at = 0usize;
        loop {
            // SAFETY: Windows filled the buffer with a chain of 8-aligned
            // FILE_FULL_DIR_INFO records; each name is FileNameLength bytes.
            let (next, attrs, name) = unsafe {
                let rec = base.add(at).cast::<FILE_FULL_DIR_INFO>();
                let len = (*rec).FileNameLength as usize / 2;
                let name = std::slice::from_raw_parts(std::ptr::addr_of!((*rec).FileName).cast::<u16>(), len);
                ((*rec).NextEntryOffset as usize, (*rec).FileAttributes, String::from_utf16_lossy(name))
            };
            if name != "." && name != ".." {
                out.push((name, attrs));
            }
            if next == 0 {
                break;
            }
            at += next;
        }
    }
}

/// One thing found inside a folder by [`contents`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its path below the folder walked.
    pub rel: PathBuf,
    pub is_dir: bool,
    /// A junction, symbolic link or other reparse point: reported, never
    /// opened through.
    pub link: bool,
    /// Its owner and DACL as SDDL, read through its own handle; `None` for a
    /// link, or when Windows would not say.
    pub sddl: Option<String>,
}

/// A folder's own owner and DACL, and what is in it.
#[derive(Debug, Clone)]
pub struct Contents {
    pub sddl: Option<String>,
    pub entries: Vec<Entry>,
}

/// What `dir` holds, read through handles that never follow a link: a link
/// inside is reported, never entered, and a link at `dir` itself is an
/// error. Each folder stays open, without delete sharing, while what it holds
/// is read, so it cannot be renamed or swapped for a link meanwhile. `deep`:
/// into subfolders too, except those `skip` names (paths below `dir`).
/// A folder that cannot be opened or listed is an error, never "empty".
pub fn contents(dir: &Path, deep: bool, skip: &dyn Fn(&Path) -> bool) -> Result<Contents, String> {
    let h = open_no_follow(dir, DIR_ACCESS, FILE_SHARE_READ | FILE_SHARE_WRITE).map_err(|e| format!("{} cannot be opened: {e}", dir.display()))?;
    let attrs = handle_attributes(&h).ok_or_else(|| format!("{} cannot be read", dir.display()))?;
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(format!("{} is a link to another location", dir.display()));
    }
    if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(format!("{} is not a folder", dir.display()));
    }
    let sddl = super::acl::handle_owner_and_dacl(h.0);
    let mut entries = Vec::new();
    walk(dir, Path::new(""), &h, deep, skip, &mut entries)?;
    Ok(Contents { sddl, entries })
}

const DIR_ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;

fn walk(base: &Path, rel: &Path, h: &Handle, deep: bool, skip: &dyn Fn(&Path) -> bool, out: &mut Vec<Entry>) -> Result<(), String> {
    let names = list_handle(h).map_err(|e| format!("{} cannot be listed: {e}", base.join(rel).display()))?;
    for (name, listed) in names {
        let r = rel.join(&name);
        let path = base.join(&r);
        if listed & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            out.push(Entry { rel: r, is_dir: listed & FILE_ATTRIBUTE_DIRECTORY != 0, link: true, sddl: None });
            continue;
        }
        let descend = deep && listed & FILE_ATTRIBUTE_DIRECTORY != 0 && !skip(&r);
        let (access, share) = if descend { (DIR_ACCESS, FILE_SHARE_READ | FILE_SHARE_WRITE) } else { (FILE_READ_ATTRIBUTES | READ_CONTROL, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE) };
        match open_no_follow(&path, access, share) {
            Ok(ch) => {
                // Read again through the handle: it may have become a link
                // since it was listed.
                let attrs = handle_attributes(&ch).unwrap_or(FILE_ATTRIBUTE_REPARSE_POINT);
                if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    out.push(Entry { rel: r, is_dir: attrs & FILE_ATTRIBUTE_DIRECTORY != 0, link: true, sddl: None });
                    continue;
                }
                let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
                out.push(Entry { rel: r.clone(), is_dir, link: false, sddl: super::acl::handle_owner_and_dacl(ch.0) });
                if descend && is_dir {
                    walk(base, &r, &ch, deep, skip, out)?;
                }
            }
            Err(e) if descend => return Err(format!("{} cannot be opened: {e}", path.display())),
            // Listed but not opened (denied to us, or gone): there, and no
            // one vouches for it.
            Err(_) => out.push(Entry { rel: r, is_dir: listed & FILE_ATTRIBUTE_DIRECTORY != 0, link: false, sddl: None }),
        }
    }
    Ok(())
}

/// No reparse point anywhere inside `dir` (walked without following any).
pub fn check_no_reparse_inside(dir: &Path) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Ok(()) };
    for e in entries.flatten() {
        let p = e.path();
        if is_reparse_point(&p) {
            return Err(format!("{} is a link to another location", p.display()));
        }
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            check_no_reparse_inside(&p)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn junction(link: &Path, target: &Path) {
        let ok = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(ok, "mklink /J needs no privilege");
    }

    #[test]
    fn a_junction_on_the_way_or_inside_is_found() {
        let d = crate::payload::tests::scratch("reparse");
        let real = d.join("real");
        std::fs::create_dir_all(&real).unwrap();
        junction(&d.join("link"), &real);
        // Installing into link\VoltGet would write into real\VoltGet.
        let err = check_canonical(&d.join(r"link\VoltGet")).unwrap_err();
        assert!(err.contains("link to another location"), "{err}");
        check_canonical(&real.join("VoltGet")).unwrap();
        // A junction planted inside an install folder.
        let inst = d.join("inst");
        std::fs::create_dir_all(inst.join("extension")).unwrap();
        check_no_reparse_inside(&inst).unwrap();
        junction(&inst.join(r"extension\icons"), &real);
        assert!(check_no_reparse_inside(&inst).is_err());
        assert!(is_reparse_point(&d.join("link")) && !is_reparse_point(&real));
        // Removing a junction removes the link, never the target's content.
        std::fs::write(real.join("keep.txt"), b"x").unwrap();
        std::fs::remove_dir(d.join("link")).unwrap();
        std::fs::remove_dir(inst.join(r"extension\icons")).unwrap();
        assert!(real.join("keep.txt").is_file());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The test user's SID: what an unelevated test can make an owner.
    fn me(d: &Path) -> String {
        let probe = d.join("owner-probe");
        std::fs::write(&probe, b"").unwrap();
        let sddl = crate::sys::acl::owner_and_dacl(&probe).unwrap();
        std::fs::remove_file(&probe).unwrap();
        sddl[2..sddl.find("D:").unwrap()].to_string()
    }

    #[test]
    fn a_folder_or_file_made_locked_carries_its_descriptor_from_its_first_moment() {
        let d = crate::payload::tests::scratch("f4-made-locked");
        let lock = crate::sys::acl::Lock::standing_in(&me(&d));
        let dir = d.join("VoltGet");
        create_dir_locked(&dir, &lock.sddl).unwrap();
        let sddl = crate::sys::acl::owner_and_dacl(&dir).unwrap();
        assert!(sddl.contains("D:P") && !sddl.contains("ID;"), "nothing inherited: {sddl}");
        assert!(lock.trusted_sddl(&sddl), "{sddl}");
        assert_eq!(create_dir_locked(&dir, &lock.sddl).map_err(|e| e.raw_os_error()), Err(Some(183)), "never an existing folder");
        let mut f = create_new_locked(&dir.join("a.exe"), &lock.file_sddl()).unwrap();
        std::io::Write::write_all(&mut f, b"MZ").unwrap();
        drop(f);
        let fsddl = crate::sys::acl::owner_and_dacl(&dir.join("a.exe")).unwrap();
        assert!(fsddl.contains("D:P") && !fsddl.contains("ID;") && !fsddl.contains("OICI"), "{fsddl}");
        assert!(lock.trusted_sddl(&fsddl), "{fsddl}");
        assert_eq!(std::fs::read(dir.join("a.exe")).unwrap(), b"MZ");
        assert!(create_new_locked(&dir.join("a.exe"), &lock.file_sddl()).is_err(), "never an existing file");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn contents_are_read_without_following_any_link_and_fail_closed() {
        let d = crate::payload::tests::scratch("f4-contents");
        let inst = d.join("inst");
        let elsewhere = d.join("elsewhere");
        std::fs::create_dir_all(inst.join(r"extension\icons")).unwrap();
        std::fs::create_dir_all(inst.join(r".voltget-setup\new")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("hidden.dll"), b"x").unwrap();
        std::fs::write(inst.join("VoltGet.exe"), b"MZ").unwrap();
        std::fs::write(inst.join(r"extension\icons\48.png"), b"png").unwrap();
        std::fs::write(inst.join(r".voltget-setup\new\0.tmp"), b"t").unwrap();
        junction(&inst.join(r"extension\link"), &elsewhere);
        let skip = |r: &Path| crate::scope::same_path(r, Path::new(".voltget-setup"));
        let c = contents(&inst, true, &skip).unwrap();
        let mut rels: Vec<(String, bool, bool)> = c.entries.iter().map(|e| (e.rel.display().to_string(), e.is_dir, e.link)).collect();
        rels.sort();
        assert_eq!(
            rels,
            [
                (".voltget-setup".to_string(), true, false),
                ("VoltGet.exe".into(), false, false),
                ("extension".into(), true, false),
                (r"extension\icons".into(), true, false),
                (r"extension\icons\48.png".into(), false, false),
                (r"extension\link".into(), true, true),
            ],
            "the link is reported, not entered; the skipped folder is listed, not walked"
        );
        assert!(c.sddl.as_deref().is_some_and(|s| s.starts_with("O:")), "{:?}", c.sddl);
        assert!(c.entries.iter().all(|e| e.link || e.sddl.as_deref().is_some_and(|s| s.starts_with("O:"))));
        // Only the top: subfolders are not entered.
        let top = contents(&inst, false, &|_| false).unwrap();
        assert_eq!(top.entries.len(), 3);
        // The folder itself a link: refused, not followed.
        junction(&d.join("inst-link"), &inst);
        assert!(contents(&d.join("inst-link"), false, &|_| false).unwrap_err().contains("link"));
        // A folder that cannot be listed, or one below it: an error, never empty.
        let sub = inst.join("extension");
        crate::sys::acl::set_dacl(&sub, "D:P(D;;CC;;;WD)(A;OICI;FA;;;WD)").unwrap();
        let deep = contents(&inst, true, &skip);
        let shallow = contents(&inst, false, &|_| false).map(|c| c.entries.len());
        let direct = contents(&sub, false, &|_| false).map(|c| c.entries.len());
        crate::sys::acl::set_dacl(&sub, "D:(A;OICI;FA;;;WD)").unwrap();
        assert!(deep.is_err(), "{:?}", deep.map(|c| c.entries));
        assert_eq!(shallow, Ok(3), "listing the top needs nothing from a subfolder");
        assert!(direct.is_err(), "{direct:?}");
        std::fs::remove_dir(d.join("inst-link")).unwrap();
        std::fs::remove_dir(inst.join(r"extension\link")).unwrap();
        assert!(elsewhere.join("hidden.dll").is_file());
        std::fs::remove_dir_all(&d).unwrap();
    }

    // Audit run 3, F4 variant (c) on the real disk: a folder whose DACL
    // denies listing. Its maker keeps the right to change the DACL back, as
    // the finding's standard user would keep theirs.
    #[test]
    fn a_real_folder_windows_will_not_list_is_refused_not_taken_as_empty() {
        let d = crate::payload::tests::scratch("f4-unlistable");
        let dir = d.join(r"Apps\VGTest1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("dwmapi.dll"), b"not VoltGet's").unwrap();
        crate::sys::acl::set_dacl(&dir, "D:P(D;;CC;;;WD)(A;OICI;FA;;;WD)").unwrap();
        let listed = std::fs::read_dir(&dir).is_ok();
        let places = crate::scope::Places::under(&d);
        let machine = crate::scope::check(crate::scope::Scope::Machine, &dir.to_string_lossy(), &places, &DiskProbe, 200);
        let user = crate::scope::check(crate::scope::Scope::User, &dir.to_string_lossy(), &places, &DiskProbe, 200);
        crate::sys::acl::set_dacl(&dir, "D:(A;OICI;FA;;;WD)").unwrap();
        std::fs::remove_dir_all(&d).unwrap();
        assert!(!listed, "precondition: Windows refuses to list the folder (a token with the backup privilege enabled would not be refused)");
        assert_eq!(machine, Err(crate::scope::FolderProblem::NotEmpty), "all users");
        assert_eq!(user, Err(crate::scope::FolderProblem::NotEmpty), "just me");
    }

    #[test]
    fn the_system_drive_is_fixed_and_temp_is_writable() {
        let probe = DiskProbe;
        let temp = std::env::temp_dir();
        assert_eq!(probe.drive_kind(&temp), DriveKind::Fixed);
        assert_eq!(probe.writable(&temp), Writable::Yes);
        assert!(probe.entries(&temp).unwrap().iter().all(|n| !n.starts_with(".voltget-setup-probe-")), "the probe file is gone");
        assert!(free_bytes(&temp.join(r"does\not\exist")).unwrap() > 0);
        assert_eq!(probe.drive_kind(Path::new(r"\\server\share")), DriveKind::Missing);
    }
}
