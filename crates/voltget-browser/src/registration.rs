// SPDX-License-Identifier: AGPL-3.0-only
//! Native Messaging host registration.
//!
//! Browsers find a host by name through a per-user registry key whose default
//! value is the path of a JSON manifest. The manifest names the host
//! executable and the extensions allowed to launch it.
//!
//! * Everything is per user (`HKEY_CURRENT_USER`). No administrator rights, no
//!   machine-wide keys, and nothing another account can use.
//! * `allowed_origins` / `allowed_extensions` list exact ids. There is no
//!   wildcard form, so an unrelated extension can never start the host.
//! * The host path is absolute and must exist when registering.
//! * Unregistering deletes only the `com.voltget.native` key under each
//!   browser, never a sibling host's key.
//! * **Every browser is its own target.** A browser's registration is its own
//!   manifest file (`com.voltget.native.<browser>.json`) and its own key.
//!   Chrome, Edge and Brave are separate products even though all three are
//!   Chromium: the family ([`TargetBrowser::family`]) is metadata that picks
//!   the manifest's allow-list form, never an identity or a state.
//! * **Brave also reads Chrome's key.** On Windows Brave does not read its
//!   own `BraveSoftware\Brave-Browser\NativeMessagingHosts` key. Validated
//!   with Brave 1.95 (Chromium 153): a host registered only there was
//!   reported missing, and one registered only under Google Chrome's key
//!   worked. So setting up Brave writes Brave's own key *and* makes sure
//!   Chrome's key exists, and Chrome's key is shared like a reference:
//!   removing Chrome or Brave deletes it only when the other is not set up,
//!   and otherwise points it at the other's manifest. Whether a browser is
//!   set up is decided by its own manifest plus every key it reads
//!   ([`Registrar::is_registered`]), so setting up or removing one browser
//!   never changes what another reports.
//! * **Opera and Vivaldi read only Chrome's key.** Neither has a key of its
//!   own on Windows (the Chromium default location is kept), so each is its
//!   own target with its own manifest, and Chrome's key is shared between
//!   Chrome, Brave, Opera and Vivaldi by the same reference rule.
//!
//! # Linux
//!
//! A browser on Linux has no registry: it reads
//! `com.voltget.native.json` from its own folder under the user's
//! configuration folder (`~/.config/google-chrome/NativeMessagingHosts`,
//! `~/.mozilla/native-messaging-hosts`, ...; [`TargetBrowser::hosts_key`]).
//! That file is what a "key" is here: a symbolic link to the browser's own
//! manifest in VoltGet's data folder, so "the key points at a manifest" means
//! the same on both systems and everything above holds unchanged, except
//! that every browser there has a folder of its own and none reads
//! another's. Still per user, no root, nothing under `/etc`. A file that is
//! not VoltGet's link is never followed as one, and removing a browser
//! removes the link only.
//!
//! Only a browser that has been set up for this user is registered: its
//! configuration folder (`~/.config/chromium`, `~/.mozilla`, ...) must
//! already exist ([`RegistrationError::NotSetUp`]); only the
//! `NativeMessagingHosts` folder inside it is ever made, mode 0700.
//! Chromium is a target of its own on Linux (on Windows it is not offered).
//!
//! **Snap and Flatpak.** A browser from a snap or a Flatpak runs in a
//! sandbox and cannot start a host outside it, so no manifest is written for
//! one. [`sandboxed_browsers_found`] says which are there, so the interface
//! and the README can explain.

use std::path::{Path, PathBuf};

use crate::origin::Allowlist;
use crate::HOST_NAME;
use serde::{Deserialize, Serialize};

/// A browser VoltGet registers its host with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetBrowser {
    Chrome,
    Edge,
    Brave,
    Firefox,
    Opera,
    Vivaldi,
    /// The open-source Chromium build, a target of its own on Linux only
    /// (the distributions' package). Not a variant elsewhere, so Windows
    /// code is unchanged.
    #[cfg(target_os = "linux")]
    Chromium,
}

/// The engine a browser is built on, which decides how its manifest names
/// extensions. Metadata only: never a browser's identity or its state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserFamily {
    Chromium,
    Firefox,
}

#[cfg(not(target_os = "linux"))]
mod hosts {
    pub const CHROME: &str = r"Software\Google\Chrome\NativeMessagingHosts";
    pub const EDGE: &str = r"Software\Microsoft\Edge\NativeMessagingHosts";
    pub const BRAVE: &str = r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts";
    pub const FIREFOX: &str = r"Software\Mozilla\NativeMessagingHosts";
    // No key of their own on Windows: they read Chrome's.
    pub const OPERA: &str = CHROME;
    pub const VIVALDI: &str = CHROME;
}

/// Linux: each browser's folder, from the user's configuration folder
/// (`config/`: `$XDG_CONFIG_HOME`, else `~/.config`) or the home folder
/// (`home/`). A Chromium browser reads `NativeMessagingHosts` in its own
/// user-data folder, so each has one of its own.
#[cfg(target_os = "linux")]
mod hosts {
    pub const CHROME: &str = "config/google-chrome/NativeMessagingHosts";
    pub const EDGE: &str = "config/microsoft-edge/NativeMessagingHosts";
    pub const BRAVE: &str = "config/BraveSoftware/Brave-Browser/NativeMessagingHosts";
    pub const FIREFOX: &str = "home/.mozilla/native-messaging-hosts";
    pub const OPERA: &str = "config/opera/NativeMessagingHosts";
    pub const VIVALDI: &str = "config/vivaldi/NativeMessagingHosts";
    pub const CHROMIUM: &str = "config/chromium/NativeMessagingHosts";
}

const CHROME_HOSTS: &str = hosts::CHROME;
const EDGE_HOSTS: &str = hosts::EDGE;
const BRAVE_HOSTS: &str = hosts::BRAVE;
const FIREFOX_HOSTS: &str = hosts::FIREFOX;

impl TargetBrowser {
    /// Every browser VoltGet registers with on this system.
    #[cfg(not(target_os = "linux"))]
    pub const ALL: [TargetBrowser; 6] = [
        TargetBrowser::Chrome,
        TargetBrowser::Edge,
        TargetBrowser::Brave,
        TargetBrowser::Firefox,
        TargetBrowser::Opera,
        TargetBrowser::Vivaldi,
    ];

    /// Every browser VoltGet registers with on this system: on Linux
    /// Chromium too.
    #[cfg(target_os = "linux")]
    pub const ALL: [TargetBrowser; 7] = [
        TargetBrowser::Chrome,
        TargetBrowser::Edge,
        TargetBrowser::Brave,
        TargetBrowser::Firefox,
        TargetBrowser::Opera,
        TargetBrowser::Vivaldi,
        TargetBrowser::Chromium,
    ];

    /// From its id, as a user or a command line names it.
    pub fn from_id(id: &str) -> Option<TargetBrowser> {
        TargetBrowser::ALL.into_iter().find(|b| b.id() == id)
    }

    /// The browser's own id. Its manifest file, and so its state, is keyed by it.
    pub fn id(self) -> &'static str {
        match self {
            TargetBrowser::Chrome => "chrome",
            TargetBrowser::Edge => "edge",
            TargetBrowser::Brave => "brave",
            TargetBrowser::Firefox => "firefox",
            TargetBrowser::Opera => "opera",
            TargetBrowser::Vivaldi => "vivaldi",
            #[cfg(target_os = "linux")]
            TargetBrowser::Chromium => "chromium",
        }
    }

    /// The name its manifest file is kept under: its id, except Chromium's,
    /// as `com.voltget.native.chromium.json` is the file the whole Chromium
    /// family once shared ([`Registrar::adopt_family_manifests`]).
    fn manifest_key(self) -> &'static str {
        #[cfg(target_os = "linux")]
        if self == TargetBrowser::Chromium {
            return "chromium-browser";
        }
        self.id()
    }

    pub fn family(self) -> BrowserFamily {
        match self {
            TargetBrowser::Firefox => BrowserFamily::Firefox,
            _ => BrowserFamily::Chromium,
        }
    }

    /// The browser's own place for host keys: under `HKEY_CURRENT_USER` on
    /// Windows, its folder on Linux (the module docs).
    pub fn hosts_key(self) -> &'static str {
        match self {
            TargetBrowser::Chrome => CHROME_HOSTS,
            TargetBrowser::Edge => EDGE_HOSTS,
            TargetBrowser::Brave => BRAVE_HOSTS,
            TargetBrowser::Firefox => FIREFOX_HOSTS,
            // On Windows no key of their own: they read Chrome's.
            TargetBrowser::Opera => hosts::OPERA,
            TargetBrowser::Vivaldi => hosts::VIVALDI,
            #[cfg(target_os = "linux")]
            TargetBrowser::Chromium => hosts::CHROMIUM,
        }
    }

    /// Whether the key it registers under belongs to it alone. On Windows
    /// Opera's and Vivaldi's is Chrome's.
    pub fn has_own_key(self) -> bool {
        cfg!(target_os = "linux") || !matches!(self, TargetBrowser::Opera | TargetBrowser::Vivaldi)
    }

    /// Every place the browser looks for a host: its own, and for Brave on
    /// Windows Chrome's as well (see the module docs).
    #[cfg(not(target_os = "linux"))]
    pub fn reads(self) -> &'static [&'static str] {
        match self {
            TargetBrowser::Chrome => &[CHROME_HOSTS],
            TargetBrowser::Edge => &[EDGE_HOSTS],
            TargetBrowser::Brave => &[BRAVE_HOSTS, CHROME_HOSTS],
            TargetBrowser::Firefox => &[FIREFOX_HOSTS],
            TargetBrowser::Opera | TargetBrowser::Vivaldi => &[CHROME_HOSTS],
        }
    }

    /// Every place the browser looks for a host: on Linux its own folder.
    #[cfg(target_os = "linux")]
    pub fn reads(self) -> &'static [&'static str] {
        match self {
            TargetBrowser::Chrome => &[hosts::CHROME],
            TargetBrowser::Edge => &[hosts::EDGE],
            TargetBrowser::Brave => &[hosts::BRAVE],
            TargetBrowser::Firefox => &[hosts::FIREFOX],
            TargetBrowser::Opera => &[hosts::OPERA],
            TargetBrowser::Vivaldi => &[hosts::VIVALDI],
            TargetBrowser::Chromium => &[hosts::CHROMIUM],
        }
    }

    fn is_firefox(self) -> bool {
        self.family() == BrowserFamily::Firefox
    }

    /// The browser's executable name, as Windows' "App Paths" lists it.
    #[cfg(not(target_os = "linux"))]
    fn exe_name(self) -> &'static str {
        match self {
            TargetBrowser::Chrome => "chrome.exe",
            TargetBrowser::Edge => "msedge.exe",
            TargetBrowser::Brave => "brave.exe",
            TargetBrowser::Firefox => "firefox.exe",
            TargetBrowser::Opera => "opera.exe",
            TargetBrowser::Vivaldi => "vivaldi.exe",
        }
    }

    /// Where each browser's installer puts it, under Program Files (both) or
    /// the user's local app data (per-user installs).
    #[cfg(not(target_os = "linux"))]
    fn install_subpaths(self) -> &'static [&'static str] {
        match self {
            TargetBrowser::Chrome => &[r"Google\Chrome\Application\chrome.exe"],
            TargetBrowser::Edge => &[r"Microsoft\Edge\Application\msedge.exe"],
            TargetBrowser::Brave => &[r"BraveSoftware\Brave-Browser\Application\brave.exe"],
            TargetBrowser::Firefox => &[r"Mozilla Firefox\firefox.exe"],
            TargetBrowser::Opera => &[r"Programs\Opera\opera.exe", r"Opera\opera.exe", r"Programs\Opera GX\opera.exe"],
            TargetBrowser::Vivaldi => &[r"Vivaldi\Application\vivaldi.exe"],
        }
    }

    /// Whether this browser is installed for this user: Windows' App Paths
    /// registration (per user, then per machine), else its usual folders.
    /// Informational: registering never depends on it.
    #[cfg(not(target_os = "linux"))]
    pub fn installed(self) -> bool {
        let app_path = format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{}", self.exe_name());
        let listed = [reg::get_user_default_value(&app_path), reg::get_machine_default_value(&app_path)]
            .into_iter()
            .flatten()
            .any(|p| Path::new(p.trim().trim_matches('"')).is_file());
        if listed {
            return true;
        }
        ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
            .iter()
            .filter_map(std::env::var_os)
            .any(|base| self.install_subpaths().iter().any(|sub| PathBuf::from(&base).join(sub).is_file()))
    }

    /// The commands a browser's packages install on Linux.
    #[cfg(target_os = "linux")]
    fn commands(self) -> &'static [&'static str] {
        match self {
            TargetBrowser::Chrome => &["google-chrome", "google-chrome-stable"],
            TargetBrowser::Edge => &["microsoft-edge", "microsoft-edge-stable"],
            TargetBrowser::Brave => &["brave-browser", "brave"],
            TargetBrowser::Firefox => &["firefox", "firefox-esr"],
            TargetBrowser::Opera => &["opera"],
            TargetBrowser::Vivaldi => &["vivaldi", "vivaldi-stable"],
            TargetBrowser::Chromium => &["chromium", "chromium-browser"],
        }
    }

    /// Whether this browser is installed: one of its commands is on `PATH`.
    /// Informational: registering never depends on it.
    #[cfg(target_os = "linux")]
    pub fn installed(self) -> bool {
        let Some(path) = std::env::var_os("PATH") else { return false };
        std::env::split_paths(&path).any(|dir| self.commands().iter().any(|c| dir.join(c).is_file()))
    }
}

/// What a browser's registration looks like now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationHealth {
    /// Not set up.
    Absent,
    /// Set up for this VoltGet's host, with this build's extension ids.
    Ready,
    /// Its manifest names a host executable that is not there any more.
    HostMissing,
    /// Its manifest names another VoltGet's host (moved or reinstalled).
    OtherHost,
    /// Its manifest allows a different set of extensions than this build.
    AllowlistChanged,
    /// A key it reads is missing, or its manifest cannot be read.
    Broken,
}

impl RegistrationHealth {
    /// Set up, but needing a repair to work as this build expects.
    pub fn needs_repair(self) -> bool {
        !matches!(self, RegistrationHealth::Absent | RegistrationHealth::Ready)
    }
}

/// Two host paths name the same file (Windows paths ignore case).
fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if cfg!(windows) {
            PathBuf::from(p.to_string_lossy().to_lowercase())
        } else {
            p
        }
    };
    norm(a) == norm(b)
}

fn sorted(v: &Option<Vec<String>>) -> Vec<String> {
    let mut v = v.clone().unwrap_or_default();
    v.sort();
    v
}

/// The manifest a browser reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostManifest {
    pub name: String,
    pub description: String,
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_origins: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_extensions: Option<Vec<String>>,
}

impl HostManifest {
    pub fn for_browser(browser: TargetBrowser, host_exe: &Path, allow: &Allowlist) -> Self {
        let (origins, extensions) = if browser.is_firefox() {
            (None, Some(allow.firefox.clone()))
        } else {
            (
                Some(allow.chromium.iter().map(|id| format!("chrome-extension://{id}/")).collect()),
                None,
            )
        };
        Self {
            name: HOST_NAME.to_string(),
            description: "VoltGet browser integration".to_string(),
            path: host_exe.to_string_lossy().into_owned(),
            kind: "stdio".to_string(),
            allowed_origins: origins,
            allowed_extensions: extensions,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RegistrationError {
    #[error("the native host executable does not exist: {0}")]
    MissingHost(PathBuf),
    #[error("the native host path must be absolute")]
    RelativeHost,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("registry: {0}")]
    Registry(String),
    /// Linux: the browser has never been started by this user (its
    /// configuration folder is not there), so it is not registered: making
    /// its folders would only leave an empty profile behind.
    #[error("{0:?} is not set up for this user: {1} is not there")]
    NotSetUp(TargetBrowser, PathBuf),
}

/// The per-user local app data directory Tauri uses for the bundle
/// identifier. Must track `tauri.conf.json`'s `identifier`.
pub const APP_DATA_DIR: &str = "com.voltget.desktop";

/// Where VoltGet keeps its host manifests.
#[cfg(not(target_os = "linux"))]
pub fn default_manifest_dir() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(base).join(APP_DATA_DIR).join("native-messaging"))
}

/// Where VoltGet keeps its host manifests: in its data folder,
/// `$XDG_DATA_HOME` (when absolute, as the XDG specification asks), else
/// `~/.local/share`.
#[cfg(target_os = "linux")]
pub fn default_manifest_dir() -> Option<PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => linux_home()?.join(".local").join("share"),
    };
    Some(data.join(APP_DATA_DIR).join("native-messaging"))
}

/// The user's home folder, when it is a real (absolute) one.
#[cfg(target_os = "linux")]
fn linux_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute())
}

/// How a sandboxed browser was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Packaging {
    Snap,
    Flatpak,
}

/// A browser installed as a snap or a Flatpak, which VoltGet cannot connect
/// to: its sandbox cannot start a host outside it, so no manifest is written
/// for it. For the interface and the README to explain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SandboxedBrowser {
    /// The browser's id, as [`TargetBrowser::id`] names it.
    pub id: &'static str,
    pub packaging: Packaging,
    /// The sandbox's data folder that shows it is there.
    pub path: PathBuf,
}

/// The snaps a browser comes as, by data folder under `~/snap`.
const SNAP_BROWSERS: [(&str, &str); 2] = [("chromium", "chromium"), ("firefox", "firefox")];

/// The Flatpaks a browser comes as, by application id (`~/.var/app/<id>`).
const FLATPAK_BROWSERS: [(&str, &str); 7] = [
    ("org.mozilla.firefox", "firefox"),
    ("org.chromium.Chromium", "chromium"),
    ("com.google.Chrome", "chrome"),
    ("com.brave.Browser", "brave"),
    ("com.microsoft.Edge", "edge"),
    ("com.opera.Opera", "opera"),
    ("com.vivaldi.Vivaldi", "vivaldi"),
];

/// The snap and Flatpak browsers this user has run (each leaves its data
/// folder in the home folder). Empty off Linux, and with no home folder.
pub fn sandboxed_browsers_found() -> Vec<SandboxedBrowser> {
    #[cfg(target_os = "linux")]
    if let Some(home) = linux_home() {
        return sandboxed_browsers_in(&home);
    }
    Vec::new()
}

/// [`sandboxed_browsers_found`] for the home folder `home`.
pub fn sandboxed_browsers_in(home: &Path) -> Vec<SandboxedBrowser> {
    let snaps = SNAP_BROWSERS.iter().map(|(dir, id)| (home.join("snap").join(dir), *id, Packaging::Snap));
    let flatpaks = FLATPAK_BROWSERS.iter().map(|(app, id)| (home.join(".var").join("app").join(app), *id, Packaging::Flatpak));
    snaps
        .chain(flatpaks)
        .filter(|(path, _, _)| path.is_dir())
        .map(|(path, id, packaging)| SandboxedBrowser { id, packaging, path })
        .collect()
}

/// Where registration writes. Production uses [`Registrar::user`]; tests use a
/// private registry root so they never touch real browser keys.
pub struct Registrar {
    manifest_dir: PathBuf,
    /// Prefix under HKCU that replaces `Software` in each browser's key. On
    /// Linux a folder that stands in for the user's: `config/` and `home/`
    /// inside it replace the configuration and home folders.
    registry_root: Option<String>,
}

impl Registrar {
    pub fn user(manifest_dir: impl Into<PathBuf>) -> Self {
        Self {
            manifest_dir: manifest_dir.into(),
            registry_root: None,
        }
    }

    pub fn under_test_root(manifest_dir: impl Into<PathBuf>, root: impl Into<String>) -> Self {
        Self {
            manifest_dir: manifest_dir.into(),
            registry_root: Some(root.into()),
        }
    }

    /// The browser's own key.
    pub fn key_path(&self, browser: TargetBrowser) -> String {
        self.key_under(browser.hosts_key())
    }

    #[cfg(not(target_os = "linux"))]
    fn key_under(&self, parent: &str) -> String {
        let key = format!(r"{parent}\{HOST_NAME}");
        match &self.registry_root {
            None => key,
            Some(root) => key.replacen("Software", root, 1),
        }
    }

    /// Linux: the file the browser reads, `<its folder>/com.voltget.native.json`.
    /// With no home folder to resolve against, a path nothing is at.
    #[cfg(target_os = "linux")]
    fn key_under(&self, parent: &str) -> String {
        let (base, rest) = parent.split_once('/').unwrap_or(("home", parent));
        let dir = match &self.registry_root {
            Some(root) => Some(PathBuf::from(root).join(base)),
            None if base == "config" => match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
                Some(p) if p.is_absolute() => Some(p),
                _ => linux_home().map(|h| h.join(".config")),
            },
            None => linux_home(),
        };
        dir.unwrap_or_else(|| PathBuf::from("/nonexistent/voltget-no-home"))
            .join(rest)
            .join(format!("{HOST_NAME}.json"))
            .to_string_lossy()
            .into_owned()
    }

    /// The browser's own manifest, which is also the record that it is set up.
    fn manifest_path(&self, browser: TargetBrowser) -> PathBuf {
        self.manifest_dir.join(format!("{HOST_NAME}.{}.json", browser.manifest_key()))
    }

    /// The manifest a family shared before each browser had its own. Public so
    /// the shell's ENG-081 snapshot test can stage one under a test root.
    pub fn family_manifest_path(&self, family: &str) -> PathBuf {
        self.manifest_dir.join(format!("{HOST_NAME}.{family}.json"))
    }

    /// Whether a key points at a manifest that is there.
    fn key_resolves(&self, key: &str) -> bool {
        reg::get_default_value(key).is_some_and(|p| Path::new(&p).is_file())
    }

    /// Whether this browser is set up: its own manifest is there and every key
    /// it reads points at a manifest. Another browser's registration never
    /// makes this true.
    pub fn is_registered(&self, browser: TargetBrowser) -> bool {
        self.manifest_path(browser).is_file()
            && browser.reads().iter().all(|parent| self.key_resolves(&self.key_under(parent)))
    }

    /// A machine set up by a build that gave each family one shared manifest:
    /// give every browser whose own key points at that file a manifest of its
    /// own, then drop the shared file once no key points at it. Brave had no
    /// key of its own then (it used Chrome's), so that registration stays
    /// Chrome's. Safe to call every time; returns how many browsers it moved.
    pub fn adopt_family_manifests(&self) -> Result<u32, RegistrationError> {
        let mut moved = 0;
        for family in ["chromium", "firefox"] {
            let shared = self.family_manifest_path(family);
            if !shared.is_file() {
                continue;
            }
            let points_at_shared = |key: &str| reg::get_default_value(key).map(PathBuf::from).as_deref() == Some(shared.as_path());
            // Only browsers whose key is their own: that a key Opera reads
            // points at the old file says Chrome was set up, not Opera.
            for b in TargetBrowser::ALL.into_iter().filter(|b| b.has_own_key()) {
                let key = self.key_path(b);
                if points_at_shared(&key) {
                    let own = self.manifest_path(b);
                    std::fs::copy(&shared, &own)?;
                    reg::set_default_value(&key, &own.to_string_lossy()).map_err(RegistrationError::Registry)?;
                    moved += 1;
                }
            }
            let still_used = TargetBrowser::ALL
                .iter()
                .flat_map(|b| b.reads())
                .any(|parent| points_at_shared(&self.key_under(parent)));
            if !still_used {
                let _ = std::fs::remove_file(&shared);
            }
        }
        Ok(moved)
    }

    /// Write the browser's manifest and point its keys at it. A key it shares
    /// with a browser already set up (Chrome's, for Brave) is left where it
    /// points: the two manifests differ only in their file name.
    pub fn register(&self, browser: TargetBrowser, host_exe: &Path, allow: &Allowlist) -> Result<PathBuf, RegistrationError> {
        if !host_exe.is_absolute() {
            return Err(RegistrationError::RelativeHost);
        }
        if !host_exe.is_file() {
            return Err(RegistrationError::MissingHost(host_exe.to_path_buf()));
        }
        // Linux: only a browser this user has started (its configuration
        // folder is there); nothing is written for one that is not.
        #[cfg(target_os = "linux")]
        if let Some(root) = self.config_root(browser).filter(|root| !root.is_dir()) {
            return Err(RegistrationError::NotSetUp(browser, root));
        }
        std::fs::create_dir_all(&self.manifest_dir)?;
        let manifest = HostManifest::for_browser(browser, host_exe, allow);
        let path = self.manifest_path(browser);
        let json = serde_json::to_vec_pretty(&manifest).expect("manifest serialises");
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        // It names the program a browser starts: nobody else may write it, whatever the umask says.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, &path)?;
        // A key the browser shares (Opera's and Vivaldi's is Chrome's) is
        // left where it points when it already works, like every shared key.
        let own = self.key_path(browser);
        if browser.has_own_key() || !self.key_resolves(&own) {
            reg::set_default_value(&own, &path.to_string_lossy()).map_err(RegistrationError::Registry)?;
        }
        for parent in browser.reads().iter().filter(|p| **p != browser.hosts_key()) {
            let key = self.key_under(parent);
            if !self.key_resolves(&key) {
                reg::set_default_value(&key, &path.to_string_lossy()).map_err(RegistrationError::Registry)?;
            }
        }
        Ok(path)
    }

    /// How this browser's registration looks against `host_exe` (this
    /// VoltGet's host, when it is installed) and this build's allow-list.
    pub fn health(&self, browser: TargetBrowser, host_exe: Option<&Path>, allow: &Allowlist) -> RegistrationHealth {
        let own = self.manifest_path(browser);
        if !own.is_file() {
            // Its own key pointing at a manifest that is gone is a broken
            // registration; a key shared with another browser is not its own.
            let dangling = reg::get_default_value(&self.key_path(browser)).is_some_and(|p| !Path::new(&p).is_file());
            return if dangling { RegistrationHealth::Broken } else { RegistrationHealth::Absent };
        }
        if !browser.reads().iter().all(|parent| self.key_resolves(&self.key_under(parent))) {
            return RegistrationHealth::Broken;
        }
        let Ok(manifest) = std::fs::read(&own).map_err(|_| ()).and_then(|b| serde_json::from_slice::<HostManifest>(&b).map_err(|_| ())) else {
            return RegistrationHealth::Broken;
        };
        let exe = Path::new(&manifest.path);
        if !exe.is_file() {
            return RegistrationHealth::HostMissing;
        }
        if host_exe.is_some_and(|h| !same_path(exe, h)) {
            return RegistrationHealth::OtherHost;
        }
        let want = HostManifest::for_browser(browser, exe, allow);
        if sorted(&manifest.allowed_origins) != sorted(&want.allowed_origins)
            || sorted(&manifest.allowed_extensions) != sorted(&want.allowed_extensions)
        {
            return RegistrationHealth::AllowlistChanged;
        }
        RegistrationHealth::Ready
    }

    /// Register again every browser that is set up but needs it (see
    /// [`RegistrationHealth::needs_repair`]). Browsers that are not set up
    /// stay that way. Returns the ones repaired.
    pub fn repair(&self, host_exe: &Path, allow: &Allowlist) -> Result<Vec<TargetBrowser>, RegistrationError> {
        let mut repaired = Vec::new();
        for b in TargetBrowser::ALL {
            if self.health(b, Some(host_exe), allow).needs_repair() {
                match self.register(b, host_exe, allow) {
                    Ok(_) => repaired.push(b),
                    // Its profile was removed since: nothing to repair into.
                    Err(RegistrationError::NotSetUp(..)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(repaired)
    }

    /// Linux: the browser's own configuration folder, the one its
    /// `NativeMessagingHosts` folder sits in (`~/.config/google-chrome`,
    /// `~/.mozilla`, ...). Registering needs it to be there already.
    #[cfg(target_os = "linux")]
    pub fn config_root(&self, browser: TargetBrowser) -> Option<PathBuf> {
        let key = self.key_path(browser);
        Path::new(&key).parent()?.parent().map(Path::to_path_buf)
    }

    /// The manifest path the browser's key currently points at, if any.
    pub fn registered_manifest(&self, browser: TargetBrowser) -> Option<PathBuf> {
        reg::get_default_value(&self.key_path(browser)).map(PathBuf::from)
    }

    /// Remove this browser's registration and nothing else: its manifest, and
    /// each key it reads unless another browser that is set up reads that key
    /// too, in which case the key is pointed at that browser's manifest.
    pub fn unregister(&self, browser: TargetBrowser) -> Result<(), RegistrationError> {
        let _ = std::fs::remove_file(self.manifest_path(browser));
        for parent in browser.reads() {
            let key = self.key_under(parent);
            let keeper = TargetBrowser::ALL
                .into_iter()
                .find(|b| *b != browser && b.reads().contains(parent) && self.manifest_path(*b).is_file());
            match keeper {
                Some(b) => reg::set_default_value(&key, &self.manifest_path(b).to_string_lossy())
                    .map_err(RegistrationError::Registry)?,
                None => reg::delete_key(&key).map_err(RegistrationError::Registry)?,
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
mod reg {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn set_default_value(key: &str, value: &str) -> Result<(), String> {
        let key_w = wide(key);
        let value_w = wide(value);
        let mut hkey: HKEY = std::ptr::null_mut();
        // SAFETY: wide strings are NUL-terminated and live for the calls; the
        // key handle is closed on every path.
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
            if rc != 0 {
                return Err(format!("creating HKCU\\{key}: error {rc}"));
            }
            let rc = RegSetValueExW(
                hkey,
                std::ptr::null(),
                0,
                REG_SZ,
                value_w.as_ptr() as *const u8,
                (value_w.len() * 2) as u32,
            );
            RegCloseKey(hkey);
            if rc != 0 {
                return Err(format!("setting HKCU\\{key}: error {rc}"));
            }
        }
        Ok(())
    }

    pub fn get_default_value(key: &str) -> Option<String> {
        read_default(HKEY_CURRENT_USER, key, RRF_RT_REG_SZ)
    }

    /// Read-only lookups for "is this browser installed": a string or an
    /// expandable string (expanded by Windows).
    pub fn get_user_default_value(key: &str) -> Option<String> {
        read_default(HKEY_CURRENT_USER, key, RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ)
    }

    pub fn get_machine_default_value(key: &str) -> Option<String> {
        read_default(HKEY_LOCAL_MACHINE, key, RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ)
    }

    fn read_default(hive: HKEY, key: &str, types: u32) -> Option<String> {
        let key_w = wide(key);
        let mut buf = vec![0u16; 4096];
        let mut len = (buf.len() * 2) as u32;
        // SAFETY: buffer and length describe the same allocation.
        let rc = unsafe {
            RegGetValueW(
                hive,
                key_w.as_ptr(),
                std::ptr::null(),
                types,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut _,
                &mut len,
            )
        };
        if rc != 0 {
            return None;
        }
        let chars = (len as usize / 2).saturating_sub(1);
        Some(String::from_utf16_lossy(&buf[..chars]))
    }

    pub fn delete_key(key: &str) -> Result<(), String> {
        let key_w = wide(key);
        // SAFETY: NUL-terminated path under HKCU.
        let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key_w.as_ptr()) };
        if rc != 0 && rc != ERROR_FILE_NOT_FOUND {
            return Err(format!("deleting HKCU\\{key}: error {rc}"));
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod reg {
    pub fn set_default_value(_key: &str, _value: &str) -> Result<(), String> {
        Err("native messaging registration is implemented for Windows and Linux".into())
    }
    pub fn get_default_value(_key: &str) -> Option<String> {
        None
    }
    pub fn get_user_default_value(_key: &str) -> Option<String> {
        None
    }
    pub fn get_machine_default_value(_key: &str) -> Option<String> {
        None
    }
    pub fn delete_key(_key: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Linux: a "key" is the path of the file a browser reads, and its value is
/// where that file, a symbolic link, points (the module docs).
#[cfg(target_os = "linux")]
mod reg {
    use std::path::Path;

    /// Point the browser's file at `value`, replacing what was there in one
    /// step (a link made beside it, then renamed over it), so the browser
    /// never finds half a registration.
    pub fn set_default_value(key: &str, value: &str) -> Result<(), String> {
        let key = Path::new(key);
        let dir = key.parent().ok_or("the browser's folder has no name")?;
        // Only the hosts folder itself is ever made, inside the browser's
        // own configuration folder, which must be there: a browser this user
        // never started gets no folders. It is this user's alone, as the
        // browser makes its own profile folder (one that exists keeps its mode).
        if !dir.is_dir() {
            let root = dir.parent().ok_or("the browser's folder has no name")?;
            if !root.is_dir() {
                return Err(format!("{} is not there: the browser is not set up for this user", root.display()));
            }
            use std::os::unix::fs::DirBuilderExt;
            match std::fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {}
                Err(e) => return Err(format!("{}: {e}", dir.display())),
            }
        }
        let tmp = key.with_extension(format!("json.{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(value, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, key).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", key.display())
        })
    }

    /// Where the browser's file points. A file there that is not a link (a
    /// manifest somebody copied in) stands for itself.
    pub fn get_default_value(key: &str) -> Option<String> {
        match std::fs::read_link(key) {
            Ok(target) => Some(target.to_string_lossy().into_owned()),
            Err(_) => Path::new(key).is_file().then(|| key.to_string()),
        }
    }

    /// Remove the browser's file, and nothing else in its folder.
    pub fn delete_key(key: &str) -> Result<(), String> {
        match std::fs::remove_file(key) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("{key}: {e}")),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    /// A stand-in for the user's folders, gone when the test ends.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A stand-in user who has started every browser: each one's
    /// configuration folder is there, as the browser leaves it (0700).
    fn scratch(tag: &str) -> (Scratch, Registrar) {
        let (s, r) = bare_scratch(tag);
        for b in TargetBrowser::ALL {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(r.config_root(b).unwrap()).unwrap();
        }
        (s, r)
    }

    /// A stand-in user who has started no browser.
    fn bare_scratch(tag: &str) -> (Scratch, Registrar) {
        let base = std::env::temp_dir().join(format!("voltget-reg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let r = Registrar::under_test_root(base.join("manifests"), base.join("user").to_string_lossy().into_owned());
        (Scratch(base), r)
    }

    #[test]
    fn each_browser_gets_a_link_in_its_own_folder_to_its_own_manifest() {
        let (s, r) = scratch("each");
        let host = std::env::current_exe().unwrap();
        let allow = Allowlist::builtin();
        for b in TargetBrowser::ALL {
            let manifest = r.register(b, &host, &allow).unwrap();
            assert_eq!(manifest, s.0.join("manifests").join(format!("{HOST_NAME}.{}.json", b.manifest_key())));
            assert_eq!(r.registered_manifest(b), Some(manifest.clone()));
            assert!(r.is_registered(b));
            assert_eq!(r.health(b, Some(&host), &allow), RegistrationHealth::Ready);
            // What the browser itself does: open the file in its folder.
            let read: HostManifest = serde_json::from_slice(&std::fs::read(r.key_path(b)).unwrap()).unwrap();
            assert_eq!((read.name.as_str(), read.kind.as_str()), (HOST_NAME, "stdio"));
            assert_eq!(Path::new(&read.path), host);
            assert_eq!(read.allowed_extensions.is_some(), b == TargetBrowser::Firefox);
            assert_eq!(read.allowed_origins.is_some(), b != TargetBrowser::Firefox);
        }
        let user = s.0.join("user");
        assert_eq!(Path::new(&r.key_path(TargetBrowser::Chrome)), user.join("config/google-chrome/NativeMessagingHosts/com.voltget.native.json"));
        // The hosts folder made is this user's alone, as a browser makes its own profile folder.
        for b in TargetBrowser::ALL {
            use std::os::unix::fs::PermissionsExt;
            let made = Path::new(&r.key_path(b)).parent().unwrap().to_path_buf();
            assert_eq!(std::fs::metadata(&made).unwrap().permissions().mode() & 0o777, 0o700, "{}", made.display());
        }
        assert_eq!(Path::new(&r.key_path(TargetBrowser::Firefox)), user.join("home/.mozilla/native-messaging-hosts/com.voltget.native.json"));
        assert_eq!(
            Path::new(&r.key_path(TargetBrowser::Chromium)),
            user.join("config/chromium/NativeMessagingHosts/com.voltget.native.json")
        );
        // Chromium's own manifest is never the file the family once shared.
        assert_ne!(r.manifest_path(TargetBrowser::Chromium), r.family_manifest_path("chromium"));
        // Seven browsers, seven folders: none reads another's.
        let mut keys: Vec<String> = TargetBrowser::ALL.iter().map(|b| r.key_path(*b)).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), TargetBrowser::ALL.len());
    }

    #[test]
    fn removing_one_browser_leaves_the_others_and_its_neighbours_alone() {
        let (_s, r) = scratch("remove");
        let host = std::env::current_exe().unwrap();
        let allow = Allowlist::builtin();
        for b in TargetBrowser::ALL {
            r.register(b, &host, &allow).unwrap();
        }
        // Another program's host in Chrome's folder.
        let neighbour = Path::new(&r.key_path(TargetBrowser::Chrome)).with_file_name("com.example.other.json");
        std::fs::write(&neighbour, "{}").unwrap();

        r.unregister(TargetBrowser::Chrome).unwrap();
        assert!(!r.is_registered(TargetBrowser::Chrome));
        assert_eq!(r.health(TargetBrowser::Chrome, Some(&host), &allow), RegistrationHealth::Absent);
        assert!(std::fs::symlink_metadata(r.key_path(TargetBrowser::Chrome)).is_err(), "the link is gone");
        assert!(neighbour.is_file(), "a sibling host is never touched");
        for b in TargetBrowser::ALL.into_iter().filter(|b| *b != TargetBrowser::Chrome) {
            assert!(r.is_registered(b), "{b:?} is still set up");
        }
        // Removing again, or one never set up, is not an error.
        r.unregister(TargetBrowser::Chrome).unwrap();
    }

    #[test]
    fn a_link_to_a_manifest_that_is_gone_is_broken_and_repair_fixes_it() {
        let (s, r) = scratch("broken");
        let host = std::env::current_exe().unwrap();
        let allow = Allowlist::builtin();
        let manifest = r.register(TargetBrowser::Edge, &host, &allow).unwrap();
        std::fs::remove_file(&manifest).unwrap();
        assert!(!r.is_registered(TargetBrowser::Edge));
        assert_eq!(r.health(TargetBrowser::Edge, Some(&host), &allow), RegistrationHealth::Broken);
        assert_eq!(r.repair(&host, &allow).unwrap(), vec![TargetBrowser::Edge]);
        assert_eq!(r.health(TargetBrowser::Edge, Some(&host), &allow), RegistrationHealth::Ready);
        // A manifest that names another host is this build's to repair too.
        let other = s.0.join("other-host");
        std::fs::write(&other, "").unwrap();
        r.register(TargetBrowser::Edge, &other, &allow).unwrap();
        assert_eq!(r.health(TargetBrowser::Edge, Some(&host), &allow), RegistrationHealth::OtherHost);
        // Browsers never set up stay that way.
        assert_eq!(r.repair(&host, &allow).unwrap(), vec![TargetBrowser::Edge]);
        assert!(!r.is_registered(TargetBrowser::Firefox));
    }

    #[test]
    fn registering_again_replaces_the_link_and_refuses_a_bad_host() {
        let (_s, r) = scratch("again");
        let host = std::env::current_exe().unwrap();
        let allow = Allowlist::builtin();
        let first = r.register(TargetBrowser::Brave, &host, &allow).unwrap();
        let second = r.register(TargetBrowser::Brave, &host, &allow).unwrap();
        assert_eq!(first, second);
        assert_eq!(r.registered_manifest(TargetBrowser::Brave), Some(second));
        assert!(matches!(r.register(TargetBrowser::Brave, Path::new("relative/host"), &allow), Err(RegistrationError::RelativeHost)));
        assert!(matches!(r.register(TargetBrowser::Brave, Path::new("/no/such/voltget-host"), &allow), Err(RegistrationError::MissingHost(_))));
    }

    #[test]
    fn installed_detection_never_panics() {
        for b in TargetBrowser::ALL {
            let _ = b.installed();
        }
    }

    /// A browser this user never started gets nothing: no folder, no link,
    /// no manifest. One started later is registered, and only its hosts
    /// folder is made (0700); its configuration folder keeps its own mode.
    #[test]
    fn only_a_browser_this_user_has_started_is_registered() {
        let (s, r) = bare_scratch("started");
        let host = std::env::current_exe().unwrap();
        let allow = Allowlist::builtin();
        let user = s.0.join("user");
        for b in TargetBrowser::ALL {
            match r.register(b, &host, &allow) {
                Err(RegistrationError::NotSetUp(which, root)) => {
                    assert_eq!(which, b);
                    assert_eq!(Some(root), r.config_root(b));
                }
                other => panic!("{b:?}: {other:?}"),
            }
            assert!(!r.is_registered(b));
            assert_eq!(r.health(b, Some(&host), &allow), RegistrationHealth::Absent);
        }
        assert!(!user.exists(), "no folder was made for a browser never started");
        assert!(!s.0.join("manifests").exists(), "no manifest either");
        // Nothing set up: nothing to repair, and no error.
        assert_eq!(r.repair(&host, &allow).unwrap(), Vec::<TargetBrowser>::new());

        // Chromium is started: its folder appears, mode 0755 as a umask leaves it.
        let root = user.join("config/chromium");
        std::fs::create_dir_all(&root).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let manifest = r.register(TargetBrowser::Chromium, &host, &allow).unwrap();
        assert!(r.is_registered(TargetBrowser::Chromium));
        assert_eq!(manifest.file_name().unwrap(), "com.voltget.native.chromium-browser.json");
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&root.join("NativeMessagingHosts")), 0o700);
            assert_eq!(mode(&root), 0o755, "the browser's own folder is left as it is");
            assert_eq!(mode(&manifest), 0o600, "nobody else can change which program it names");
        }
        for b in TargetBrowser::ALL.into_iter().filter(|b| *b != TargetBrowser::Chromium) {
            assert!(!r.is_registered(b), "{b:?}");
        }
        assert_eq!(TargetBrowser::from_id("chromium"), Some(TargetBrowser::Chromium));
        assert_eq!(TargetBrowser::Chromium.family(), BrowserFamily::Chromium);

        // Its profile removed and its link gone: repair passes it by.
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(r.health(TargetBrowser::Chromium, Some(&host), &allow), RegistrationHealth::Broken);
        assert_eq!(r.repair(&host, &allow).unwrap(), Vec::<TargetBrowser>::new());
        assert!(!root.exists(), "repair made no folder for it");
    }

    /// Snap and Flatpak browsers are found by their data folders, and never
    /// registered: their sandbox cannot start the host.
    #[test]
    fn snap_and_flatpak_browsers_are_found_not_registered() {
        let (s, r) = bare_scratch("sandboxed");
        let home = s.0.join("home");
        assert_eq!(sandboxed_browsers_in(&home), Vec::new());
        for dir in ["snap/firefox/common", "snap/chromium", "snap/hello", ".var/app/com.google.Chrome", ".var/app/org.gimp.GIMP"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        // A file where a folder would be is not a browser.
        std::fs::create_dir_all(home.join(".var/app")).unwrap();
        std::fs::write(home.join(".var/app/org.mozilla.firefox"), b"").unwrap();
        let found = sandboxed_browsers_in(&home);
        let got: Vec<(&str, Packaging)> = found.iter().map(|b| (b.id, b.packaging)).collect();
        assert_eq!(got, vec![("chromium", Packaging::Snap), ("firefox", Packaging::Snap), ("chrome", Packaging::Flatpak)]);
        assert_eq!(found[2].path, home.join(".var/app/com.google.Chrome"));
        for b in &found {
            assert!(TargetBrowser::ALL.iter().any(|t| t.id() == b.id), "{} is a browser VoltGet knows", b.id);
        }
        // Their data folders are not where a browser reads hosts: nothing is written there.
        let host = std::env::current_exe().unwrap();
        assert!(matches!(r.register(TargetBrowser::Firefox, &host, &Allowlist::builtin()), Err(RegistrationError::NotSetUp(..))));
        assert!(!home.join("snap/firefox/common/.mozilla").exists());
        // The real call never panics.
        let _ = sandboxed_browsers_found();
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// What a test created: its manifest directory (and the "legacy" one
    /// beside it) and its own registry root. All three go when the test
    /// ends, whether it passed or panicked.
    struct Scratch {
        dir: PathBuf,
        root: String,
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
            let _ = std::fs::remove_dir_all(self.dir.with_extension("legacy"));
            let _ = reg::delete_key(&self.root);
        }
    }

    fn temp() -> Scratch {
        // The clock alone collides between parallel tests (100 ns ticks).
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = format!(
            "{}-{}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        Scratch {
            dir: std::env::temp_dir().join(format!("voltget-reg-{}-{n}", std::process::id())),
            root: format!(r"Software\VoltGetTest-reg-{n}"),
        }
    }

    #[test]
    fn registers_each_browser_with_exact_ids_and_unregisters_only_itself() {
        let scratch = temp();
        let (dir, root) = (scratch.dir.clone(), scratch.root.clone());
        let r = Registrar::under_test_root(&dir, root.clone());
        let host = std::env::current_exe().unwrap();
        let allow = Allowlist::builtin();

        for b in TargetBrowser::ALL {
            let path = r.register(b, &host, &allow).unwrap();
            if b.has_own_key() {
                assert_eq!(r.registered_manifest(b), Some(path.clone()));
            } else {
                assert!(r.is_registered(b), "{b:?} reads a key that works");
            }
            let m: HostManifest = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(m.name, HOST_NAME);
            assert_eq!(m.kind, "stdio");
            assert_eq!(PathBuf::from(&m.path), host);
            if b == TargetBrowser::Firefox {
                assert_eq!(m.allowed_extensions.as_deref(), Some(&["voltget@voltget.app".to_string()][..]));
                assert!(m.allowed_origins.is_none());
            } else {
                let origins = m.allowed_origins.unwrap();
                assert_eq!(origins.len(), 1);
                assert!(!origins[0].contains('*'));
                assert!(m.allowed_extensions.is_none());
            }
        }

        // A sibling host under the same parent survives our unregister.
        let sibling = format!(r"{}\com.example.other", TargetBrowser::Chrome.hosts_key().replacen("Software", &root, 1));
        reg::set_default_value(&sibling, r"C:\other.json").unwrap();

        r.unregister(TargetBrowser::Chrome).unwrap();
        assert!(!r.is_registered(TargetBrowser::Chrome));
        assert!(r.is_registered(TargetBrowser::Brave), "Brave has its own registration");
        assert!(r.is_registered(TargetBrowser::Edge), "other browsers untouched");
        assert_eq!(reg::get_default_value(&sibling).as_deref(), Some(r"C:\other.json"));
        // Each browser's manifest is its own: removing Chrome leaves Edge's.
        assert!(r.manifest_path(TargetBrowser::Edge).exists());

        for b in TargetBrowser::ALL {
            r.unregister(b).unwrap();
        }
        assert!(!r.manifest_path(TargetBrowser::Edge).exists());
        assert!(!r.manifest_path(TargetBrowser::Firefox).exists());
        reg::delete_key(&root).unwrap();
    }


    fn states(r: &Registrar) -> Vec<(TargetBrowser, bool)> {
        TargetBrowser::ALL.iter().map(|b| (*b, r.is_registered(*b))).collect()
    }

    fn only(set: &[TargetBrowser]) -> Vec<(TargetBrowser, bool)> {
        TargetBrowser::ALL.iter().map(|b| (*b, set.contains(b))).collect()
    }

    /// Chrome and Brave are separate products: setting up or removing one
    /// never changes what the other reports, although Brave also reads
    /// Chrome's key on Windows.
    #[test]
    fn chrome_and_brave_are_set_up_and_removed_independently() {
        use TargetBrowser::{Brave, Chrome};
        let scratch = temp();
        let (dir, root) = (scratch.dir.clone(), scratch.root.clone());
        let r = Registrar::under_test_root(&dir, root.clone());
        let host = std::env::current_exe().unwrap();
        let allow = Allowlist::builtin();
        let chrome_key = r.key_path(Chrome);

        // A: Chrome only.
        r.register(Chrome, &host, &allow).unwrap();
        assert_eq!(states(&r), only(&[Chrome]));
        r.unregister(Chrome).unwrap();
        assert_eq!(states(&r), only(&[]));
        assert_eq!(reg::get_default_value(&chrome_key), None);

        // B: Brave only. Chrome's key exists (Brave reads it) but Chrome is not set up.
        r.register(Brave, &host, &allow).unwrap();
        assert_eq!(states(&r), only(&[Brave]));
        assert!(r.key_resolves(&chrome_key));

        // C: both.
        r.register(Chrome, &host, &allow).unwrap();
        assert_eq!(states(&r), only(&[Chrome, Brave]));

        // D: removing Brave leaves Chrome.
        r.unregister(Brave).unwrap();
        assert_eq!(states(&r), only(&[Chrome]));
        assert_eq!(reg::get_default_value(&r.key_path(Brave)), None);

        // E: removing Chrome leaves Brave, whose shared key now names its own manifest.
        r.register(Brave, &host, &allow).unwrap();
        assert_eq!(states(&r), only(&[Chrome, Brave]));
        r.unregister(Chrome).unwrap();
        assert_eq!(states(&r), only(&[Brave]));
        assert_eq!(reg::get_default_value(&chrome_key).map(PathBuf::from), Some(r.manifest_path(Brave)));

        // F: the state is on disk and in the registry, so a new registrar
        // (a restarted app) reads the same thing.
        r.register(Chrome, &host, &allow).unwrap();
        let again = Registrar::under_test_root(&dir, root.clone());
        assert_eq!(states(&again), only(&[Chrome, Brave]));

        for b in TargetBrowser::ALL {
            r.unregister(b).unwrap();
        }
        assert_eq!(states(&r), only(&[]));
        assert_eq!(reg::get_default_value(&chrome_key), None, "the shared key goes with its last user");
        reg::delete_key(&root).unwrap();
    }

    /// Opera and Vivaldi read only Chrome's key: each is still its own
    /// target, and the key is shared by reference with Chrome and Brave.
    #[test]
    fn opera_and_vivaldi_share_chromes_key_and_are_set_up_on_their_own() {
        use TargetBrowser::{Brave, Chrome, Opera, Vivaldi};
        let scratch = temp();
        let (dir, root) = (scratch.dir.clone(), scratch.root.clone());
        let r = Registrar::under_test_root(&dir, root.clone());
        let host = std::env::current_exe().unwrap();
        let allow = Allowlist::builtin();
        let chrome_key = r.key_path(Chrome);
        assert_eq!(r.key_path(Opera), chrome_key);
        assert_eq!(r.key_path(Vivaldi), chrome_key);

        // Opera alone: the key exists for it, and Chrome is not set up.
        r.register(Opera, &host, &allow).unwrap();
        assert_eq!(states(&r), only(&[Opera]));
        assert!(r.key_resolves(&chrome_key));
        assert_eq!(r.health(Opera, Some(&host), &allow), RegistrationHealth::Ready);
        assert_eq!(r.health(Chrome, Some(&host), &allow), RegistrationHealth::Absent);

        // Chrome and Vivaldi join; the working key is left where it points.
        r.register(Chrome, &host, &allow).unwrap();
        r.register(Vivaldi, &host, &allow).unwrap();
        assert_eq!(states(&r), only(&[Chrome, Opera, Vivaldi]));

        // Removing Opera leaves the other two working.
        r.unregister(Opera).unwrap();
        assert_eq!(states(&r), only(&[Chrome, Vivaldi]));
        assert!(r.key_resolves(&chrome_key));

        // Removing Chrome hands the key to Vivaldi, then Vivaldi's removal
        // takes it; Brave never appeared.
        r.unregister(Chrome).unwrap();
        assert_eq!(states(&r), only(&[Vivaldi]));
        assert_eq!(reg::get_default_value(&chrome_key).map(PathBuf::from), Some(r.manifest_path(Vivaldi)));
        r.unregister(Vivaldi).unwrap();
        assert_eq!(states(&r), only(&[]));
        assert_eq!(reg::get_default_value(&chrome_key), None);
        assert!(!r.is_registered(Brave));
        reg::delete_key(&root).unwrap();
    }

    /// A machine set up before browsers had their own manifests keeps working,
    /// and its old shared registration becomes Chrome's and Edge's own.
    #[test]
    fn a_shared_family_manifest_is_adopted_by_the_browsers_pointing_at_it() {
        let scratch = temp();
        let (dir, root) = (scratch.dir.clone(), scratch.root.clone());
        let r = Registrar::under_test_root(&dir, root.clone());
        let host = std::env::current_exe().unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let shared = r.family_manifest_path("chromium");
        let m = HostManifest::for_browser(TargetBrowser::Chrome, &host, &Allowlist::builtin());
        std::fs::write(&shared, serde_json::to_vec(&m).unwrap()).unwrap();
        for b in [TargetBrowser::Chrome, TargetBrowser::Edge] {
            reg::set_default_value(&r.key_path(b), &shared.to_string_lossy()).unwrap();
        }

        assert_eq!(r.adopt_family_manifests().unwrap(), 2);
        // Opera and Vivaldi read Chrome's key, but that key said Chrome.
        assert_eq!(states(&r), only(&[TargetBrowser::Chrome, TargetBrowser::Edge]));
        assert!(!shared.exists(), "nothing points at the shared manifest any more");
        assert_eq!(r.adopt_family_manifests().unwrap(), 0);

        for b in TargetBrowser::ALL {
            r.unregister(b).unwrap();
        }
        reg::delete_key(&root).unwrap();
    }

    #[test]
    fn health_says_what_is_wrong_and_repair_fixes_only_what_was_set_up() {
        let scratch = temp();
        let r = Registrar::under_test_root(&scratch.dir, scratch.root.clone());
        let allow = Allowlist::builtin();
        let host = std::env::current_exe().unwrap();
        assert_eq!(r.health(TargetBrowser::Edge, Some(&host), &allow), RegistrationHealth::Absent);
        r.register(TargetBrowser::Edge, &host, &allow).unwrap();
        assert_eq!(r.health(TargetBrowser::Edge, Some(&host), &allow), RegistrationHealth::Ready);
        assert_eq!(r.health(TargetBrowser::Edge, None, &allow), RegistrationHealth::Ready);

        // Another VoltGet's host (a copy elsewhere): named, and repairable.
        let other = scratch.dir.join("other-host.exe");
        std::fs::copy(&host, &other).unwrap();
        r.register(TargetBrowser::Firefox, &other, &allow).unwrap();
        assert_eq!(r.health(TargetBrowser::Firefox, Some(&host), &allow), RegistrationHealth::OtherHost);
        // ... and once that copy is gone, its host is missing.
        std::fs::remove_file(&other).unwrap();
        assert_eq!(r.health(TargetBrowser::Firefox, Some(&host), &allow), RegistrationHealth::HostMissing);

        // A build whose allow-list differs.
        let mut wider = allow.clone();
        wider.chromium.push("abcdefghijklmnopabcdefghijklmnop".into());
        assert_eq!(r.health(TargetBrowser::Edge, Some(&host), &wider), RegistrationHealth::AllowlistChanged);

        // A key deleted behind VoltGet's back.
        reg::delete_key(&r.key_path(TargetBrowser::Edge)).unwrap();
        assert_eq!(r.health(TargetBrowser::Edge, Some(&host), &allow), RegistrationHealth::Broken);

        let repaired = r.repair(&host, &allow).unwrap();
        assert_eq!(repaired, vec![TargetBrowser::Edge, TargetBrowser::Firefox]);
        for b in TargetBrowser::ALL {
            let want = if matches!(b, TargetBrowser::Edge | TargetBrowser::Firefox) { RegistrationHealth::Ready } else { RegistrationHealth::Absent };
            assert_eq!(r.health(b, Some(&host), &allow), want, "{b:?}");
        }
        assert!(r.repair(&host, &allow).unwrap().is_empty(), "nothing left to repair");
    }

    #[test]
    fn installed_detection_never_panics() {
        // Whatever this machine has: the answer is a plain yes or no.
        for b in TargetBrowser::ALL {
            let _ = b.installed();
        }
    }

    #[test]
    fn refuses_a_relative_or_missing_host() {
        let scratch = temp();
        let (dir, root) = (scratch.dir.clone(), scratch.root.clone());
        let r = Registrar::under_test_root(&dir, root.clone());
        let allow = Allowlist::builtin();
        assert!(matches!(
            r.register(TargetBrowser::Chrome, Path::new("voltget-nm-host.exe"), &allow),
            Err(RegistrationError::RelativeHost)
        ));
        assert!(matches!(
            r.register(TargetBrowser::Chrome, Path::new(r"C:\nope\voltget-nm-host.exe"), &allow),
            Err(RegistrationError::MissingHost(_))
        ));
        assert_eq!(r.registered_manifest(TargetBrowser::Chrome), None);
        reg::delete_key(&root).unwrap();
    }

    #[test]
    fn production_keys_are_the_documented_per_user_paths() {
        let r = Registrar::user(std::env::temp_dir());
        assert_eq!(
            r.key_path(TargetBrowser::Chrome),
            r"Software\Google\Chrome\NativeMessagingHosts\com.voltget.native"
        );
        // Brave shares Chrome's key on Windows: validated, not assumed.
        assert_eq!(
            r.key_path(TargetBrowser::Brave),
            r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.voltget.native"
        );
        // Brave on Windows reads Chrome's key as well as its own.
        assert_eq!(TargetBrowser::Brave.reads(), &[TargetBrowser::Brave.hosts_key(), TargetBrowser::Chrome.hosts_key()]);
        assert_eq!(
            r.key_path(TargetBrowser::Firefox),
            r"Software\Mozilla\NativeMessagingHosts\com.voltget.native"
        );
    }
}
