// SPDX-License-Identifier: AGPL-3.0-only
//! Who a process is: its executable, session, elevation, user and start time.
//!
//! The elevated helper takes its channel out of the setup process only when
//! [`check_parent`] accepts it. A process id alone proves nothing (ids are
//! reused); together, the checks say "this is the setup that asked for me,
//! running unelevated for the person at this desktop".

use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, FILETIME, HANDLE};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TokenUser, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{GetProcessId, GetProcessTimes, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

/// What the checks look at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessFacts {
    pub pid: u32,
    pub image: PathBuf,
    pub session: u32,
    pub elevated: bool,
    pub user_sid: String,
    /// Creation time, 100 ns units.
    pub created: u64,
}

fn token_facts(process: HANDLE) -> Result<(bool, String), String> {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err("cannot read the process's token".into());
    }
    let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    let ok_e = unsafe { GetTokenInformation(token, TokenElevation, &mut e as *mut _ as _, std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut len) };
    let mut buf = vec![0u8; 256];
    let ok_u = unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr() as _, buf.len() as u32, &mut len) };
    unsafe { CloseHandle(token) };
    if ok_e == 0 || ok_u == 0 {
        return Err("cannot read the process's token".into());
    }
    let user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut s: windows_sys::core::PWSTR = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut s) } == 0 {
        return Err("cannot read the process's user".into());
    }
    let len = (0..).take_while(|i| unsafe { *s.add(*i) } != 0).count();
    let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(s, len) });
    unsafe { LocalFree(s as _) };
    Ok((e.TokenIsElevated != 0, sid))
}

/// Facts about a process handle (needs PROCESS_QUERY_LIMITED_INFORMATION).
// A HANDLE is an opaque kernel handle, never dereferenced here: Windows checks
// it, and an invalid one makes these calls fail with an error.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn facts(process: HANDLE) -> Result<ProcessFacts, String> {
    let pid = unsafe { GetProcessId(process) };
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) } == 0 {
        return Err("cannot read the process's executable".into());
    }
    let image = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
    let mut session = u32::MAX;
    unsafe { ProcessIdToSessionId(pid, &mut session) };
    let (elevated, user_sid) = token_facts(process)?;
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut x, mut k, mut u) = (z, z, z, z);
    unsafe { GetProcessTimes(process, &mut c, &mut x, &mut k, &mut u) };
    let created = ((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64;
    Ok(ProcessFacts { pid, image, session, elevated, user_sid, created })
}

/// The user who owns this session's desktop shell (Explorer), if there is one.
pub fn desktop_user() -> Option<String> {
    let hwnd = unsafe { GetShellWindow() };
    if hwnd.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return None;
    }
    let r = token_facts(h).ok().map(|(_, sid)| sid);
    unsafe { CloseHandle(h) };
    r
}

fn same_file(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Whether `parent` is the setup that may hand this helper (`me`) its channel.
///
/// * the same executable file (the helper is the setup, started elevated);
/// * the same Windows session;
/// * not elevated (the UI never is; an elevated "parent" is not the UI);
/// * the signed-in desktop user (or, with no desktop shell, this helper's
///   own user);
/// * started before the helper (a reused process id is newer).
pub fn check_parent(parent: &ProcessFacts, me: &ProcessFacts, desktop_user: Option<&str>) -> Result<(), String> {
    if !same_file(&parent.image, &me.image) {
        return Err("the requesting process is not the setup (another executable)".into());
    }
    if parent.session != me.session {
        return Err("the requesting process is in another Windows session".into());
    }
    if parent.elevated {
        return Err("the requesting process is elevated; the setup's window never is".into());
    }
    let want = desktop_user.unwrap_or(&me.user_sid);
    if !parent.user_sid.eq_ignore_ascii_case(want) {
        return Err("the requesting process belongs to another user than the one at this desktop".into());
    }
    if parent.created == 0 || parent.created > me.created {
        return Err("the requesting process started after the helper (a reused process id)".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> ProcessFacts {
        ProcessFacts { pid: 100, image: PathBuf::from(r"C:\Users\me\Downloads\VoltGet-Setup.exe"), session: 1, elevated: false, user_sid: "S-1-5-21-1-2-3-1001".into(), created: 1_000 }
    }

    fn helper() -> ProcessFacts {
        ProcessFacts { pid: 200, image: PathBuf::from(r"c:\users\me\downloads\voltget-setup.exe"), session: 1, elevated: true, user_sid: "S-1-5-21-1-2-3-500".into(), created: 2_000 }
    }

    const DESKTOP: Option<&str> = Some("S-1-5-21-1-2-3-1001");

    #[test]
    fn the_real_setup_is_accepted_even_when_an_administrator_approved_it() {
        // Over-the-shoulder: the helper runs as the administrator (…-500), the
        // setup as the signed-in user (…-1001), who owns the desktop.
        check_parent(&setup(), &helper(), DESKTOP).unwrap();
        // An administrator approving their own elevation: same user throughout.
        let mut h = helper();
        h.user_sid = setup().user_sid;
        check_parent(&setup(), &h, None).unwrap();
    }

    #[test]
    fn another_program_is_refused() {
        let mut p = setup();
        p.image = PathBuf::from(r"C:\Users\me\AppData\Local\Temp\evil.exe");
        assert!(check_parent(&p, &helper(), DESKTOP).unwrap_err().contains("another executable"));
    }

    #[test]
    fn another_session_is_refused() {
        let mut p = setup();
        p.session = 2;
        assert!(check_parent(&p, &helper(), DESKTOP).unwrap_err().contains("session"));
    }

    #[test]
    fn another_user_is_refused() {
        let mut p = setup();
        p.user_sid = "S-1-5-21-9-9-9-1002".into();
        assert!(check_parent(&p, &helper(), DESKTOP).unwrap_err().contains("another user"));
        // With no shell, the helper's own user is the reference.
        assert!(check_parent(&setup(), &helper(), None).is_err());
    }

    #[test]
    fn an_elevated_or_newer_process_is_refused() {
        let mut p = setup();
        p.elevated = true;
        assert!(check_parent(&p, &helper(), DESKTOP).unwrap_err().contains("elevated"));
        let mut p = setup();
        p.created = 3_000;
        assert!(check_parent(&p, &helper(), DESKTOP).unwrap_err().contains("reused"));
    }

    #[test]
    fn this_process_reports_real_facts() {
        let me = facts(unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() }).unwrap();
        assert_eq!(me.pid, std::process::id());
        assert_eq!(me.image, std::env::current_exe().unwrap());
        assert!(me.user_sid.starts_with("S-1-5-"));
        assert!(me.created > 0);
    }
}
