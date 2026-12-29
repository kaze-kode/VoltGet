// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's install engine.
//!
//! The engine knows how to install, upgrade and remove VoltGet; it shows
//! nothing. `VoltGet-Setup.exe` puts the approved UI over it, its elevated
//! helper drives the machine-wide half of an *All users* install with it, and
//! `uninstall.exe` removes with it.
//!
//! * [`scope`]: Just me / All users, default folders, folder rules.
//! * [`payload`]: the embedded, hashed files and their manifest.
//! * [`plan`]: the operations of one install, by stage, with their weight.
//! * [`txn`]: running them as a transaction: journal, progress, cancel,
//!   rollback, commit.
//! * [`existing`]: what is installed already, and which installs conflict.
//! * [`helper`]: what the elevated helper accepts, and nothing more.
//! * [`lang`]: the installer's seventeen languages and the one VoltGet's
//!   first launch reads.
//! * [`uninstall`][]: removal.
//! * [`sys`]: Windows (registry, shell, ACLs, Restart Manager, pipes).
//!
//! Docs: `docs/INSTALLER-ENGINEERING.md`.

use serde::{Deserialize, Serialize};

pub mod existing;
pub mod helper;
pub mod lang;
pub mod payload;
pub mod plan;
pub mod scope;
pub mod sys;
pub mod txn;
pub mod uninstall;

/// The five stages the Installing screen shows, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    CoreEngine,
    NetworkLayer,
    BrowserIntegration,
    SystemIntegration,
    FinalConfiguration,
}

impl Stage {
    pub const ALL: [Stage; 5] = [Stage::CoreEngine, Stage::NetworkLayer, Stage::BrowserIntegration, Stage::SystemIntegration, Stage::FinalConfiguration];

    /// The name the Installing screen shows.
    pub fn label(self) -> &'static str {
        match self {
            Stage::CoreEngine => "Core Engine",
            Stage::NetworkLayer => "Network Layer",
            Stage::BrowserIntegration => "Browser Integration",
            Stage::SystemIntegration => "System Integration",
            Stage::FinalConfiguration => "Final Configuration",
        }
    }

    pub fn index(self) -> usize {
        Stage::ALL.iter().position(|s| *s == self).unwrap()
    }
}

/// Where a registry value lives: the user's hive or the machine's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hive {
    User,
    Machine,
}

impl From<scope::Scope> for Hive {
    fn from(s: scope::Scope) -> Hive {
        match s {
            scope::Scope::User => Hive::User,
            scope::Scope::Machine => Hive::Machine,
        }
    }
}

/// A registry value. The installer writes strings and DWORDs only; `Raw` is
/// any other value it found and must be able to put back exactly (a value
/// another installer wrote into a key this one replaces).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegValue {
    Sz(String),
    Dword(u32),
    Raw { ty: u32, data: String },
}

/// The product's registry and file names, in one place.
pub mod names {
    /// The uninstall entry, in HKCU or HKLM by scope. The same key name
    /// Tauri's NSIS installer used, so an earlier install is found and
    /// taken over rather than duplicated.
    pub const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet";
    /// The toast identity (`apps/desktop/src-tauri/src/toast.rs` AUMID_KEY).
    pub const AUMID: &str = "com.voltget.desktop";
    pub const AUMID_KEY: &str = r"Software\Classes\AppUserModelId\com.voltget.desktop";
    /// Start with Windows (`autostart.rs` RUN_KEY / VALUE / STARTUP).
    pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    pub const APPROVED_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    pub const RUN_VALUE: &str = "VoltGet";
    pub const STARTUP_ARG: &str = "--startup";
    /// The folder the NSIS installer remembered (Tauri's MANUPRODUCTKEY).
    pub const NSIS_FOLDER_KEY: &str = r"Software\VoltGet\VoltGet";
    pub const VOLTGET_KEY: &str = r"Software\VoltGet";
    pub const APP_EXE: &str = "VoltGet.exe";
    pub const UNINSTALL_EXE: &str = "uninstall.exe";
    pub const ICON: &str = "notification-icon.png";
    pub const HOST_EXE: &str = "voltget-nm-host.exe";
    pub const SHORTCUT: &str = "VoltGet.lnk";
    /// The install record: what this installer placed, for the uninstaller.
    pub const RECORD: &str = "voltget-install.json";
    /// The transaction's working folder inside the install folder.
    pub const WORK_DIR: &str = ".voltget-setup";
    /// In `WORK_DIR`, while an install is under way (or was cut off).
    pub const JOURNAL: &str = "journal.json";
    /// The app's per-user data folder (`tauri.conf.json` identifier).
    pub const APP_DATA: &str = "com.voltget.desktop";
}
