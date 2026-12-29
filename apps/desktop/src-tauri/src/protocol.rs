// SPDX-License-Identifier: AGPL-3.0-only
//! Windows shell integration: magnet links and `.torrent` files.
//!
//! VoltGet registers itself as *able* to open both, per user, and nothing
//! more:
//!
//! ```text
//! HKCU\Software\Classes\VoltGet.Magnet                 URL Protocol, icon,
//!     shell\open\command = "C:\...\VoltGet.exe" --magnet "%1"
//! HKCU\Software\Classes\VoltGet.Torrent                icon,
//!     shell\open\command = "C:\...\VoltGet.exe" --torrent-file "%1"
//! HKCU\Software\Classes\.torrent\OpenWithProgids       VoltGet.Torrent
//! HKCU\Software\VoltGet\Capabilities                   name, description,
//!     URLAssociations\magnet   = VoltGet.Magnet
//!     FileAssociations\.torrent = VoltGet.Torrent
//! HKCU\Software\RegisteredApplications                 VoltGet = Software\VoltGet\Capabilities
//! ```
//!
//! That puts VoltGet in Windows' *Open with* list for `.torrent` files and in
//! Settings → Default apps for both. **Which app is the default is the
//! user's choice, made in Windows**: since Windows 8 the choice is kept in a
//! hash-protected `UserChoice` key that no app may write, and VoltGet does
//! not try. It never writes the shared `Software\Classes\magnet` or
//! `.torrent` keys either — on most machines another app owns them. The
//! Options page reads what Windows would actually do (`AssocQueryString`)
//! and says so, and opens Default apps for the user to choose.
//!
//! No administrator rights, nothing under HKLM. Like autostart, a
//! development build or a copy under a build or temp folder refuses to
//! register itself (`VOLTGET_DEV_SHELL_REGISTER=1` allows a development build
//! for QA, which removes it afterwards).
//!
//! The commands are fixed text around one quoted executable path and
//! Windows' own `"%1"`. What Windows substitutes there is read back by
//! `launch` as data — one argument after one flag, or nothing — and never
//! reaches a shell.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::autostart::{registrable, Refusal};
use crate::bridge::BridgeError;

/// The flag a magnet link arrives behind.
pub const MAGNET_FLAG: &str = "--magnet";
/// The flag a `.torrent` file's path arrives behind.
pub const TORRENT_FLAG: &str = "--torrent-file";
/// VoltGet's name in `RegisteredApplications` and Default apps.
pub const APP_NAME: &str = "VoltGet";
/// Per-user classes: where ProgIDs live.
pub const CLASSES_KEY: &str = r"Software\Classes";
/// What VoltGet can open, for Default apps.
pub const CAPABILITIES_KEY: &str = r"Software\VoltGet\Capabilities";
/// The list Default apps reads applications from.
pub const REGISTERED_APPS_KEY: &str = r"Software\RegisteredApplications";
/// Settings → Default apps, opened on VoltGet's own page.
pub const DEFAULT_APPS_URI: &str = "ms-settings:defaultapps?registeredAppUser=VoltGet";

/// Something Windows can hand to VoltGet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Association {
    /// `magnet:` links.
    Magnet,
    /// `.torrent` files.
    Torrent,
}

impl Association {
    pub const ALL: [Self; 2] = [Self::Magnet, Self::Torrent];

    /// VoltGet's own ProgID: the only class key it ever writes.
    pub const fn prog_id(self) -> &'static str {
        match self {
            Self::Magnet => "VoltGet.Magnet",
            Self::Torrent => "VoltGet.Torrent",
        }
    }

    pub const fn flag(self) -> &'static str {
        match self {
            Self::Magnet => MAGNET_FLAG,
            Self::Torrent => TORRENT_FLAG,
        }
    }

    /// The URL scheme or file extension.
    pub const fn target(self) -> &'static str {
        match self {
            Self::Magnet => "magnet",
            Self::Torrent => ".torrent",
        }
    }

    pub const fn is_protocol(self) -> bool {
        matches!(self, Self::Magnet)
    }

    /// Where in `Capabilities` this association is declared.
    pub const fn capability_group(self) -> &'static str {
        match self {
            Self::Magnet => "URLAssociations",
            Self::Torrent => "FileAssociations",
        }
    }

    /// Shown by Windows next to the file or link type.
    const fn type_name(self) -> &'static str {
        match self {
            Self::Magnet => "VoltGet magnet link",
            Self::Torrent => "VoltGet torrent file",
        }
    }

    pub fn prog_id_key(self) -> String {
        format!(r"{CLASSES_KEY}\{}", self.prog_id())
    }

    pub fn command_key(self) -> String {
        format!(r"{}\shell\open\command", self.prog_id_key())
    }

    pub fn capability_key(self) -> String {
        format!(r"{CAPABILITIES_KEY}\{}", self.capability_group())
    }

    /// Where an extension lists the apps that can open it, beside the
    /// default. Protocols have no such list.
    pub fn open_with_key(self) -> Option<String> {
        match self {
            Self::Magnet => None,
            Self::Torrent => Some(format!(r"{CLASSES_KEY}\{}\OpenWithProgids", self.target())),
        }
    }
}

/// The command Windows runs. The path is quoted whole; `%1` is quoted by
/// the command so Windows substitutes one argument.
pub fn open_command(exe: &Path, a: Association) -> String {
    format!("\"{}\" {} \"%1\"", exe.display(), a.flag())
}

/// The executable a command launches, if it is one VoltGet could have
/// written for that association. Anything else is not ours to interpret.
pub fn target_of(command: &str, a: Association) -> Option<PathBuf> {
    let rest = command.trim().strip_prefix('"')?;
    let (path, tail) = rest.split_once('"')?;
    (tail.trim() == format!("{} \"%1\"", a.flag()) && !path.is_empty()).then(|| PathBuf::from(path))
}

/// One registry value VoltGet writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value {
    /// Under HKCU.
    pub key: String,
    /// Empty for the key's default value.
    pub name: String,
    pub data: String,
}

fn value(key: impl Into<String>, name: impl Into<String>, data: impl Into<String>) -> Value {
    Value { key: key.into(), name: name.into(), data: data.into() }
}

/// Everything registering one association writes. Nothing outside VoltGet's
/// own ProgID, its own capabilities and its own named values.
pub fn values(exe: &Path, a: Association) -> Vec<Value> {
    let mut v = vec![value(a.prog_id_key(), "", a.type_name())];
    if a.is_protocol() {
        v.push(value(a.prog_id_key(), "URL Protocol", ""));
    }
    v.push(value(format!(r"{}\DefaultIcon", a.prog_id_key()), "", format!("\"{}\",0", exe.display())));
    v.push(value(a.command_key(), "", open_command(exe, a)));
    v.push(value(CAPABILITIES_KEY, "ApplicationName", APP_NAME));
    v.push(value(CAPABILITIES_KEY, "ApplicationDescription", "VoltGet download manager"));
    v.push(value(a.capability_key(), a.target(), a.prog_id()));
    v.push(value(REGISTERED_APPS_KEY, APP_NAME, CAPABILITIES_KEY));
    if let Some(key) = a.open_with_key() {
        v.push(value(key, a.prog_id(), ""));
    }
    v
}

/// Where registration state is kept: the user's registry, or a stand-in.
pub trait Store {
    fn get(&self, key: &str, name: &str) -> Option<String>;
    fn set(&self, key: &str, name: &str, data: &str) -> Result<(), String>;
    fn delete_value(&self, key: &str, name: &str) -> Result<(), String>;
    fn delete_tree(&self, key: &str) -> Result<(), String>;
    /// The ProgID Windows would use for this association today.
    fn effective_prog_id(&self, a: Association) -> Option<String>;
    /// Tell the shell something changed.
    fn changed(&self) {}
}

/// How far VoltGet is registered for one association.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    NotRegistered,
    /// Registered, complete, and for this executable.
    Registered,
    /// Something of VoltGet's is there, but incomplete or for another copy
    /// (moved, uninstalled, a development build).
    Stale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssociationStatus {
    pub association: Association,
    pub state: State,
    /// Windows opens these with VoltGet today. Registered but not default
    /// means the user has another app, or has not chosen yet.
    pub default: bool,
}

/// What the Options page shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    /// This executable may register itself; if not, `refusal` says why.
    pub available: bool,
    pub refusal: Option<Refusal>,
    pub magnet: AssociationStatus,
    pub torrent: AssociationStatus,
}

pub fn state_of(store: &dyn Store, exe: &Path, a: Association) -> State {
    let command = store.get(&a.command_key(), "");
    let declared = store.get(&a.capability_key(), a.target());
    if command.is_none() && declared.as_deref() != Some(a.prog_id()) {
        return State::NotRegistered;
    }
    let complete = values(exe, a).iter().all(|v| store.get(&v.key, &v.name).as_deref() == Some(v.data.as_str()));
    if complete {
        State::Registered
    } else {
        State::Stale
    }
}

pub fn association_status(store: &dyn Store, exe: &Path, a: Association) -> AssociationStatus {
    let state = state_of(store, exe, a);
    let default = state != State::NotRegistered && store.effective_prog_id(a).as_deref() == Some(a.prog_id());
    AssociationStatus { association: a, state, default }
}

pub fn status(store: &dyn Store, exe: &Path, allowed: Result<(), Refusal>) -> Status {
    Status {
        available: allowed.is_ok(),
        refusal: allowed.err(),
        magnet: association_status(store, exe, Association::Magnet),
        torrent: association_status(store, exe, Association::Torrent),
    }
}

/// Register or unregister one association.
///
/// On writes VoltGet's values for this executable (the same values again is
/// a no-op). Off removes only VoltGet's: its ProgID, its declaration and its
/// Open-with entry; the shared capabilities go when nothing is left in them.
/// Whatever Windows' default is, it is left alone — a default that named
/// VoltGet's removed ProgID makes Windows ask again.
pub fn set(store: &dyn Store, exe: &Path, allowed: Result<(), Refusal>, a: Association, on: bool) -> Result<(), String> {
    if on {
        if let Err(refusal) = allowed {
            return Err(format!("this copy of VoltGet cannot register with Windows ({refusal:?})"));
        }
        for v in values(exe, a) {
            store.set(&v.key, &v.name, &v.data)?;
        }
    } else {
        store.delete_tree(&a.prog_id_key())?;
        store.delete_value(&a.capability_key(), a.target())?;
        if let Some(key) = a.open_with_key() {
            store.delete_value(&key, a.prog_id())?;
        }
        let others = Association::ALL.iter().any(|o| *o != a && store.get(&o.capability_key(), o.target()).is_some());
        if !others {
            store.delete_tree(CAPABILITIES_KEY)?;
            store.delete_value(REGISTERED_APPS_KEY, APP_NAME)?;
        }
    }
    store.changed();
    Ok(())
}

/// Point an existing, stale registration at this executable. Never creates
/// one — only the user does — and never runs for a copy that may not
/// register.
pub fn repair(store: &dyn Store, exe: &Path, allowed: Result<(), Refusal>, a: Association) -> Result<bool, String> {
    if allowed.is_err() || state_of(store, exe, a) != State::Stale {
        return Ok(false);
    }
    set(store, exe, allowed, a, true)?;
    Ok(true)
}

// ── the real thing ───────────────────────────────────────────────────────────

fn this_exe() -> (PathBuf, Result<(), Refusal>) {
    let exe = std::env::current_exe().unwrap_or_default();
    let dev_allowed = cfg!(debug_assertions) && std::env::var_os("VOLTGET_DEV_SHELL_REGISTER").is_some();
    let allowed = registrable(&exe, cfg!(debug_assertions), dev_allowed, &std::env::temp_dir());
    (exe, allowed)
}

/// The user's registry, or the same layout under a scratch key for tests.
pub struct Registry {
    prefix: Option<String>,
}

impl Registry {
    pub fn user() -> Self {
        Self { prefix: None }
    }

    /// Every key under `prefix` instead of directly under HKCU. Windows'
    /// own answer about defaults is not asked for; there is none there.
    pub fn under(prefix: &str) -> Self {
        Self { prefix: Some(prefix.to_string()) }
    }

    fn path(&self, key: &str) -> String {
        match &self.prefix {
            Some(p) => format!(r"{p}\{key}"),
            None => key.to_string(),
        }
    }
}

impl Store for Registry {
    fn get(&self, key: &str, name: &str) -> Option<String> {
        crate::hkcu::get_string(&self.path(key), name)
    }
    fn set(&self, key: &str, name: &str, data: &str) -> Result<(), String> {
        crate::hkcu::set_string(&self.path(key), name, data)
    }
    fn delete_value(&self, key: &str, name: &str) -> Result<(), String> {
        crate::hkcu::delete_value(&self.path(key), name)
    }
    fn delete_tree(&self, key: &str) -> Result<(), String> {
        crate::hkcu::delete_tree(&self.path(key))
    }
    fn effective_prog_id(&self, a: Association) -> Option<String> {
        match self.prefix {
            Some(_) => None,
            None => crate::hkcu::effective_prog_id(a.target(), a.is_protocol()),
        }
    }
    fn changed(&self) {
        if self.prefix.is_none() {
            crate::hkcu::associations_changed();
        }
    }
}

/// Called once at startup: registrations for another copy of VoltGet
/// (moved, updated into a new folder) are pointed at this one when it may be
/// registered.
pub fn repair_at_launch() {
    let (exe, allowed) = this_exe();
    let store = Registry::user();
    for a in Association::ALL {
        match repair(&store, &exe, allowed, a) {
            Ok(true) => tracing::info!(association = ?a, "shell registration now points at this copy of VoltGet"),
            Ok(false) => {}
            Err(e) => tracing::warn!(association = ?a, error = %e, "could not repair a shell registration"),
        }
    }
}

fn failed(message: String) -> BridgeError {
    BridgeError { kind: "windows_integration", message }
}

#[tauri::command]
pub async fn windows_integration_get() -> Status {
    let (exe, allowed) = this_exe();
    status(&Registry::user(), &exe, allowed)
}

#[tauri::command]
pub async fn windows_integration_set(association: Association, enabled: bool) -> Result<Status, BridgeError> {
    let (exe, allowed) = this_exe();
    let store = Registry::user();
    set(&store, &exe, allowed, association, enabled).map_err(failed)?;
    Ok(status(&store, &exe, allowed))
}

#[tauri::command]
pub async fn windows_integration_repair(association: Association) -> Result<Status, BridgeError> {
    let (exe, allowed) = this_exe();
    let store = Registry::user();
    if let Err(refusal) = allowed {
        return Err(failed(format!("this copy of VoltGet cannot register with Windows ({refusal:?})")));
    }
    repair(&store, &exe, allowed, association).map_err(failed)?;
    Ok(status(&store, &exe, allowed))
}

/// Settings → Default apps, where the user makes VoltGet the default.
#[tauri::command]
pub async fn windows_integration_open_defaults() -> bool {
    crate::hkcu::open_uri(DEFAULT_APPS_URI)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    const EXE: &str = r"C:\Program Files\VoltGet\VoltGet.exe";

    fn exe() -> PathBuf {
        PathBuf::from(EXE)
    }

    /// A registry in memory, with an answer about defaults.
    #[derive(Default)]
    struct Memory {
        values: RefCell<BTreeMap<(String, String), String>>,
        defaults: RefCell<BTreeMap<&'static str, String>>,
    }

    impl Store for Memory {
        fn get(&self, key: &str, name: &str) -> Option<String> {
            self.values.borrow().get(&(key.to_string(), name.to_string())).cloned()
        }
        fn set(&self, key: &str, name: &str, data: &str) -> Result<(), String> {
            self.values.borrow_mut().insert((key.to_string(), name.to_string()), data.to_string());
            Ok(())
        }
        fn delete_value(&self, key: &str, name: &str) -> Result<(), String> {
            self.values.borrow_mut().remove(&(key.to_string(), name.to_string()));
            Ok(())
        }
        fn delete_tree(&self, key: &str) -> Result<(), String> {
            let sub = format!(r"{key}\");
            self.values.borrow_mut().retain(|(k, _), _| k != key && !k.starts_with(&sub));
            Ok(())
        }
        fn effective_prog_id(&self, a: Association) -> Option<String> {
            self.defaults.borrow().get(a.target()).cloned()
        }
    }

    impl Memory {
        /// What another torrent client and the old app left on this machine.
        fn with_neighbours() -> Self {
            let m = Memory::default();
            for (k, n, d) in [
                (r"Software\Classes\magnet", "", "URL:magnet"),
                (r"Software\Classes\magnet", "URL Protocol", ""),
                (r"Software\Classes\.torrent", "", "FreeDownloadManager6_torrent"),
                (r"Software\Classes\.torrent\OpenWithProgids", "uTorrent", ""),
                (r"Software\Classes\uTorrent\shell\open\command", "", r#""C:\uT\uTorrent.exe" "%1""#),
                (r"Software\RegisteredApplications", "Other", r"Software\Other\Capabilities"),
                (r"Software\VoltGet", "InstallerLanguage", "1025"),
            ] {
                m.set(k, n, d).unwrap();
            }
            m
        }

        fn snapshot(&self) -> BTreeMap<(String, String), String> {
            self.values.borrow().clone()
        }
    }

    fn ours(key: &str, name: &str) -> bool {
        key.starts_with(r"Software\Classes\VoltGet.")
            || key.starts_with(CAPABILITIES_KEY)
            || (key == REGISTERED_APPS_KEY && name == APP_NAME)
            || (key.ends_with("OpenWithProgids") && name.starts_with("VoltGet."))
    }

    #[test]
    fn the_command_quotes_the_path_and_the_argument_for_any_install_folder() {
        for folder in [
            r"C:\Program Files\VoltGet",
            r"C:\Program Files (x86)\Tools & Things\VoltGet",
            r"D:\O'Brien's apps\VoltGet",
            r"C:\Users\Zoë\AppData\Local\Programs\VoltGet",
            r"C:\Users\مستخدم\AppData\Local\Programs\فولت",
        ] {
            let exe = Path::new(folder).join("VoltGet.exe");
            for a in Association::ALL {
                let cmd = open_command(&exe, a);
                assert_eq!(cmd, format!("\"{}\" {} \"%1\"", exe.display(), a.flag()));
                assert_eq!(cmd.matches('"').count(), 4, "{cmd}");
                assert_eq!(target_of(&cmd, a), Some(exe.clone()));
                // Each association's command is only its own.
                let other = if a == Association::Magnet { Association::Torrent } else { Association::Magnet };
                assert_eq!(target_of(&cmd, other), None);
            }
        }
    }

    #[test]
    fn only_a_command_voltget_could_have_written_is_read() {
        let a = Association::Magnet;
        assert_eq!(target_of(r#""C:\x\VoltGet.exe" --magnet "%1""#, a), Some(PathBuf::from(r"C:\x\VoltGet.exe")));
        for other in [
            r#"C:\x\VoltGet.exe --magnet "%1""#,
            r#""C:\x\VoltGet.exe" "%1""#,
            r#""C:\x\VoltGet.exe" --magnet %1"#,
            r#""C:\x\VoltGet.exe" --magnet "%1" --startup"#,
            r#""" --magnet "%1""#,
            r#"cmd /c "C:\x\VoltGet.exe" --magnet "%1""#,
        ] {
            assert_eq!(target_of(other, a), None, "{other}");
        }
    }

    #[test]
    fn registering_writes_only_voltgets_own_keys_and_values() {
        let m = Memory::with_neighbours();
        let before = m.snapshot();
        for a in Association::ALL {
            set(&m, &exe(), Ok(()), a, true).unwrap();
        }
        let after = m.snapshot();
        for ((k, n), d) in &after {
            if !ours(k, n) {
                assert_eq!(before.get(&(k.clone(), n.clone())), Some(d), "changed {k}\\{n}");
            }
        }
        assert_eq!(before.len() + values_count(), after.len());
        // The shared keys another app owns are untouched.
        assert_eq!(m.get(r"Software\Classes\.torrent", "").as_deref(), Some("FreeDownloadManager6_torrent"));
        assert_eq!(m.get(r"Software\Classes\magnet\shell\open\command", ""), None);
    }

    /// Distinct values across both associations (the shared capability
    /// values are written by both).
    fn values_count() -> usize {
        let mut all: Vec<(String, String)> =
            Association::ALL.iter().flat_map(|a| values(&exe(), *a)).map(|v| (v.key, v.name)).collect();
        all.sort();
        all.dedup();
        all.len()
    }

    #[test]
    fn on_twice_is_on_once_and_off_leaves_the_machine_as_it_was() {
        let m = Memory::with_neighbours();
        let before = m.snapshot();
        set(&m, &exe(), Ok(()), Association::Torrent, true).unwrap();
        let once = m.snapshot();
        set(&m, &exe(), Ok(()), Association::Torrent, true).unwrap();
        assert_eq!(m.snapshot(), once);
        set(&m, &exe(), Ok(()), Association::Torrent, false).unwrap();
        assert_eq!(m.snapshot(), before);
        // Off again, and off for something never on, change nothing.
        set(&m, &exe(), Ok(()), Association::Torrent, false).unwrap();
        set(&m, &exe(), Err(Refusal::DevelopmentBuild), Association::Magnet, false).unwrap();
        assert_eq!(m.snapshot(), before);
    }

    #[test]
    fn turning_one_off_keeps_the_other_and_the_shared_capabilities() {
        let m = Memory::default();
        set(&m, &exe(), Ok(()), Association::Magnet, true).unwrap();
        set(&m, &exe(), Ok(()), Association::Torrent, true).unwrap();
        set(&m, &exe(), Ok(()), Association::Magnet, false).unwrap();
        assert_eq!(state_of(&m, &exe(), Association::Magnet), State::NotRegistered);
        assert_eq!(state_of(&m, &exe(), Association::Torrent), State::Registered);
        assert_eq!(m.get(REGISTERED_APPS_KEY, APP_NAME).as_deref(), Some(CAPABILITIES_KEY));
        set(&m, &exe(), Ok(()), Association::Torrent, false).unwrap();
        assert!(m.snapshot().is_empty(), "{:?}", m.snapshot());
    }

    #[test]
    fn a_copy_that_may_not_register_writes_nothing() {
        let m = Memory::default();
        for refusal in [Refusal::DevelopmentBuild, Refusal::TemporaryLocation, Refusal::UnusablePath] {
            assert!(set(&m, &exe(), Err(refusal), Association::Magnet, true).is_err());
        }
        assert!(m.snapshot().is_empty());
        // The same rule as starting with Windows.
        assert_eq!(
            registrable(Path::new(r"C:\src\VoltGet\target\release\VoltGet.exe"), false, false, Path::new(r"C:\Temp")),
            Err(Refusal::TemporaryLocation)
        );
        assert_eq!(registrable(&exe(), true, false, Path::new(r"C:\Temp")), Err(Refusal::DevelopmentBuild));
    }

    #[test]
    fn registered_is_not_the_same_as_default() {
        let m = Memory::default();
        let s = status(&m, &exe(), Ok(()));
        assert_eq!((s.magnet.state, s.magnet.default), (State::NotRegistered, false));
        set(&m, &exe(), Ok(()), Association::Magnet, true).unwrap();
        // Registered; Windows still sends magnet links elsewhere.
        m.defaults.borrow_mut().insert("magnet", "OtherApp.Magnet".into());
        let s = status(&m, &exe(), Ok(()));
        assert_eq!((s.magnet.state, s.magnet.default), (State::Registered, false));
        // The user chose VoltGet in Settings.
        m.defaults.borrow_mut().insert("magnet", "VoltGet.Magnet".into());
        assert!(status(&m, &exe(), Ok(())).magnet.default);
        // A default naming VoltGet's ProgID while nothing of it is left is
        // not VoltGet opening anything.
        set(&m, &exe(), Ok(()), Association::Magnet, false).unwrap();
        assert!(!status(&m, &exe(), Ok(())).magnet.default);
    }

    #[test]
    fn another_copy_or_a_partial_registration_is_stale_and_repair_fixes_only_that() {
        let m = Memory::with_neighbours();
        let old = PathBuf::from(r"C:\Old\VoltGet.exe");
        set(&m, &old, Ok(()), Association::Torrent, true).unwrap();
        assert_eq!(state_of(&m, &exe(), Association::Torrent), State::Stale);
        // A copy that may not register leaves it; this one repoints it.
        assert_eq!(repair(&m, &exe(), Err(Refusal::DevelopmentBuild), Association::Torrent), Ok(false));
        assert_eq!(state_of(&m, &exe(), Association::Torrent), State::Stale);
        assert_eq!(repair(&m, &exe(), Ok(()), Association::Torrent), Ok(true));
        assert_eq!(state_of(&m, &exe(), Association::Torrent), State::Registered);
        assert_eq!(repair(&m, &exe(), Ok(()), Association::Torrent), Ok(false));
        // Never creates one.
        assert_eq!(repair(&m, &exe(), Ok(()), Association::Magnet), Ok(false));
        assert_eq!(state_of(&m, &exe(), Association::Magnet), State::NotRegistered);
        // Half a registration (the command gone) is stale, not registered.
        m.delete_tree(&Association::Torrent.command_key()).unwrap();
        assert_eq!(state_of(&m, &exe(), Association::Torrent), State::Stale);
        assert_eq!(m.get(r"Software\Classes\.torrent\OpenWithProgids", "uTorrent").as_deref(), Some(""));
    }

    /// What the app writes, the uninstaller removes: the same key paths and
    /// names, not a copy of them that could drift.
    #[test]
    fn the_uninstaller_removes_exactly_what_registration_writes() {
        let hooks = include_str!("../installer/hooks.nsh");
        for a in Association::ALL {
            let key = format!(r#"DeleteRegKey HKCU "{}""#, a.prog_id_key());
            assert!(hooks.contains(&key), "hooks.nsh does not remove {}", a.prog_id_key());
            if let Some(ow) = a.open_with_key() {
                let line = format!(r#"DeleteRegValue HKCU "{ow}" "{}""#, a.prog_id());
                assert!(hooks.contains(&line), "hooks.nsh does not remove {ow}\\{}", a.prog_id());
            }
        }
        assert!(hooks.contains(&format!(r#"DeleteRegKey HKCU "{CAPABILITIES_KEY}""#)));
        assert!(hooks.contains(&format!(r#"DeleteRegValue HKCU "{REGISTERED_APPS_KEY}" "{APP_NAME}""#)));
        // Never the shared keys.
        for shared in [r#"HKCU "Software\Classes\magnet""#, r#"HKCU "Software\Classes\.torrent""#] {
            assert!(!hooks.contains(&format!("DeleteRegKey {shared}")), "hooks.nsh removes {shared}");
        }
        // Every key registration writes is covered by one of those lines.
        for a in Association::ALL {
            for v in values(&exe(), a) {
                let covered = v.key.starts_with(&a.prog_id_key())
                    || v.key.starts_with(CAPABILITIES_KEY)
                    || (v.key == REGISTERED_APPS_KEY && v.name == APP_NAME)
                    || Some(&v.key) == a.open_with_key().as_ref();
                assert!(covered, "{}\\{} is not removed on uninstall", v.key, v.name);
            }
        }
    }

    /// What a link or path can do to the command Windows builds: `%1`
    /// replaced by the value as-is, the result split by Windows' own
    /// parser, and handed to the launch router. A valid value arrives whole
    /// as the one argument after the flag; anything that breaks out of its
    /// quotes arrives as extra arguments and is refused. Nothing becomes a
    /// web link, another flag or a second window.
    #[cfg(windows)]
    #[test]
    fn a_hostile_value_in_the_registered_command_cannot_escape_its_argument() {
        use crate::launch::{launched_from_args, Launched};

        fn split(command: &str) -> Vec<String> {
            use windows_sys::Win32::Foundation::LocalFree;
            use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
            let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
            let mut n = 0;
            // SAFETY: NUL-terminated input; the returned block is freed once.
            unsafe {
                let argv = CommandLineToArgvW(wide.as_ptr(), &mut n);
                assert!(!argv.is_null());
                let out = (0..n as usize)
                    .map(|i| {
                        let p = *argv.add(i);
                        let len = (0..).take_while(|&j| *p.add(j) != 0).count();
                        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                    })
                    .collect();
                LocalFree(argv as _);
                out
            }
        }

        let hash = "4d479660992273955aa9d4dd047eb04f80164d9a";
        let good = format!("magnet:?xt=urn:btih:{hash}&dn=A%20%22quoted%22%20name&tr=udp%3A%2F%2Ft.example%3A80");
        let hostile = [
            format!("magnet:?xt=urn:btih:{hash}\" --startup \""),
            format!("magnet:?xt=urn:btih:{hash}\" https://evil.example/x.exe \""),
            format!("magnet:?xt=urn:btih:{hash}\" & calc.exe & \""),
            format!("magnet:?xt=urn:btih:{hash}\\\" --torrent-file \"C:\\x.torrent"),
            "\" & calc.exe & \"".to_string(),
            "calc.exe".to_string(),
            format!("magnet:?xt=urn:btih:{hash}&dn=a b"),
        ];
        for folder in [r"C:\Program Files\VoltGet", r"C:\Users\مستخدم\Apps (x86)\A & B's"] {
            let exe = Path::new(folder).join("VoltGet.exe");
            let command = open_command(&exe, Association::Magnet);
            let argv = split(&command.replace("%1", &good));
            assert_eq!(argv[0], exe.to_string_lossy());
            assert_eq!(launched_from_args(&argv), Launched::Magnet(good.clone()));
            for value in &hostile {
                let argv = split(&command.replace("%1", value));
                let got = launched_from_args(&argv);
                assert!(matches!(got, Launched::Refused(_)), "{value:?} -> {argv:?} -> {got:?}");
            }
        }
    }

    /// The Win32 store, under a scratch key that is removed afterwards —
    /// never the real classes.
    #[cfg(windows)]
    #[test]
    fn the_registry_store_round_trips_under_a_scratch_key_and_leaves_neighbours_alone() {
        struct Scratch(String);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = crate::hkcu::delete_tree(&self.0);
            }
        }
        let scratch = Scratch(format!(r"Software\VoltGet-test-protocol-{}", std::process::id()));
        let store = Registry::under(&scratch.0);
        store.set(r"Software\Classes\.torrent", "", "Other.Torrent").unwrap();
        store.set(r"Software\Classes\.torrent\OpenWithProgids", "uTorrent", "").unwrap();
        let exe = PathBuf::from(r"C:\Users\مستخدم\Apps (x86)\A & B\VoltGet.exe");

        for a in Association::ALL {
            set(&store, &exe, Ok(()), a, true).unwrap();
            assert_eq!(state_of(&store, &exe, a), State::Registered);
            assert_eq!(store.get(&a.command_key(), "").as_deref(), Some(open_command(&exe, a).as_str()));
        }
        assert_eq!(store.get(r"Software\Classes\.torrent", "").as_deref(), Some("Other.Torrent"));
        for a in Association::ALL {
            set(&store, &exe, Ok(()), a, false).unwrap();
            assert_eq!(state_of(&store, &exe, a), State::NotRegistered);
        }
        assert_eq!(store.get(REGISTERED_APPS_KEY, APP_NAME), None);
        assert_eq!(store.get(r"Software\Classes\.torrent", "").as_deref(), Some("Other.Torrent"));
        assert_eq!(store.get(r"Software\Classes\.torrent\OpenWithProgids", "uTorrent").as_deref(), Some(""));
        // A shared key is never removed whole.
        assert!(crate::hkcu::delete_tree(r"Software\Classes").is_err());
    }
}
