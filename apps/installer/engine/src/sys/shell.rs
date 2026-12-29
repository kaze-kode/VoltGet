// SPDX-License-Identifier: AGPL-3.0-only
//! The shell: known folders, shortcuts, elevation, and starting programs as
//! the signed-in user.

use std::path::{Path, PathBuf};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetExitCodeProcess, GetProcessId, OpenProcessToken, WaitForSingleObject, INFINITE};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

use super::reg::wide;
use crate::scope::Places;

/// Load DLLs from System32 only, from here on (SEC-07). A setup runs from
/// the Downloads folder, where a web page may have saved a DLL; elevated,
/// it must never load one from beside itself. Call first thing in every
/// elevated entry point. Static imports are covered at link time instead
/// (`/DEPENDENTLOADFLAG:0x800`, in setup's and uninstall's `build.rs`).
/// `false` if Windows refused.
pub fn harden_dll_search() -> bool {
    use windows_sys::Win32::System::LibraryLoader::{SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32};
    // SAFETY: a process-wide setting with no pointers.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) != 0 }
}

fn known(id: &GUID) -> Option<PathBuf> {
    let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
    // KF_FLAG_DONT_VERIFY: the path, whether or not the folder exists yet
    // (a fresh profile has no %LOCALAPPDATA%\Programs).
    let hr = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as _, std::ptr::null_mut(), &mut p) };
    if hr < 0 || p.is_null() {
        return None;
    }
    let len = (0..).take_while(|i| unsafe { *p.add(*i) } != 0).count();
    let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) });
    unsafe { CoTaskMemFree(p as _) };
    Some(PathBuf::from(s))
}

/// This user's and this machine's folders, from the shell.
pub fn places() -> Result<Places, String> {
    let k = |id: &GUID, name: &str| known(id).ok_or_else(|| format!("Windows did not report the {name} folder"));
    Ok(Places {
        user_programs: k(&FOLDERID_UserProgramFiles, "user Programs")?,
        program_files: k(&FOLDERID_ProgramFiles, "Program Files")?,
        program_files_x86: k(&FOLDERID_ProgramFilesX86, "Program Files (x86)")?,
        windows: k(&FOLDERID_Windows, "Windows")?,
        program_data: k(&FOLDERID_ProgramData, "ProgramData")?,
        user_profiles: k(&FOLDERID_UserProfiles, "Users")?,
        profile: k(&FOLDERID_Profile, "profile")?,
        local_app_data: k(&FOLDERID_LocalAppData, "LocalAppData")?,
        roaming_app_data: k(&FOLDERID_RoamingAppData, "AppData")?,
        start_menu_user: k(&FOLDERID_Programs, "Start Menu")?,
        start_menu_common: k(&FOLDERID_CommonPrograms, "common Start Menu")?,
        desktop_user: k(&FOLDERID_Desktop, "Desktop")?,
        desktop_public: k(&FOLDERID_PublicDesktop, "Public Desktop")?,
        temp: std::env::temp_dir(),
    })
}

/// Whether this process runs with an elevated (administrator) token.
pub fn is_elevated() -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo-handle needs no closing; the token is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    let ok = unsafe { GetTokenInformation(token, TokenElevation, &mut e as *mut _ as _, std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut len) };
    unsafe { CloseHandle(token) };
    ok != 0 && e.TokenIsElevated != 0
}

/// A started process, closed on drop.
pub struct Process {
    handle: HANDLE,
    pub pid: u32,
}

unsafe impl Send for Process {}

impl std::fmt::Debug for Process {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Process({})", self.pid)
    }
}

impl Process {
    /// Wait up to `ms` (None: forever). `Some(exit code)` once it has exited.
    pub fn wait(&self, ms: Option<u32>) -> Option<u32> {
        let rc = unsafe { WaitForSingleObject(self.handle, ms.unwrap_or(INFINITE)) };
        if rc == WAIT_TIMEOUT || rc != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 0u32;
        unsafe { GetExitCodeProcess(self.handle, &mut code) };
        Some(code)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle) };
    }
}

/// What asking Windows for elevation came to.
#[derive(Debug)]
pub enum Elevation {
    Started(Process),
    /// The user said no at the UAC prompt (or a standard user had no
    /// administrator credentials to give).
    Declined,
    Failed(u32),
}

/// Start `exe` elevated. Windows shows its UAC prompt; VoltGet never sees a
/// credential. Arguments are fixed tokens built by the caller, never user
/// text.
pub fn run_elevated(exe: &Path, params: &str) -> Elevation {
    execute("runas", exe, params)
}

/// The same start without elevation: only the setup's sandboxed QA build
/// uses it, to run the whole all-users path (helper, channel, schema) where
/// no UAC prompt can be answered.
pub fn run_as_invoker(exe: &Path, params: &str) -> Elevation {
    execute("open", exe, params)
}

fn execute(verb: &str, exe: &Path, params: &str) -> Elevation {
    let (verb, file, args) = (wide(verb), wide(&exe.to_string_lossy()), wide(params));
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = args.as_ptr();
    info.nShow = SW_HIDE;
    // SAFETY: every pointer in `info` outlives the call.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let e = unsafe { GetLastError() };
        return if e == ERROR_CANCELLED { Elevation::Declined } else { Elevation::Failed(e) };
    }
    if info.hProcess.is_null() {
        return Elevation::Failed(0);
    }
    let pid = unsafe { GetProcessId(info.hProcess) };
    Elevation::Started(Process { handle: info.hProcess, pid })
}

/// Start a program as the signed-in user. From an unelevated process that is
/// simply ShellExecute; from an elevated one it is the desktop shell's own
/// ShellExecute (the shell runs unelevated), so VoltGet is never launched
/// with an administrator token by accident.
pub fn launch_as_user(exe: &Path, args: &str) -> Result<(), String> {
    let dir = exe.parent().map(|d| d.to_path_buf()).unwrap_or_default();
    if !is_elevated() {
        let (verb, file, params, cwd) = (wide("open"), wide(&exe.to_string_lossy()), wide(args), wide(&dir.to_string_lossy()));
        let rc = unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), params.as_ptr(), cwd.as_ptr(), SW_SHOWNORMAL) };
        return if rc as isize > 32 { Ok(()) } else { Err(format!("Windows could not start {} (error {})", exe.display(), rc as isize)) };
    }
    com::shell_execute_as_desktop_user(exe, args, &dir)
}

/// A shortcut: target, arguments, icon, and the AppUserModelID that ties the
/// window and its toasts to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutSpec {
    pub target: PathBuf,
    pub args: String,
    pub workdir: PathBuf,
    pub icon: PathBuf,
    pub description: String,
    pub aumid: String,
}

pub fn create_shortcut(lnk: &Path, s: &ShortcutSpec) -> Result<(), String> {
    com::create_shortcut(lnk, s)
}

/// A shortcut's target, for tests and the uninstaller's "is this ours".
pub fn shortcut_target(lnk: &Path) -> Option<PathBuf> {
    com::shortcut_target(lnk)
}

mod com {
    use std::mem::ManuallyDrop;
    use std::path::{Path, PathBuf};

    use windows::core::{Interface, BSTR, HSTRING, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{HWND, MAX_PATH};
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemAlloc, CoUninitialize, IDispatch, IPersistFile, IServiceProvider, CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, STGM_READ};
    use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_EMPTY, VT_I4, VT_LPWSTR};
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{
        IShellBrowser, IShellDispatch2, IShellFolderViewDual, IShellLinkW, IShellView, IShellWindows, SID_STopLevelBrowser, ShellLink, ShellWindows, CSIDL_DESKTOP,
        SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    /// COM for the current thread, released on drop if this call started it.
    struct Apartment(bool);

    impl Apartment {
        fn enter() -> Apartment {
            // S_OK / S_FALSE: ours to release. RPC_E_CHANGED_MODE: the
            // thread already has COM (multithreaded); use it as it is.
            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            Apartment(hr.is_ok())
        }
    }

    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    pub fn create_shortcut(lnk: &Path, s: &super::ShortcutSpec) -> Result<(), String> {
        let _com = Apartment::enter();
        let e = |what: &'static str| move |err: windows::core::Error| format!("shortcut {}: {what}: {err}", lnk.display());
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(e("create"))?;
            link.SetPath(&HSTRING::from(s.target.as_os_str())).map_err(e("target"))?;
            link.SetArguments(&HSTRING::from(s.args.as_str())).map_err(e("arguments"))?;
            link.SetWorkingDirectory(&HSTRING::from(s.workdir.as_os_str())).map_err(e("folder"))?;
            link.SetIconLocation(&HSTRING::from(s.icon.as_os_str()), 0).map_err(e("icon"))?;
            link.SetDescription(&HSTRING::from(s.description.as_str())).map_err(e("description"))?;
            // System.AppUserModel.ID, as a VT_LPWSTR: the string in COM task
            // memory and the PROPVARIANT cleared after, exactly as
            // InitPropVariantFromString / PropVariantClear do in C++. (A
            // Rust-owned buffer here corrupted the heap: found by
            // a_shortcut_carries_its_target_and_identity.)
            let store: IPropertyStore = link.cast().map_err(e("properties"))?;
            let id: Vec<u16> = s.aumid.encode_utf16().chain(std::iter::once(0)).collect();
            let mem = CoTaskMemAlloc(id.len() * 2) as *mut u16;
            if mem.is_null() {
                return Err(format!("shortcut {}: out of memory", lnk.display()));
            }
            std::ptr::copy_nonoverlapping(id.as_ptr(), mem, id.len());
            let mut pv = PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 { vt: VT_LPWSTR, wReserved1: 0, wReserved2: 0, wReserved3: 0, Anonymous: PROPVARIANT_0_0_0 { pwszVal: PWSTR(mem) } }),
                },
            };
            let set = store.SetValue(&PKEY_AppUserModel_ID, &pv);
            let _ = PropVariantClear(&mut pv);
            set.map_err(e("AppUserModelID"))?;
            store.Commit().map_err(e("properties"))?;
            if let Some(dir) = lnk.parent() {
                std::fs::create_dir_all(dir).map_err(|err| format!("shortcut folder {}: {err}", dir.display()))?;
            }
            let file: IPersistFile = link.cast().map_err(e("save"))?;
            file.Save(&HSTRING::from(lnk.as_os_str()), true).map_err(e("save"))?;
        }
        Ok(())
    }

    pub fn shortcut_target(lnk: &Path) -> Option<PathBuf> {
        let _com = Apartment::enter();
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
            let file: IPersistFile = link.cast().ok()?;
            file.Load(&HSTRING::from(lnk.as_os_str()), STGM_READ).ok()?;
            let mut buf = vec![0u16; MAX_PATH as usize * 4];
            link.GetPath(&mut buf, std::ptr::null_mut(), 0).ok()?;
            let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
            Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
        }
    }

    fn variant_i4(v: i32) -> VARIANT {
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 { vt: VT_I4, wReserved1: 0, wReserved2: 0, wReserved3: 0, Anonymous: VARIANT_0_0_0 { lVal: v } }),
            },
        }
    }

    fn variant_empty() -> VARIANT {
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 { vt: VT_EMPTY, wReserved1: 0, wReserved2: 0, wReserved3: 0, Anonymous: VARIANT_0_0_0 { lVal: 0 } }),
            },
        }
    }

    fn variant_bstr(s: &str) -> VARIANT {
        let mut v = variant_empty();
        unsafe {
            let inner = &mut *v.Anonymous.Anonymous;
            inner.vt = windows::Win32::System::Variant::VT_BSTR;
            inner.Anonymous.bstrVal = ManuallyDrop::new(BSTR::from(s));
        }
        v
    }

    /// The desktop shell's ShellExecute (Explorer runs as the signed-in user,
    /// unelevated): the documented way for an elevated process to start one
    /// that is not.
    pub fn shell_execute_as_desktop_user(exe: &Path, args: &str, dir: &Path) -> Result<(), String> {
        let _com = Apartment::enter();
        let e = |what: &'static str| move |err: windows::core::Error| format!("starting VoltGet through the desktop: {what}: {err}");
        unsafe {
            let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER).map_err(e("shell windows"))?;
            let mut hwnd = 0i32;
            let loc = variant_i4(CSIDL_DESKTOP as i32);
            let empty = variant_empty();
            let disp: IDispatch = windows.FindWindowSW(&loc, &empty, SWC_DESKTOP, &mut hwnd, SWFO_NEEDDISPATCH).map_err(e("desktop window"))?;
            let sp: IServiceProvider = disp.cast().map_err(e("service provider"))?;
            let browser: IShellBrowser = sp.QueryService(&SID_STopLevelBrowser).map_err(e("browser"))?;
            let view: IShellView = browser.QueryActiveShellView().map_err(e("view"))?;
            let bg: IDispatch = view.GetItemObject(SVGIO_BACKGROUND).map_err(e("view object"))?;
            let folder_view: IShellFolderViewDual = bg.cast().map_err(e("folder view"))?;
            let app: IDispatch = folder_view.Application().map_err(e("application"))?;
            let shell: IShellDispatch2 = app.cast().map_err(e("shell dispatch"))?;
            let show = variant_i4(SW_SHOWNORMAL.0);
            shell
                .ShellExecute(&BSTR::from(exe.to_string_lossy().as_ref()), &variant_bstr(args), &variant_bstr(&dir.to_string_lossy()), &variant_bstr("open"), &show)
                .map_err(e("execute"))?;
            let _ = (HWND::default(), PCWSTR::null());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_reports_every_folder() {
        let p = places().unwrap();
        assert!(p.user_programs.ends_with(r"AppData\Local\Programs"), "{}", p.user_programs.display());
        assert!(p.start_menu_common.to_string_lossy().contains("ProgramData"));
        assert_ne!(p.desktop_user, p.desktop_public);
    }

    #[test]
    fn a_shortcut_carries_its_target_and_identity() {
        let dir = crate::payload::tests::scratch("lnk");
        let lnk = dir.join("VoltGet.lnk");
        let target = dir.join("VoltGet.exe");
        std::fs::write(&target, b"MZ").unwrap();
        let spec = ShortcutSpec {
            target: target.clone(),
            args: String::new(),
            workdir: dir.clone(),
            icon: target.clone(),
            description: "VoltGet".into(),
            aumid: "com.voltget.desktop".into(),
        };
        create_shortcut(&lnk, &spec).unwrap();
        assert!(lnk.is_file());
        assert_eq!(shortcut_target(&lnk).map(|p| p.to_string_lossy().to_lowercase()), Some(target.to_string_lossy().to_lowercase()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn this_test_process_is_not_elevated_or_says_so() {
        // Recorded, not asserted either way: CI may run elevated.
        eprintln!("elevated: {}", is_elevated());
    }
}
