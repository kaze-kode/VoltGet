// SPDX-License-Identifier: AGPL-3.0-only
//! Who holds VoltGet's files open, and asking them to close: Windows' Restart
//! Manager, the mechanism Windows Installer uses.
//!
//! [`close_gracefully`] never forces anything. Restart Manager asks each
//! application to close the way Windows does at sign-out; one that does not
//! close stays open, and the setup says how to quit it and offers Retry.

use std::path::PathBuf;

use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::RestartManager::*;

use super::reg::wide;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub name: String,
}

struct Session(u32);

impl Session {
    fn start(files: &[PathBuf]) -> Result<Session, String> {
        let mut handle = 0u32;
        let mut key = [0u16; CCH_RM_SESSION_KEY as usize + 1];
        let rc = unsafe { RmStartSession(&mut handle, 0, key.as_mut_ptr()) };
        if rc != ERROR_SUCCESS {
            return Err(format!("Restart Manager could not start: error {rc}"));
        }
        let s = Session(handle);
        let names: Vec<Vec<u16>> = files.iter().map(|f| wide(&f.to_string_lossy())).collect();
        let ptrs: Vec<*const u16> = names.iter().map(|n| n.as_ptr()).collect();
        let rc = unsafe { RmRegisterResources(handle, ptrs.len() as u32, ptrs.as_ptr(), 0, std::ptr::null(), 0, std::ptr::null()) };
        if rc != ERROR_SUCCESS {
            return Err(format!("Restart Manager could not watch the files: error {rc}"));
        }
        Ok(s)
    }

    fn list(&self) -> Result<Vec<Holder>, String> {
        let mut needed = 0u32;
        let mut count = 0u32;
        let mut reasons = 0u32;
        let mut infos: Vec<RM_PROCESS_INFO> = Vec::new();
        loop {
            let rc = unsafe { RmGetList(self.0, &mut needed, &mut count, if infos.is_empty() { std::ptr::null_mut() } else { infos.as_mut_ptr() }, &mut reasons) };
            if rc == ERROR_SUCCESS {
                infos.truncate(count as usize);
                return Ok(infos
                    .iter()
                    .map(|i| {
                        let end = i.strAppName.iter().position(|c| *c == 0).unwrap_or(i.strAppName.len());
                        Holder { pid: i.Process.dwProcessId, name: String::from_utf16_lossy(&i.strAppName[..end]) }
                    })
                    .collect());
            }
            if rc != ERROR_MORE_DATA {
                return Err(format!("Restart Manager could not list applications: error {rc}"));
            }
            infos = vec![unsafe { std::mem::zeroed() }; needed as usize];
            count = needed;
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { RmEndSession(self.0) };
    }
}

/// The processes holding any of `files` open (missing files are ignored).
pub fn holders(files: &[PathBuf]) -> Result<Vec<Holder>, String> {
    let present: Vec<PathBuf> = files.iter().filter(|f| f.is_file()).cloned().collect();
    if present.is_empty() {
        return Ok(Vec::new());
    }
    Session::start(&present)?.list()
}

/// Ask every holder of `files` to close, without forcing. `Ok(true)` when
/// none is left.
pub fn close_gracefully(files: &[PathBuf]) -> Result<bool, String> {
    let present: Vec<PathBuf> = files.iter().filter(|f| f.is_file()).cloned().collect();
    if present.is_empty() {
        return Ok(true);
    }
    let s = Session::start(&present)?;
    if s.list()?.is_empty() {
        return Ok(true);
    }
    // 0: no RmForceShutdown. An application that refuses stays open.
    let _ = unsafe { RmShutdown(s.0, 0, None) };
    Ok(s.list()?.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_held_open_names_its_holder_and_a_free_one_none() {
        let dir = crate::payload::tests::scratch("rm");
        let f = dir.join("held.bin");
        std::fs::write(&f, b"x").unwrap();
        assert!(holders(std::slice::from_ref(&f)).unwrap().is_empty());
        // This test process holds it: Restart Manager reports it.
        let held = std::fs::File::open(&f).unwrap();
        let h = holders(std::slice::from_ref(&f)).unwrap();
        assert!(h.iter().any(|h| h.pid == std::process::id()), "{h:?}");
        drop(held);
        assert!(holders(&[dir.join("missing.exe")]).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
