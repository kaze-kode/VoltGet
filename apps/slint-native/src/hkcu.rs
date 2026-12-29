// SPDX-License-Identifier: AGPL-3.0-only
//! The few per-user registry and shell calls Windows integration needs.
//!
//! Everything here works under `HKEY_CURRENT_USER` only: no administrator
//! rights, nothing machine-wide. Values are strings; paths and names are
//! passed to Win32 as wide strings, never through a command line.

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    };
    use windows_sys::Win32::UI::Shell::{AssocQueryStringW, SHChangeNotify, ShellExecuteW, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Write a string value, creating the key if needed. An empty `name` is
    /// the key's default value.
    pub fn set_string(key: &str, name: &str, value: &str) -> Result<(), String> {
        let (key_w, name_w, value_w) = (wide(key), wide(name), wide(value));
        let mut hkey: HKEY = std::ptr::null_mut();
        // SAFETY: wide strings are NUL-terminated and outlive the calls; the
        // key handle is closed on every path after it is opened.
        unsafe {
            let rc = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                key_w.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            );
            if rc != ERROR_SUCCESS {
                return Err(format!("opening HKCU\\{key}: error {rc}"));
            }
            let rc = RegSetValueExW(hkey, name_w.as_ptr(), 0, REG_SZ, value_w.as_ptr() as *const u8, (value_w.len() * 2) as u32);
            RegCloseKey(hkey);
            if rc != ERROR_SUCCESS {
                return Err(format!("writing HKCU\\{key}: error {rc}"));
            }
        }
        Ok(())
    }

    pub fn get_string(key: &str, name: &str) -> Option<String> {
        read_string(HKEY_CURRENT_USER, key, name)
    }

    /// A DWORD value under HKCU (the slint shell reads Windows' app theme).
    pub fn get_dword(key: &str, name: &str) -> Option<u32> {
        let (key_w, name_w) = (wide(key), wide(name));
        let mut v: u32 = 0;
        let mut len: u32 = 4;
        // SAFETY: NUL-terminated wide strings; a 4-byte buffer for RRF_RT_REG_DWORD.
        let rc = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, key_w.as_ptr(), name_w.as_ptr(), windows_sys::Win32::System::Registry::RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut v as *mut u32).cast(), &mut len)
        };
        (rc == ERROR_SUCCESS).then_some(v)
    }

    /// The same value in HKLM, read only: what a per-machine installer
    /// wrote for every user (the toast identity, the installer language).
    /// VoltGet never writes HKLM itself.
    pub fn get_machine_string(key: &str, name: &str) -> Option<String> {
        read_string(windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE, key, name)
    }

    fn read_string(root: windows_sys::Win32::System::Registry::HKEY, key: &str, name: &str) -> Option<String> {
        let (key_w, name_w) = (wide(key), wide(name));
        let mut buf = vec![0u8; 8192];
        let mut len = buf.len() as u32;
        // SAFETY: buffer and length describe the same allocation.
        let rc = unsafe {
            RegGetValueW(
                root,
                key_w.as_ptr(),
                name_w.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut _,
                &mut len,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let units: Vec<u16> = buf[..len as usize].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
        Some(String::from_utf16_lossy(&units[..end]))
    }

    pub fn delete_value(key: &str, name: &str) -> Result<(), String> {
        let (key_w, name_w) = (wide(key), wide(name));
        // SAFETY: NUL-terminated key path and value name under HKCU.
        let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key_w.as_ptr(), name_w.as_ptr()) };
        if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
            return Err(format!("removing a value under HKCU\\{key}: error {rc}"));
        }
        Ok(())
    }

    /// Remove a key and everything under it — only one VoltGet owns (see
    /// `owned`), so a mistake can never take out a shared key.
    pub fn delete_tree(key: &str) -> Result<(), String> {
        if !super::owned(key) {
            return Err(format!("refusing to remove HKCU\\{key}"));
        }
        let key_w = wide(key);
        // SAFETY: NUL-terminated key path under HKCU.
        let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key_w.as_ptr()) };
        if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
            return Err(format!("removing HKCU\\{key}: error {rc}"));
        }
        Ok(())
    }

    /// The ProgID Windows would actually use for a URL scheme (`protocol`
    /// true) or a file extension: the user's choice where there is one.
    pub fn effective_prog_id(target: &str, protocol: bool) -> Option<String> {
        const ASSOCF_IS_PROTOCOL: u32 = 0x1000;
        const ASSOCSTR_PROGID: i32 = 20;
        let target_w = wide(target);
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: buffer and length (in characters) describe the same allocation.
        let hr = unsafe {
            AssocQueryStringW(
                if protocol { ASSOCF_IS_PROTOCOL } else { 0 },
                ASSOCSTR_PROGID,
                target_w.as_ptr(),
                std::ptr::null(),
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        if hr != 0 {
            return None;
        }
        let end = buf.iter().position(|u| *u == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end])).filter(|s| !s.is_empty())
    }

    /// Tell Explorer that associations changed, so it stops using a cached one.
    pub fn associations_changed() {
        // SAFETY: SHCNE_ASSOCCHANGED takes no items.
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as _, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
    }

    /// Open a fixed system URI (a Settings or Windows Security page). Only
    /// constants are ever passed here.
    pub fn open_uri(uri: &'static str) -> bool {
        let (op, file) = (wide("open"), wide(uri));
        // SAFETY: NUL-terminated constants; no parameters or directory.
        let h = unsafe { ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), 1) };
        h as isize > 32
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn set_string(_key: &str, _name: &str, _value: &str) -> Result<(), String> {
        Err("Windows integration is implemented for Windows only".into())
    }
    pub fn get_dword(_key: &str, _name: &str) -> Option<u32> {
        None
    }
    pub fn get_string(_key: &str, _name: &str) -> Option<String> {
        None
    }
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub fn get_machine_string(_key: &str, _name: &str) -> Option<String> {
        None
    }
    pub fn delete_value(_key: &str, _name: &str) -> Result<(), String> {
        Ok(())
    }
    pub fn delete_tree(_key: &str) -> Result<(), String> {
        Ok(())
    }
    pub fn effective_prog_id(_target: &str, _protocol: bool) -> Option<String> {
        None
    }
    pub fn associations_changed() {}
    pub fn open_uri(_uri: &'static str) -> bool {
        false
    }
}

pub use imp::*;

/// Whether a key is one VoltGet may remove whole: its own ProgIDs, its own
/// key under `Software`, and the scratch keys its tests use. Nothing shared.
pub fn owned(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    // VoltGet's own AppUserModelID registration (toast.rs), by its exact
    // name: the parent holds every other app's.
    if k == crate::toast::AUMID_KEY.to_ascii_lowercase() {
        return true;
    }
    ["software\\classes\\voltget.", "software\\voltget\\", "software\\voltget-test"]
        .iter()
        .any(|p| k.starts_with(p) && k.len() > p.len())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_voltgets_own_keys_can_be_removed_whole() {
        assert!(super::owned(crate::toast::AUMID_KEY), "VoltGet's own toast identity");
        assert!(!super::owned(r"Software\Classes\AppUserModelId"), "never the parent");
        assert!(!super::owned(r"Software\Classes\AppUserModelId\com.other.app"), "never another app's");
        for yes in [r"Software\Classes\VoltGet.Magnet", r"Software\VoltGet\Capabilities", r"Software\VoltGet-test-x-1"] {
            assert!(super::owned(yes), "{yes}");
        }
        for no in [
            r"Software",
            r"Software\Classes",
            r"Software\Classes\magnet",
            r"Software\Classes\.torrent",
            r"Software\Classes\VoltGet.",
            r"Software\VoltGet",
            r"Software\RegisteredApplications",
            r"Software\Microsoft\Windows\CurrentVersion\Run",
        ] {
            assert!(!super::owned(no), "{no}");
            assert!(super::delete_tree(no).is_err() || cfg!(not(windows)), "{no}");
        }
    }
}
