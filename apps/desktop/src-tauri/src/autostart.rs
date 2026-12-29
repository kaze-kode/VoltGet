// SPDX-License-Identifier: AGPL-3.0-only
//! Start with Windows: one per-user value, and nothing else.
//!
//! ```text
//! HKCU\Software\Microsoft\Windows\CurrentVersion\Run
//!     VoltGet = "C:\...\VoltGet.exe" --startup
//! ```
//!
//! Per-user, so no administrator rights; no scheduled task, no service, no
//! HKLM. The value *is* the setting: VoltGet keeps no copy of "autostart is
//! on" that could disagree with what Windows will actually do at sign-in.
//!
//! Windows keeps its own switch beside it, under `Explorer\StartupApproved\Run`
//! — the one Task Manager's Startup apps page flips. VoltGet reads it to say
//! honestly when Windows has the entry turned off, and removes it with the
//! entry so nothing is left behind. Those two values are all the persistent
//! startup state there is, and all an uninstaller has to remove.
//!
//! **Never a build folder.** A registration outlives the process that wrote
//! it, so a development build, or any executable under a Cargo `target`
//! folder or the temp folder, refuses to register itself: sign-in would
//! otherwise launch whatever happens to be at that path next week. A
//! development build can be allowed to for QA with
//! `VOLTGET_DEV_AUTOSTART=1`, and the QA run removes it afterwards.
//!
//! **`--startup`** is the one argument that marks a sign-in launch. It is
//! matched exactly, as a whole argument, and means only "you were started by
//! Windows": no URL or path is ever read as it, and it is never read out of
//! one.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::bridge::BridgeError;

/// The argument the Run value passes.
pub const STARTUP: &str = "--startup";

/// The Run value's name.
pub const VALUE: &str = "VoltGet";

/// Where Windows reads per-user sign-in launches.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Where Windows records whether the user turned a Run entry off.
pub const APPROVED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// Whether a launch was Windows starting VoltGet at sign-in.
pub fn is_startup<S: AsRef<str>>(args: &[S]) -> bool {
    args.iter().any(|a| a.as_ref() == STARTUP)
}

/// The Run value for an executable.
pub fn command_line(exe: &Path) -> String {
    format!("\"{}\" {STARTUP}", exe.display())
}

/// The executable a Run value launches, if it is one VoltGet could have
/// written: a quoted path followed by `--startup`. Anything else is not ours
/// to interpret.
pub fn target_of(command: &str) -> Option<PathBuf> {
    let rest = command.trim().strip_prefix('"')?;
    let (path, tail) = rest.split_once('"')?;
    (tail.trim() == STARTUP && !path.is_empty()).then(|| PathBuf::from(path))
}

/// Why an executable may not be registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// A development build: its path is a build folder, not an installation.
    DevelopmentBuild,
    /// Under a Cargo `target` folder or the temp folder.
    TemporaryLocation,
    /// Not an absolute path, or one no command line could quote.
    UnusablePath,
}

/// Whether this executable may be written into the user's sign-in launches.
///
/// `dev_allowed` is the explicit QA switch; `temp` is the temp folder. Both
/// are parameters so the rule itself is a pure function.
pub fn registrable(exe: &Path, debug_build: bool, dev_allowed: bool, temp: &Path) -> Result<(), Refusal> {
    if debug_build && !dev_allowed {
        return Err(Refusal::DevelopmentBuild);
    }
    let text = exe.to_string_lossy();
    if !exe.is_absolute() || text.contains('"') {
        return Err(Refusal::UnusablePath);
    }
    if dev_allowed {
        return Ok(());
    }
    let lower = text.to_ascii_lowercase().replace('/', "\\");
    let in_build = ["\\target\\debug\\", "\\target\\release\\"].iter().any(|p| lower.contains(p));
    let temp = temp.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
    let in_temp = !temp.is_empty() && lower.starts_with(temp.trim_end_matches('\\'));
    if in_build || in_temp {
        return Err(Refusal::TemporaryLocation);
    }
    Ok(())
}

/// How the main window starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// On screen, in front: an ordinary launch.
    Shown,
    /// In the notification area only: a sign-in launch set to start quietly,
    /// or the browser's native host starting VoltGet for a download.
    Hidden,
}

/// The first launch's window, from its arguments and the one preference.
/// A manual launch is always shown, whatever the startup preference says.
pub fn start_mode<S: AsRef<str>>(args: &[S], start_minimized: bool) -> Start {
    let from_browser = args.iter().any(|a| a.as_ref() == crate::tray::FROM_BROWSER);
    if from_browser || (is_startup(args) && start_minimized) {
        Start::Hidden
    } else {
        Start::Shown
    }
}

/// Whether a second launch, handed to the running instance, brings its
/// window forward. Windows starting VoltGet at sign-in while the user
/// already opened it, or the browser's host, should not.
pub fn second_launch_shows<S: AsRef<str>>(args: &[S]) -> bool {
    !is_startup(args) && !args.iter().any(|a| a.as_ref() == crate::tray::FROM_BROWSER)
}

/// Where the two values live. The real one is the registry; tests use a map.
pub trait Store {
    fn run_value(&self) -> Option<String>;
    fn set_run_value(&self, command: &str) -> Result<(), String>;
    fn delete_run_value(&self) -> Result<(), String>;
    /// `Some(false)` when Windows has the entry turned off (Task Manager).
    fn approved(&self) -> Option<bool>;
    fn delete_approved(&self) -> Result<(), String>;
}

/// What the Options page shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    /// VoltGet is registered to start at sign-in.
    pub enabled: bool,
    /// This executable could register itself; if not, `refusal` says why.
    pub available: bool,
    pub refusal: Option<Refusal>,
    /// Registered, but Windows has it turned off in Startup apps.
    pub blocked: bool,
    /// Registered for a different executable than this one.
    pub stale: bool,
}

pub fn status(store: &dyn Store, exe: &Path, allowed: Result<(), Refusal>) -> Status {
    let registered = store.run_value();
    let target = registered.as_deref().and_then(target_of);
    Status {
        enabled: registered.is_some(),
        available: allowed.is_ok(),
        refusal: allowed.err(),
        blocked: registered.is_some() && store.approved() == Some(false),
        stale: registered.is_some() && target.as_deref() != Some(exe),
    }
}

/// Turn starting at sign-in on or off.
///
/// On writes the value for this executable and clears any Task Manager "off"
/// beside it — the user has just asked, here, for it to be on. Off removes
/// both at once; nothing waits for a restart.
pub fn set(store: &dyn Store, exe: &Path, allowed: Result<(), Refusal>, on: bool) -> Result<(), String> {
    if on {
        if let Err(refusal) = allowed {
            return Err(format!("this copy of VoltGet cannot start with Windows ({refusal:?})"));
        }
        store.set_run_value(&command_line(exe))?;
        store.delete_approved()
    } else {
        store.delete_run_value()?;
        store.delete_approved()
    }
}

/// At every launch: a registration for another copy of VoltGet (moved,
/// updated into a new folder) is pointed at this one, when this one may be
/// registered. A registration is never created here — only the user turns
/// it on.
pub fn repair(store: &dyn Store, exe: &Path, allowed: Result<(), Refusal>) -> bool {
    let Some(registered) = store.run_value() else { return false };
    if allowed.is_err() || target_of(&registered).as_deref() == Some(exe) {
        return false;
    }
    store.set_run_value(&command_line(exe)).is_ok()
}

// ── the real thing ───────────────────────────────────────────────────────────

/// This process's executable and whether it may register itself.
fn this_exe() -> (PathBuf, Result<(), Refusal>) {
    let exe = std::env::current_exe().unwrap_or_default();
    let dev_allowed = cfg!(debug_assertions) && std::env::var_os("VOLTGET_DEV_AUTOSTART").is_some();
    let allowed = registrable(&exe, cfg!(debug_assertions), dev_allowed, &std::env::temp_dir());
    (exe, allowed)
}

/// The user's registry.
pub struct Registry {
    run_key: String,
    approved_key: String,
}

impl Registry {
    pub fn user() -> Self {
        Self::at(RUN_KEY, APPROVED_KEY)
    }

    /// The same two values under other keys: for tests, which must never
    /// touch the real Run key.
    pub fn at(run_key: &str, approved_key: &str) -> Self {
        Self { run_key: run_key.to_string(), approved_key: approved_key.to_string() }
    }
}

impl Store for Registry {
    fn run_value(&self) -> Option<String> {
        reg::get_string(&self.run_key, VALUE)
    }
    fn set_run_value(&self, command: &str) -> Result<(), String> {
        reg::set_string(&self.run_key, VALUE, command)
    }
    fn delete_run_value(&self) -> Result<(), String> {
        reg::delete_value(&self.run_key, VALUE)
    }
    fn approved(&self) -> Option<bool> {
        // Twelve bytes; an even first byte is on, an odd one off.
        reg::get_binary(&self.approved_key, VALUE).and_then(|b| b.first().map(|f| f % 2 == 0))
    }
    fn delete_approved(&self) -> Result<(), String> {
        reg::delete_value(&self.approved_key, VALUE)
    }
}

/// Called once at startup: keep an existing registration pointing here.
pub fn repair_at_launch() {
    let (exe, allowed) = this_exe();
    if repair(&Registry::user(), &exe, allowed) {
        tracing::info!(exe = %exe.display(), "startup registration now points at this copy of VoltGet");
    }
}

#[tauri::command]
pub async fn autostart_get() -> Status {
    let (exe, allowed) = this_exe();
    status(&Registry::user(), &exe, allowed)
}

#[tauri::command]
pub async fn autostart_set(enabled: bool) -> Result<Status, BridgeError> {
    let (exe, allowed) = this_exe();
    let store = Registry::user();
    set(&store, &exe, allowed, enabled).map_err(|message| BridgeError { kind: "autostart", message })?;
    Ok(status(&store, &exe, allowed))
}

#[cfg(windows)]
mod reg {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegGetValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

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
            let rc = RegSetValueExW(
                hkey,
                name_w.as_ptr(),
                0,
                REG_SZ,
                value_w.as_ptr() as *const u8,
                (value_w.len() * 2) as u32,
            );
            RegCloseKey(hkey);
            if rc != ERROR_SUCCESS {
                return Err(format!("writing HKCU\\{key}\\{name}: error {rc}"));
            }
        }
        Ok(())
    }

    fn get(key: &str, name: &str, kind: u32) -> Option<Vec<u8>> {
        let (key_w, name_w) = (wide(key), wide(name));
        let mut buf = vec![0u8; 8192];
        let mut len = buf.len() as u32;
        // SAFETY: buffer and length describe the same allocation.
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key_w.as_ptr(),
                name_w.as_ptr(),
                kind,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut _,
                &mut len,
            )
        };
        (rc == ERROR_SUCCESS).then(|| {
            buf.truncate(len as usize);
            buf
        })
    }

    pub fn get_string(key: &str, name: &str) -> Option<String> {
        let bytes = get(key, name, RRF_RT_REG_SZ)?;
        let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let end = units.iter().position(|u| *u == 0).unwrap_or(units.len());
        Some(String::from_utf16_lossy(&units[..end]))
    }

    pub fn get_binary(key: &str, name: &str) -> Option<Vec<u8>> {
        get(key, name, RRF_RT_REG_BINARY)
    }

    pub fn delete_value(key: &str, name: &str) -> Result<(), String> {
        let (key_w, name_w) = (wide(key), wide(name));
        // SAFETY: NUL-terminated key path and value name under HKCU.
        let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key_w.as_ptr(), name_w.as_ptr()) };
        if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
            return Err(format!("removing HKCU\\{key}\\{name}: error {rc}"));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod reg {
    pub fn set_string(_key: &str, _name: &str, _value: &str) -> Result<(), String> {
        Err("starting with the system is implemented for Windows only".into())
    }
    pub fn get_string(_key: &str, _name: &str) -> Option<String> {
        None
    }
    pub fn get_binary(_key: &str, _name: &str) -> Option<Vec<u8>> {
        None
    }
    pub fn delete_value(_key: &str, _name: &str) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Memory {
        run: RefCell<Option<String>>,
        approved: RefCell<Option<bool>>,
    }

    impl Store for Memory {
        fn run_value(&self) -> Option<String> {
            self.run.borrow().clone()
        }
        fn set_run_value(&self, command: &str) -> Result<(), String> {
            *self.run.borrow_mut() = Some(command.to_string());
            Ok(())
        }
        fn delete_run_value(&self) -> Result<(), String> {
            *self.run.borrow_mut() = None;
            Ok(())
        }
        fn approved(&self) -> Option<bool> {
            *self.approved.borrow()
        }
        fn delete_approved(&self) -> Result<(), String> {
            *self.approved.borrow_mut() = None;
            Ok(())
        }
    }

    const EXE: &str = r"C:\Program Files\VoltGet\VoltGet.exe";
    fn exe() -> PathBuf {
        PathBuf::from(EXE)
    }
    fn temp() -> PathBuf {
        PathBuf::from(r"C:\Users\u\AppData\Local\Temp")
    }

    #[test]
    fn off_until_the_user_turns_it_on() {
        let store = Memory::default();
        let s = status(&store, &exe(), Ok(()));
        assert!(!s.enabled && s.available && !s.blocked && !s.stale);
        // Launching, even repeatedly, never registers anything.
        assert!(!repair(&store, &exe(), Ok(())));
        assert_eq!(store.run_value(), None);
    }

    #[test]
    fn on_off_on_writes_and_removes_exactly_one_value() {
        let store = Memory::default();
        set(&store, &exe(), Ok(()), true).unwrap();
        assert_eq!(store.run_value().as_deref(), Some(r#""C:\Program Files\VoltGet\VoltGet.exe" --startup"#));
        assert!(status(&store, &exe(), Ok(())).enabled);

        set(&store, &exe(), Ok(()), false).unwrap();
        assert_eq!(store.run_value(), None);
        assert!(!status(&store, &exe(), Ok(())).enabled);

        set(&store, &exe(), Ok(()), true).unwrap();
        assert!(status(&store, &exe(), Ok(())).enabled);
    }

    #[test]
    fn turning_off_also_removes_windows_own_switch_for_it() {
        let store = Memory::default();
        set(&store, &exe(), Ok(()), true).unwrap();
        *store.approved.borrow_mut() = Some(false);
        assert!(status(&store, &exe(), Ok(())).blocked);
        set(&store, &exe(), Ok(()), false).unwrap();
        assert_eq!(store.approved(), None);
    }

    #[test]
    fn turning_it_on_here_overrides_an_earlier_task_manager_off() {
        let store = Memory::default();
        *store.approved.borrow_mut() = Some(false);
        set(&store, &exe(), Ok(()), true).unwrap();
        assert!(!status(&store, &exe(), Ok(())).blocked);
    }

    #[test]
    fn a_copy_that_may_not_register_is_refused_and_writes_nothing() {
        let store = Memory::default();
        let err = set(&store, &exe(), Err(Refusal::DevelopmentBuild), true).unwrap_err();
        assert!(err.contains("DevelopmentBuild"), "{err}");
        assert_eq!(store.run_value(), None);
        // Turning it off is always allowed.
        set(&store, &exe(), Err(Refusal::DevelopmentBuild), false).unwrap();
    }

    #[test]
    fn build_and_temp_folders_are_never_registered() {
        let t = temp();
        assert_eq!(registrable(&exe(), false, false, &t), Ok(()));
        assert_eq!(
            registrable(Path::new(r"C:\Users\u\VoltGet\apps\desktop\src-tauri\target\release\VoltGet.exe"), false, false, &t),
            Err(Refusal::TemporaryLocation)
        );
        assert_eq!(
            registrable(Path::new(r"C:\Users\u\AppData\Local\Temp\claude\x\VoltGet.exe"), false, false, &t),
            Err(Refusal::TemporaryLocation)
        );
        assert_eq!(registrable(&exe(), true, false, &t), Err(Refusal::DevelopmentBuild));
        assert_eq!(registrable(Path::new("VoltGet.exe"), false, false, &t), Err(Refusal::UnusablePath));
        // The explicit QA switch, and only it, lets a development build register.
        assert_eq!(
            registrable(Path::new(r"C:\src\target\debug\VoltGet.exe"), true, true, &t),
            Ok(())
        );
    }

    #[test]
    fn only_a_value_voltget_could_have_written_is_read_as_a_target() {
        assert_eq!(target_of(&command_line(&exe())), Some(exe()));
        assert_eq!(target_of(r#""C:\a b\VoltGet.exe"   --startup "#), Some(PathBuf::from(r"C:\a b\VoltGet.exe")));
        assert_eq!(target_of(r"C:\VoltGet.exe --startup"), None);
        assert_eq!(target_of(r#""C:\VoltGet.exe" --startup https://x"#), None);
        assert_eq!(target_of(r#""C:\VoltGet.exe""#), None);
        assert_eq!(target_of(r#""" --startup"#), None);
        assert_eq!(target_of("garbage"), None);
    }

    #[test]
    fn a_registration_for_another_copy_is_stale_and_repaired_when_allowed() {
        let store = Memory::default();
        store.set_run_value(r#""D:\Old\VoltGet.exe" --startup"#).unwrap();
        assert!(status(&store, &exe(), Ok(())).stale);
        // A copy that may not register leaves someone else's value alone.
        assert!(!repair(&store, &exe(), Err(Refusal::DevelopmentBuild)));
        assert!(store.run_value().unwrap().contains(r"D:\Old"));
        assert!(repair(&store, &exe(), Ok(())));
        assert_eq!(store.run_value(), Some(command_line(&exe())));
        assert!(!status(&store, &exe(), Ok(())).stale);
        // Something that is not ours at all is stale too, and replaced.
        store.set_run_value("rundll32 evil.dll").unwrap();
        assert!(status(&store, &exe(), Ok(())).stale);
        assert!(repair(&store, &exe(), Ok(())));
        assert_eq!(store.run_value(), Some(command_line(&exe())));
    }

    #[test]
    fn startup_is_one_exact_argument() {
        assert!(is_startup(&[EXE, "--startup"]));
        assert!(!is_startup(&[EXE]));
        assert!(!is_startup(&[EXE, "--startup=1"]));
        assert!(!is_startup(&[EXE, "--STARTUP"]));
        assert!(!is_startup(&[EXE, "https://example.com/--startup"]));
        assert!(!is_startup(&[EXE, "\"--startup\" "]));
        // And the link router does not mistake it for anything.
        assert_eq!(crate::launch::launched_from_args(&[EXE, "--startup"]), crate::launch::Launched::Nothing);
    }

    #[test]
    fn how_the_window_starts() {
        // A manual launch is shown, whatever the startup preference says.
        assert_eq!(start_mode(&[EXE], true), Start::Shown);
        assert_eq!(start_mode(&[EXE], false), Start::Shown);
        // A sign-in launch: quietly, unless the user asked for the window.
        assert_eq!(start_mode(&[EXE, STARTUP], true), Start::Hidden);
        assert_eq!(start_mode(&[EXE, STARTUP], false), Start::Shown);
        // The browser's host always starts in the tray.
        assert_eq!(start_mode(&[EXE, crate::tray::FROM_BROWSER], false), Start::Hidden);
    }

    #[test]
    fn a_second_launch_at_sign_in_does_not_bring_the_window_forward() {
        assert!(second_launch_shows(&[EXE]));
        assert!(second_launch_shows(&[EXE, "https://example.com/a.zip"]));
        assert!(!second_launch_shows(&[EXE, STARTUP]));
        assert!(!second_launch_shows(&[EXE, crate::tray::FROM_BROWSER]));
    }

    /// A sign-in launch leaves the main window hidden, and a hidden window
    /// must not be created focused: WebView2 would pull focus into it, and
    /// with the foreground rights a launch from Explorer carries, an
    /// invisible window would take the keyboard from whatever the user is
    /// doing. Every path that shows the window focuses it explicitly.
    #[test]
    fn the_main_window_is_created_hidden_and_unfocused() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let main = conf["app"]["windows"]
            .as_array()
            .and_then(|w| w.iter().find(|w| w["label"] == "main"))
            .expect("tauri.conf.json declares the main window");
        assert_eq!(main["visible"], false);
        assert_eq!(main["focus"], false);
    }

    /// What the app writes, the uninstaller removes: the same key paths and
    /// value name, not a copy of them that could drift.
    #[test]
    fn the_uninstaller_removes_both_values_the_app_can_write() {
        let hooks = include_str!("../installer/hooks.nsh");
        for key in [RUN_KEY, APPROVED_KEY] {
            let line = format!(r#"DeleteRegValue HKCU "{key}" "{VALUE}""#);
            assert!(hooks.contains(&line), "installer/hooks.nsh does not remove {key}\\{VALUE}");
        }
    }

    /// The Win32 store, against a scratch key that is removed afterwards —
    /// never the real Run key.
    #[cfg(windows)]
    #[test]
    fn the_registry_store_round_trips_under_a_scratch_key() {
        let scratch = Scratch(format!(r"Software\VoltGet-test-autostart-{}", std::process::id()));
        let run = format!(r"{}\Run", scratch.0);
        let approved = format!(r"{}\Approved", scratch.0);
        let store = Registry::at(&run, &approved);
        assert_eq!(store.run_value(), None);
        set(&store, &exe(), Ok(()), true).unwrap();
        assert_eq!(store.run_value(), Some(command_line(&exe())));
        assert_eq!(store.approved(), None);
        set(&store, &exe(), Ok(()), false).unwrap();
        assert_eq!(store.run_value(), None);
        // Removing what is not there is not an error.
        store.delete_run_value().unwrap();
        store.delete_approved().unwrap();
    }

    /// The scratch key, removed when the test ends — passing or not.
    #[cfg(windows)]
    struct Scratch(String);

    #[cfg(windows)]
    impl Drop for Scratch {
        fn drop(&mut self) {
            use windows_sys::Win32::System::Registry::{RegDeleteTreeW, HKEY_CURRENT_USER};
            let w: Vec<u16> = self.0.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: NUL-terminated path under HKCU, created by this test.
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, w.as_ptr()) };
        }
    }
}
