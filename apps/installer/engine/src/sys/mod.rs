// SPDX-License-Identifier: AGPL-3.0-only
//! Windows, as the engine uses it.
//!
//! [`System`] is the one value the transaction touches the machine through:
//! the registry roots, the known folders, the browser registrar, and whether
//! permissions are applied. [`System::real`] is the machine; [`System::sandbox`]
//! puts every folder under a scratch directory and both registry hives under
//! a private HKCU key, so a complete install, upgrade, rollback and uninstall
//! run in tests and QA against the real APIs without touching this PC's
//! VoltGet, browsers, Start Menu or Windows keys.

use std::path::{Path, PathBuf};

use voltget_browser::registration::Registrar;

use crate::names;
use crate::scope::Places;

pub mod acl;
pub mod fs;
pub mod pipe;
pub mod proc;
pub mod reg;
pub mod rm;
pub mod shell;

pub use reg::Registry;

pub struct System {
    pub reg: Registry,
    pub places: Places,
    /// Where this user's native-messaging manifests live.
    pub manifest_dir: PathBuf,
    /// This user's VoltGet data folder (whether VoltGet ran here before).
    pub app_data: PathBuf,
    /// Apply Program Files' DACL to a machine folder outside it. Off in a
    /// sandbox: the test user must be able to clean up.
    pub protect_dirs: bool,
    /// Tests only: who stands in for Administrators ([`acl::Lock`]).
    #[cfg(test)]
    pub(crate) test_lock: Option<acl::Lock>,
    sandbox_root: Option<PathBuf>,
}

impl System {
    pub fn real() -> Result<System, String> {
        let places = shell::places()?;
        Ok(System {
            reg: Registry::system(),
            manifest_dir: places.local_app_data.join(names::APP_DATA).join("native-messaging"),
            app_data: places.roaming_app_data.join(names::APP_DATA),
            places,
            protect_dirs: true,
            #[cfg(test)]
            test_lock: None,
            sandbox_root: None,
        })
    }

    /// Everything under `root` (an absolute folder) and a registry sandbox
    /// named `id`.
    pub fn sandbox(root: &Path, id: &str) -> System {
        let places = Places::under(root);
        System {
            reg: Registry::sandbox(id),
            manifest_dir: places.local_app_data.join(names::APP_DATA).join("native-messaging"),
            app_data: places.roaming_app_data.join(names::APP_DATA),
            places,
            protect_dirs: false,
            #[cfg(test)]
            test_lock: None,
            sandbox_root: Some(root.to_path_buf()),
        }
    }

    /// Who a machine install's folder belongs to: Administrators.
    pub(crate) fn lock(&self) -> acl::Lock {
        #[cfg(test)]
        if let Some(l) = &self.test_lock {
            return l.clone();
        }
        acl::Lock::machine()
    }

    pub fn is_sandbox(&self) -> bool {
        self.sandbox_root.is_some()
    }

    /// The app's own browser registrar, writing where this system writes.
    pub fn registrar(&self) -> Registrar {
        if self.is_sandbox() {
            // Registrar replaces the leading "Software" of each browser key.
            Registrar::under_test_root(&self.manifest_dir, format!(r"{}\Software", self.reg.user_prefix()))
        } else {
            Registrar::user(&self.manifest_dir)
        }
    }

    /// Remove a sandbox: its folder and its registry key.
    pub fn remove_sandbox(self) -> Result<(), String> {
        let root = self.sandbox_root.ok_or("not a sandbox")?;
        self.reg.remove_sandbox()?;
        std::fs::remove_dir_all(&root).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e.to_string()) })
    }
}
