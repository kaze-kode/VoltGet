// SPDX-License-Identifier: AGPL-3.0-only
//! The registry, through a pair of roots.
//!
//! Production: `Hive::User` is HKCU and `Hive::Machine` is HKLM. A sandbox
//! (tests, the setup's QA build) maps both into a private key under HKCU, so
//! a whole install can run against the real registry API without touching a
//! single real VoltGet, browser or Windows key.

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::*;

use crate::{Hive, RegValue};

#[derive(Debug, Clone)]
pub struct Registry {
    user: (HKEY, String),
    machine: (HKEY, String),
}

// HKEY roots are constants, never handles to release.
unsafe impl Send for Registry {}
unsafe impl Sync for Registry {}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl Registry {
    pub fn system() -> Registry {
        Registry { user: (HKEY_CURRENT_USER, String::new()), machine: (HKEY_LOCAL_MACHINE, String::new()) }
    }

    /// Both hives inside `HKCU\Software\VoltGet-InstallerTest\<id>`.
    pub fn sandbox(id: &str) -> Registry {
        let base = format!(r"Software\VoltGet-InstallerTest\{id}");
        Registry { user: (HKEY_CURRENT_USER, format!(r"{base}\HKCU")), machine: (HKEY_CURRENT_USER, format!(r"{base}\HKLM")) }
    }

    /// The HKCU prefix the user hive is mapped under ("" in production).
    pub fn user_prefix(&self) -> &str {
        &self.user.1
    }

    /// Remove a sandbox and everything in it. Refuses a production registry.
    pub fn remove_sandbox(&self) -> Result<(), String> {
        let base = self.user.1.rsplit_once('\\').map(|(b, _)| b.to_string()).unwrap_or_default();
        if !base.starts_with(r"Software\VoltGet-InstallerTest\") {
            return Err("not a sandbox".into());
        }
        delete_tree(HKEY_CURRENT_USER, &base)
    }

    fn at(&self, hive: Hive, key: &str) -> (HKEY, String) {
        let (root, prefix) = match hive {
            Hive::User => &self.user,
            Hive::Machine => &self.machine,
        };
        if prefix.is_empty() {
            (*root, key.to_string())
        } else {
            (*root, format!(r"{prefix}\{key}"))
        }
    }

    /// Every value of a key (`None`: the key does not exist).
    pub fn values(&self, hive: Hive, key: &str) -> Option<Vec<(String, RegValue)>> {
        let (root, path) = self.at(hive, key);
        let h = open(root, &path, KEY_READ)?;
        let mut out = Vec::new();
        let mut i = 0u32;
        loop {
            let mut name = vec![0u16; 16384];
            let mut name_len = name.len() as u32;
            let mut ty = 0u32;
            let mut data = vec![0u8; 4096];
            let mut data_len = data.len() as u32;
            // SAFETY: buffers are sized by the lengths passed; the handle is open.
            let mut rc = unsafe { RegEnumValueW(h.0, i, name.as_mut_ptr(), &mut name_len, std::ptr::null(), &mut ty, data.as_mut_ptr(), &mut data_len) };
            if rc == ERROR_MORE_DATA {
                data = vec![0u8; data_len as usize];
                name_len = name.len() as u32;
                rc = unsafe { RegEnumValueW(h.0, i, name.as_mut_ptr(), &mut name_len, std::ptr::null(), &mut ty, data.as_mut_ptr(), &mut data_len) };
            }
            if rc == ERROR_NO_MORE_ITEMS {
                break;
            }
            if rc != ERROR_SUCCESS {
                break;
            }
            data.truncate(data_len as usize);
            out.push((String::from_utf16_lossy(&name[..name_len as usize]), decode(ty, &data)));
            i += 1;
        }
        Some(out)
    }

    pub fn get(&self, hive: Hive, key: &str, name: &str) -> Option<RegValue> {
        self.values(hive, key)?.into_iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v)
    }

    pub fn key_exists(&self, hive: Hive, key: &str) -> bool {
        let (root, path) = self.at(hive, key);
        open(root, &path, KEY_READ).is_some()
    }

    pub fn set(&self, hive: Hive, key: &str, name: &str, value: &RegValue) -> Result<(), String> {
        let (root, path) = self.at(hive, key);
        let mut h: HKEY = std::ptr::null_mut();
        let path_w = wide(&path);
        // SAFETY: wide strings outlive the call; the handle is closed by Key.
        let rc = unsafe { RegCreateKeyExW(root, path_w.as_ptr(), 0, std::ptr::null(), REG_OPTION_NON_VOLATILE, KEY_WRITE, std::ptr::null(), &mut h, std::ptr::null_mut()) };
        if rc != ERROR_SUCCESS {
            return Err(format!("could not open {}: error {rc}", show(hive, key)));
        }
        let h = Key(h);
        let (ty, data) = encode(value);
        let name_w = wide(name);
        let rc = unsafe { RegSetValueExW(h.0, name_w.as_ptr(), 0, ty, data.as_ptr(), data.len() as u32) };
        if rc != ERROR_SUCCESS {
            return Err(format!("could not write {}\\{name}: error {rc}", show(hive, key)));
        }
        Ok(())
    }

    /// Remove one value; a missing value or key is not an error.
    pub fn delete_value(&self, hive: Hive, key: &str, name: &str) -> Result<(), String> {
        let (root, path) = self.at(hive, key);
        let (k, n) = (wide(&path), wide(name));
        let rc = unsafe { RegDeleteKeyValueW(root, k.as_ptr(), n.as_ptr()) };
        if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("could not remove {}\\{name}: error {rc}", show(hive, key)))
        }
    }

    /// Remove a key and everything under it; a missing key is not an error.
    /// Only ever called with VoltGet's own keys.
    pub fn delete_key(&self, hive: Hive, key: &str) -> Result<(), String> {
        let (root, path) = self.at(hive, key);
        delete_tree(root, &path)
    }
}

fn delete_tree(root: HKEY, path: &str) -> Result<(), String> {
    let (parent, leaf) = match path.rsplit_once('\\') {
        Some(x) => x,
        None => return Err("refusing to delete a top-level key".into()),
    };
    let Some(p) = open(root, parent, KEY_READ | KEY_WRITE | 0x0001_0000) else { return Ok(()) };
    let leaf_w = wide(leaf);
    // SAFETY: the parent handle is open; RegDeleteTreeW removes the leaf and
    // everything under it.
    let rc = unsafe { RegDeleteTreeW(p.0, leaf_w.as_ptr()) };
    if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(format!("could not remove {path}: error {rc}"))
    }
}

pub(crate) fn show(hive: Hive, key: &str) -> String {
    match hive {
        Hive::User => format!(r"HKCU\{key}"),
        Hive::Machine => format!(r"HKLM\{key}"),
    }
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: opened by RegOpenKeyExW / RegCreateKeyExW, closed once.
        unsafe { RegCloseKey(self.0) };
    }
}

fn open(root: HKEY, path: &str, access: u32) -> Option<Key> {
    let mut h: HKEY = std::ptr::null_mut();
    let w = wide(path);
    let rc = unsafe { RegOpenKeyExW(root, w.as_ptr(), 0, access, &mut h) };
    (rc == ERROR_SUCCESS).then_some(Key(h))
}

fn decode(ty: u32, data: &[u8]) -> RegValue {
    match ty {
        REG_SZ => {
            let w: Vec<u16> = data.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            let end = w.iter().position(|c| *c == 0).unwrap_or(w.len());
            RegValue::Sz(String::from_utf16_lossy(&w[..end]))
        }
        REG_DWORD if data.len() == 4 => RegValue::Dword(u32::from_le_bytes(data.try_into().unwrap())),
        _ => RegValue::Raw { ty, data: hex::encode(data) },
    }
}

fn encode(v: &RegValue) -> (u32, Vec<u8>) {
    match v {
        RegValue::Sz(s) => (REG_SZ, wide(s).iter().flat_map(|c| c.to_le_bytes()).collect()),
        RegValue::Dword(d) => (REG_DWORD, d.to_le_bytes().to_vec()),
        RegValue::Raw { ty, data } => (*ty, hex::decode(data).unwrap_or_default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sandbox_round_trips_values_and_cleans_up() {
        let r = Registry::sandbox(&format!("reg-{}", std::process::id()));
        let key = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet";
        assert!(r.values(Hive::Machine, key).is_none());
        r.set(Hive::Machine, key, "DisplayName", &RegValue::Sz("VoltGet".into())).unwrap();
        r.set(Hive::Machine, key, "NoRepair", &RegValue::Dword(1)).unwrap();
        r.set(Hive::User, key, "", &RegValue::Sz("default".into())).unwrap();
        assert_eq!(r.get(Hive::Machine, key, "displayname"), Some(RegValue::Sz("VoltGet".into())));
        assert_eq!(r.get(Hive::Machine, key, "NoRepair"), Some(RegValue::Dword(1)));
        assert_eq!(r.get(Hive::User, key, ""), Some(RegValue::Sz("default".into())));
        assert_eq!(r.values(Hive::Machine, key).unwrap().len(), 2);
        r.delete_value(Hive::Machine, key, "NoRepair").unwrap();
        r.delete_value(Hive::Machine, key, "NoRepair").unwrap();
        assert_eq!(r.values(Hive::Machine, key).unwrap().len(), 1);
        r.delete_key(Hive::Machine, key).unwrap();
        assert!(!r.key_exists(Hive::Machine, key));
        r.delete_key(Hive::Machine, key).unwrap();
        r.remove_sandbox().unwrap();
        assert!(!r.key_exists(Hive::User, key));
        assert!(Registry::system().remove_sandbox().is_err(), "never the real registry");
    }
}
