// SPDX-License-Identifier: AGPL-3.0-only
//! Program Files' protection for an all-users folder elsewhere.
//!
//! Program Files lets standard users read and run, never write. A machine-wide
//! VoltGet in `D:\Apps\VoltGet` would otherwise inherit `D:\`'s permissions,
//! which on a secondary drive let any user modify files: anyone could then
//! replace a binary every user runs. The folder gets an explicit, protected
//! DACL instead: SYSTEM and Administrators full control, Users and app
//! containers read and execute.

use std::path::Path;

use windows_sys::Win32::Foundation::{LocalFree, ERROR_SUCCESS};
use windows_sys::Win32::Security::Authorization::*;
use windows_sys::Win32::Security::{
    GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
};

use super::reg::wide;

/// SYSTEM, Administrators: full; Users, ALL APPLICATION PACKAGES: read and
/// execute; inherited by everything below; the parent's entries blocked.
pub const MACHINE_DIR_SDDL: &str = "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)(A;OICI;0x1200a9;;;AC)";

/// The same, owned by Administrators (SEC-02). Whoever owns a folder may
/// always change its DACL: a standard user who made the folder first would
/// otherwise keep that power over files every user and administrator runs.
/// An elevated administrator may make Administrators the owner without any
/// privilege.
pub const MACHINE_DIR_OWNED_SDDL: &str = "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)(A;OICI;0x1200a9;;;AC)";

/// Who a machine install's folder belongs to, and who is trusted with what
/// is in it. There is one outside tests: [`Lock::machine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lock {
    /// The owner and protected DACL of the folder.
    pub sddl: String,
    /// A principal trusted as SYSTEM and Administrators are. Never set
    /// outside the engine's own tests, where an unelevated user stands in
    /// for Administrators (it cannot make Administrators an owner).
    also: Option<String>,
    /// Whether the folders above the install folder are checked (SEC-02).
    pub ancestors: bool,
}

impl Lock {
    /// Administrators own it; SYSTEM and Administrators write; users read
    /// and run.
    pub fn machine() -> Lock {
        Lock { sddl: MACHINE_DIR_OWNED_SDDL.into(), also: None, ancestors: true }
    }

    /// The same shape with `sid` (the test's own user) in Administrators'
    /// place, and no check of the scratch folders above.
    #[cfg(test)]
    pub(crate) fn standing_in(sid: &str) -> Lock {
        Lock { sddl: format!("O:{sid}{MACHINE_DIR_SDDL}(A;OICI;FA;;;{sid})"), also: Some(sid.to_string()), ancestors: false }
    }

    /// The same descriptor for a file, which inherits nothing to pass on.
    pub fn file_sddl(&self) -> String {
        self.sddl.replace(";OICI;", ";;")
    }

    /// [`admin_only_sddl`], for this lock's principals.
    pub fn trusted_sddl(&self, sddl: &str) -> bool {
        trusted_sddl(sddl, self.also.as_deref(), false)
    }

    /// [`admin_only`], for this lock's principals.
    pub fn trusted(&self, path: &Path) -> bool {
        owner_and_dacl(path).map(|s| self.trusted_sddl(&s)).unwrap_or(false)
    }

    /// Whether a file or folder found inside an install folder is this
    /// lock's principals' own: owned by them, and no one else may change
    /// it. Inherit-only entries are left out (they grant nothing on the
    /// object itself; what they pass on is checked on each object below):
    /// Program Files' CREATOR OWNER entry is one, on every folder made in it.
    pub fn trusted_entry_sddl(&self, sddl: &str) -> bool {
        trusted_sddl(sddl, self.also.as_deref(), true)
    }
}

/// Run `f` with the security descriptor `sddl` describes, as Windows takes
/// it in a SECURITY_ATTRIBUTES.
pub(crate) fn with_descriptor<T>(sddl: &str, f: impl FnOnce(*mut core::ffi::c_void) -> T) -> Result<T, String> {
    let s = wide(sddl);
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: on success `sd` is a LocalAlloc'd descriptor, freed below.
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(s.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) } == 0 {
        return Err("invalid security descriptor".into());
    }
    let out = f(sd);
    unsafe { LocalFree(sd as _) };
    Ok(out)
}

/// Owner and DACL as SDDL, read through an open handle (one opened without
/// following a link reads the link itself).
pub(crate) fn handle_owner_and_dacl(h: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let rc = unsafe { GetSecurityInfo(h, SE_FILE_OBJECT, info, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &mut sd) };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let mut out: windows_sys::core::PWSTR = std::ptr::null_mut();
    let mut len = 0u32;
    let ok = unsafe { ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, info, &mut out, &mut len) };
    let s = (ok != 0).then(|| String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(out, len as usize) }).trim_end_matches('\0').to_string());
    unsafe {
        LocalFree(out as _);
        LocalFree(sd as _);
    }
    s
}

/// Apply `sddl`'s DACL to `dir` and everything in it, and its owner too when
/// it names one (`O:`).
pub fn set_dacl(dir: &Path, sddl: &str) -> Result<(), String> {
    let s = wide(sddl);
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: the descriptor is LocalFree'd on every path once converted.
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(s.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) } == 0 {
        return Err("invalid security descriptor".into());
    }
    let mut present = 0;
    let mut defaulted = 0;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let ok = unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) };
    let result = if ok == 0 || present == 0 {
        Err("security descriptor has no DACL".to_string())
    } else {
        let path = wide(&dir.to_string_lossy());
        let mut owner: PSID = std::ptr::null_mut();
        let mut owner_defaulted = 0;
        if sddl.starts_with("O:") {
            // SAFETY: `sd` is a valid descriptor; the owner points into it.
            unsafe { GetSecurityDescriptorOwner(sd, &mut owner, &mut owner_defaulted) };
        }
        let info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION | if owner.is_null() { 0 } else { OWNER_SECURITY_INFORMATION };
        let rc = unsafe {
            SetNamedSecurityInfoW(
                path.as_ptr() as _,
                SE_FILE_OBJECT,
                info,
                owner,
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            )
        };
        if rc == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!("could not protect {}: error {rc}", dir.display()))
        }
    };
    unsafe { LocalFree(sd as _) };
    result
}

/// The folder's DACL as SDDL (to put it back on rollback).
pub fn dacl(dir: &Path) -> Option<String> {
    let path = wide(&dir.to_string_lossy());
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let rc = unsafe {
        GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let mut out: windows_sys::core::PWSTR = std::ptr::null_mut();
    let mut len = 0u32;
    let ok = unsafe { ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, DACL_SECURITY_INFORMATION, &mut out, &mut len) };
    let s = (ok != 0).then(|| String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(out, len as usize) }).trim_end_matches('\0').to_string());
    unsafe {
        LocalFree(out as _);
        LocalFree(sd as _);
    }
    s
}

/// Owner and DACL as SDDL.
pub fn owner_and_dacl(path: &Path) -> Option<String> {
    use windows_sys::Win32::Security::OWNER_SECURITY_INFORMATION;
    let w = wide(&path.to_string_lossy());
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let rc = unsafe { GetNamedSecurityInfoW(w.as_ptr(), SE_FILE_OBJECT, info, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &mut sd) };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let mut out: windows_sys::core::PWSTR = std::ptr::null_mut();
    let mut len = 0u32;
    let ok = unsafe { ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, info, &mut out, &mut len) };
    let s = (ok != 0).then(|| String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(out, len as usize) }).trim_end_matches('\0').to_string());
    unsafe {
        LocalFree(out as _);
        LocalFree(sd as _);
    }
    s
}

/// The principals trusted with a machine install's files.
const ADMIN_SIDS: [&str; 4] = ["SY", "BA", "S-1-5-18", "S-1-5-32-544"];
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

fn is_admin_sid(sid: &str) -> bool {
    ADMIN_SIDS.iter().any(|a| sid.eq_ignore_ascii_case(a)) || sid.eq_ignore_ascii_case(TRUSTED_INSTALLER)
}

/// Whether an ACE's rights include anything that changes the object.
fn rights_write(rights: &str) -> bool {
    if let Some(hex) = rights.strip_prefix("0x").or_else(|| rights.strip_prefix("0X")) {
        // FILE_WRITE_DATA|APPEND|WRITE_EA|DELETE_CHILD|WRITE_ATTRIBUTES,
        // DELETE, WRITE_DAC, WRITE_OWNER, GENERIC_ALL, GENERIC_WRITE.
        let mask = u32::from_str_radix(hex, 16).unwrap_or(u32::MAX);
        return mask & (0x0000_0156 | 0x0001_0000 | 0x0004_0000 | 0x0008_0000 | 0x1000_0000 | 0x4000_0000) != 0;
    }
    let codes: Vec<&str> = rights.as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap_or("??")).collect();
    codes.iter().any(|c| matches!(*c, "FA" | "FW" | "GA" | "GW" | "SD" | "WD" | "WO" | "DC" | "WP" | "CC" | "KA" | "KW"))
}

/// Whether only SYSTEM, Administrators (or TrustedInstaller) own `sddl`'s
/// object and may change it. A machine install's journal must be: the
/// elevated helper never acts on a file a standard user could have written.
pub fn admin_only_sddl(sddl: &str) -> bool {
    trusted_sddl(sddl, None, false)
}

fn trusted_sddl(sddl: &str, also: Option<&str>, effective_only: bool) -> bool {
    let is_admin_sid = |sid: &str| is_admin_sid(sid) || also.is_some_and(|a| sid.eq_ignore_ascii_case(a));
    let Some(rest) = sddl.strip_prefix("O:") else { return false };
    let (owner, dacl) = match rest.find("D:") {
        Some(i) => (&rest[..i], &rest[i + 2..]),
        None => return false,
    };
    if !is_admin_sid(owner) {
        return false;
    }
    let mut ok = true;
    for ace in dacl.split('(').skip(1) {
        let ace = ace.trim_end_matches(')');
        let f: Vec<&str> = ace.split(';').collect();
        if f.len() < 6 {
            return false;
        }
        let (kind, flags, rights, sid) = (f[0], f[1], f[2], f[5]);
        if effective_only && flags.as_bytes().chunks(2).any(|t| t == b"IO") {
            continue;
        }
        // Every allow type (A, OA, XA, ZA, …) counts; only a deny grants nothing.
        if !matches!(kind, "D" | "OD" | "XD") && rights_write(rights) && !is_admin_sid(sid) {
            ok = false;
        }
    }
    ok
}

pub fn admin_only(path: &Path) -> bool {
    owner_and_dacl(path).map(|s| admin_only_sddl(&s)).unwrap_or(false)
}

/// Whether no one but SYSTEM, Administrators (or TrustedInstaller) can move,
/// rename or re-permission the existing folder `sddl` describes, or swap a
/// folder inside it (SEC-02). An all-users install's ancestors must be: a
/// user who could rename `D:\Apps` could put a `D:\Apps\VoltGet\uninstall.exe`
/// of their own where Windows runs it for an administrator. Making a new
/// folder there is fine; only entries that apply to the folder itself count
/// (inherit-only ones, `IO`, are for what is below it). A drive's root
/// cannot be renamed, so there only deleting or re-permissioning inside it
/// matters.
pub fn ancestor_safe_sddl(sddl: &str, is_root: bool) -> bool {
    let Some(rest) = sddl.strip_prefix("O:") else { return false };
    let (owner, dacl) = match rest.find("D:") {
        Some(i) => (&rest[..i], &rest[i + 2..]),
        None => return false,
    };
    if !is_admin_sid(owner) {
        return false;
    }
    // A NULL DACL lets everyone do everything.
    if dacl.starts_with("NO_ACCESS_CONTROL") {
        return false;
    }
    for ace in dacl.split('(').skip(1) {
        let ace = ace.trim_end_matches(')');
        let f: Vec<&str> = ace.split(';').collect();
        if f.len() < 6 {
            return false;
        }
        let (kind, flags, rights, sid) = (f[0], f[1], f[2], f[5]);
        // A deny entry grants nothing; every other type (A, OA, XA, ZA, …) is
        // read as an allow, so an unfamiliar one fails closed. OWNER RIGHTS
        // is the owner, an administrator here.
        let inherit_only = flags.as_bytes().chunks(2).any(|t| t == b"IO");
        if matches!(kind, "D" | "OD" | "XD") || inherit_only || is_admin_sid(sid) || sid.eq_ignore_ascii_case("OW") {
            continue;
        }
        if rights_rename(rights, is_root) {
            return false;
        }
    }
    true
}

/// DELETE, FILE_DELETE_CHILD, WRITE_DAC, WRITE_OWNER, or a generic or full
/// right holding them; DELETE is moot on a drive's root.
fn rights_rename(rights: &str, is_root: bool) -> bool {
    if let Some(hex) = rights.strip_prefix("0x").or_else(|| rights.strip_prefix("0X")) {
        let mask = u32::from_str_radix(hex, 16).unwrap_or(u32::MAX);
        let delete = if is_root { 0 } else { 0x0001_0000 };
        return mask & (delete | 0x40 | 0x0004_0000 | 0x0008_0000 | 0x1000_0000 | 0x4000_0000) != 0;
    }
    let codes: Vec<&str> = rights.as_bytes().chunks(2).map(|c| std::str::from_utf8(c).unwrap_or("??")).collect();
    codes.iter().any(|c| matches!(*c, "FA" | "GA" | "GW" | "WD" | "WO" | "DC" | "??") || (*c == "SD" && !is_root))
}

/// The nearest existing folder above `dir` that a standard user could
/// rename or re-permission ([`ancestor_safe_sddl`]), if there is one.
pub fn unsafe_ancestor(dir: &Path) -> Option<std::path::PathBuf> {
    let mut a = dir.parent();
    while let Some(p) = a {
        if p.exists() {
            let is_root = p.parent().is_none();
            if !owner_and_dacl(p).is_some_and(|s| ancestor_safe_sddl(&s, is_root)) {
                return Some(p.to_path_buf());
            }
        }
        a = p.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_administrators_file_is_trusted_by_the_helper() {
        assert!(admin_only_sddl("O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)(A;OICI;0x1200a9;;;AC)"));
        assert!(admin_only_sddl("O:SYD:(A;;FA;;;SY)(A;ID;FA;;;BA)(A;ID;0x1200a9;;;BU)"));
        // A user owns it, or users may write it: not trusted.
        assert!(!admin_only_sddl("O:S-1-5-21-1-2-3-1001D:(A;;FA;;;SY)(A;;FA;;;BA)"));
        assert!(!admin_only_sddl("O:BAD:(A;;FA;;;S-1-5-21-1-2-3-1001)"));
        assert!(!admin_only_sddl("O:BAD:(A;;0x1301bf;;;BU)"), "Modify for Users");
        assert!(!admin_only_sddl("O:BAD:(A;;FW;;;AU)"));
        assert!(!admin_only_sddl("O:BAD:(A;;GA;;;WD)"), "Everyone");
        assert!(!admin_only_sddl("D:(A;;FA;;;BA)"), "no owner");
        assert!(!admin_only_sddl("garbage"));
        // A file this (standard) test user just made is never trusted.
        let d = crate::payload::tests::scratch("admin-only");
        let f = d.join("journal.json");
        std::fs::write(&f, b"{}").unwrap();
        if !crate::sys::shell::is_elevated() {
            assert!(!admin_only(&f), "{:?}", owner_and_dacl(&f));
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// SEC-02: who may rename a folder above an all-users install.
    #[test]
    fn only_a_folder_no_user_can_rename_may_hold_an_all_users_install() {
        // Program Files, and a folder setup made and protected.
        let ti = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
        let pf = format!("O:{ti}D:PAI(A;;FA;;;{ti})(A;CIIO;GA;;;{ti})(A;;0x1301bf;;;SY)(A;;0x1301bf;;;BA)(A;;0x1200a9;;;BU)(A;OICIIO;GXGR;;;BU)(A;OICIIO;GA;;;CO)");
        assert!(ancestor_safe_sddl(&pf, false));
        assert!(ancestor_safe_sddl(MACHINE_DIR_OWNED_SDDL, false));
        // A drive's root as Windows makes it: users may make folders there,
        // and what they make is theirs (IO), but nothing at the root itself.
        let root = "O:SYD:(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;OICIIO;SDGXGWGR;;;AU)(A;;0x1301bf;;;AU)(A;OICI;0x1200a9;;;BU)";
        assert!(ancestor_safe_sddl(root, true));
        assert!(!ancestor_safe_sddl("O:SYD:(A;;FA;;;AU)", true), "full control of the root");
        assert!(!ancestor_safe_sddl("O:SYD:(A;;DC;;;BU)", true), "users may delete inside the root");
        // D:\Apps a user made, or one an administrator made under such a
        // root: a user owns it, or Authenticated Users may delete (rename) it.
        assert!(!ancestor_safe_sddl("O:S-1-5-21-1-2-3-1001D:(A;OICIID;FA;;;S-1-5-21-1-2-3-1001)(A;OICIID;FA;;;BA)", false));
        assert!(!ancestor_safe_sddl("O:BAD:(A;OICIID;FA;;;BA)(A;OICIID;FA;;;SY)(A;ID;0x1301bf;;;AU)(A;OICIIOID;SDGXGWGR;;;AU)", false));
        assert!(!ancestor_safe_sddl("O:BAD:(A;;SD;;;BU)", false));
        assert!(!ancestor_safe_sddl("O:BAD:(A;;WD;;;WD)", false), "Everyone may re-permission it");
        assert!(!ancestor_safe_sddl("O:BAD:NO_ACCESS_CONTROL", false));
        assert!(!ancestor_safe_sddl("D:(A;;FA;;;BA)", false), "no owner");
        // Callback and object allow entries count as allows; deny ones do not.
        assert!(!ancestor_safe_sddl("O:BAD:(XA;;FA;;;WD;)", false), "a callback allow for Everyone");
        assert!(!ancestor_safe_sddl("O:BAD:(OA;;SD;;;AU)", false), "an object allow");
        assert!(ancestor_safe_sddl("O:BAD:(D;;FA;;;AU)(A;;FA;;;BA)", false), "a deny entry grants nothing");
        // Read, run, and add a folder: fine.
        assert!(ancestor_safe_sddl("O:BAD:(A;;FA;;;BA)(A;;0x1200a9;;;BU)(A;;0x1200af;;;AU)", false));
    }

    /// What a new all-users folder and file are created with (audit run 3,
    /// F4): Administrators' own, SYSTEM and Administrators write, users read
    /// and run, nothing inherited from the folder above. Setting Administrators
    /// as the owner takes an elevated token; unelevated, Windows refuses it,
    /// which is asserted too.
    #[test]
    fn a_new_all_users_folder_and_file_are_described_as_securedir_leaves_them() {
        let lock = Lock::machine();
        assert_eq!(lock.sddl, MACHINE_DIR_OWNED_SDDL, "the descriptor SecureDir applies");
        assert_eq!(lock.file_sddl(), "O:BAD:PAI(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)(A;;0x1200a9;;;AC)");
        for sddl in [lock.sddl.clone(), lock.file_sddl()] {
            assert!(lock.trusted_sddl(&sddl) && lock.trusted_entry_sddl(&sddl), "{sddl}");
            assert!(with_descriptor(&sddl, |sd| !sd.is_null()).unwrap(), "{sddl} converts");
        }
        let d = crate::payload::tests::scratch("f4-machine-sd");
        let made = crate::sys::fs::create_dir_locked(&d.join("VoltGet"), &lock.sddl);
        if crate::sys::shell::is_elevated() {
            made.unwrap();
            let now = owner_and_dacl(&d.join("VoltGet")).unwrap();
            assert!(now.starts_with("O:BAD:PAI") && !now.contains("ID;"), "{now}");
        } else {
            // ERROR_INVALID_OWNER: only an elevated setup may name Administrators.
            assert_eq!(made.map_err(|e| e.raw_os_error()), Err(Some(1307)));
            assert!(!d.join("VoltGet").exists(), "nothing is created with another descriptor instead");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn what_an_entry_inside_the_folder_passes_on_is_checked_on_what_receives_it() {
        let lock = Lock::machine();
        // A folder made in Program Files by an elevated setup: CREATOR OWNER
        // full, inherit-only, beside the owner's own entry.
        let pf_child = "O:BAD:AI(A;OICIIOID;GA;;;CO)(A;OICIID;FA;;;SY)(A;OICIID;FA;;;BA)(A;OICIID;0x1200a9;;;BU)(A;OICIIOID;GXGR;;;BU)(A;ID;FA;;;BA)";
        assert!(lock.trusted_entry_sddl(pf_child));
        assert!(!lock.trusted_sddl(pf_child), "the journal's own check stays as strict as it was");
        // An entry that applies to the object itself still counts.
        assert!(!lock.trusted_entry_sddl("O:BAD:(A;OICI;FA;;;BU)"));
        assert!(!lock.trusted_entry_sddl("O:BAD:(A;OICIID;0x1301bf;;;AU)"));
        assert!(!lock.trusted_entry_sddl("O:S-1-5-21-1-2-3-1001D:(A;;FA;;;BA)"), "a user's own");
        // Any allow type, not only A.
        assert!(!lock.trusted_entry_sddl("O:BAD:(XA;;FA;;;WD;)"));
        assert!(!admin_only_sddl("O:BAD:(OA;;FA;;;WD)"));
        assert!(lock.trusted_entry_sddl("O:BAD:(D;;FA;;;WD)(A;;FA;;;BA)"));
    }

    #[test]
    fn the_machine_folder_descriptor_is_valid_and_protected() {
        // Applied to a scratch folder with the test user's own full control
        // added, so the test can still clean up: the shape is what is tested.
        let dir = crate::payload::tests::scratch("acl");
        std::fs::write(dir.join("a.txt"), b"x").unwrap();
        let sddl = format!("{MACHINE_DIR_SDDL}(A;OICI;FA;;;OW)");
        set_dacl(&dir, &sddl).unwrap();
        let now = dacl(&dir).unwrap();
        assert!(now.starts_with("D:PAI"), "protected: {now}");
        assert!(now.contains(";;;BU)") && now.contains(";;;SY)") && now.contains(";;;BA)"), "{now}");
        assert!(!now.contains("(A;OICI;FA;;;BU)"), "users never get full control: {now}");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(set_dacl(&dir, "not sddl").is_err());
    }
}
