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
use crate::error::UiError as BridgeError;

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

pub async fn windows_integration_get() -> Status {
    let (exe, allowed) = this_exe();
    status(&Registry::user(), &exe, allowed)
}

pub async fn windows_integration_set(association: Association, enabled: bool) -> Result<Status, BridgeError> {
    let (exe, allowed) = this_exe();
    let store = Registry::user();
    set(&store, &exe, allowed, association, enabled).map_err(failed)?;
    Ok(status(&store, &exe, allowed))
}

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
pub async fn windows_integration_open_defaults() -> bool {
    crate::hkcu::open_uri(DEFAULT_APPS_URI)
}
