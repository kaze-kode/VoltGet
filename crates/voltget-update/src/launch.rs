// SPDX-License-Identifier: AGPL-3.0-only
//! Starting the verified installer (Windows); [`linux`] installs in place.
//!
//! The same contract the official Tauri updater uses for an NSIS package:
//! the installer runs **passively** (`/P`: a progress window, no questions),
//! in **update mode** (`/UPDATE`: install over the current copy without
//! uninstalling it first, keeping shortcuts, the Run entry and app data) and
//! **restarts VoltGet** when it is done (`/R`). The installer itself closes
//! any VoltGet still running before it replaces files.
//!
//! The process is created directly, with fixed arguments — no shell, no
//! `cmd /C`, no PowerShell, and nothing from a manifest, a URL or release
//! notes on the command line. The executable is the staged package, whose
//! name VoltGet chose and whose handle is still held open.

use std::process::Command;

use crate::stage::StagedPackage;

/// The installer's arguments. Constants, and nothing else.
pub const INSTALLER_ARGS: [&str; 3] = ["/P", "/UPDATE", "/R"];

/// Start the installer and return once it is running. The caller exits
/// VoltGet next; the installer waits for nothing from it.
pub fn start_installer(package: &StagedPackage) -> std::io::Result<()> {
    let mut cmd = Command::new(&package.path);
    cmd.args(INSTALLER_ARGS);
    if let Some(dir) = package.path.parent() {
        cmd.current_dir(dir);
    }
    // Not waited for: VoltGet is about to exit, and the installer is what
    // outlives it.
    cmd.spawn().map(drop)
}

/// Linux: what this copy of VoltGet is, and how it is replaced.
///
/// * **The `.deb`** belongs to the package manager and to root. VoltGet asks
///   the system (polkit's own password window) to run one small program from
///   the package, `voltget-install-update`. That program trusts nothing it
///   is given: it copies the package where only root can write, verifies
///   VoltGet's signature again with the key it was built with, and hands it
///   to `apt-get`.
/// * **The unpacked `.tar.gz`** is the user's own folder. The new files are
///   unpacked beside the old ones inside it, tried, and exchanged one by one
///   with the old, each in one step; a failure exchanges them back. Files
///   that are not VoltGet's stay where they are.
/// * **Anything else** (a distribution's own package, a folder the user
///   cannot write) is not VoltGet's to update.
#[cfg(target_os = "linux")]
pub mod linux {
    use std::ffi::CString;
    use std::io::{Error, Result};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use crate::stage::StagedPackage;

    /// Where the `.deb` puts VoltGet.
    pub const PACKAGE_DIR: &str = "/usr/lib/voltget";
    /// The program that installs a `.deb` update, as root.
    pub const INSTALLER: &str = "/usr/lib/voltget/voltget-install-update";
    const PKEXEC: &str = "/usr/bin/pkexec";
    const PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";
    /// In VoltGet's folder, while an update is being put in place.
    const WORK: &str = ".voltget-update";

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Installed {
        Package,
        Folder(PathBuf),
        Other,
    }

    fn c(p: &Path) -> Result<CString> {
        CString::new(p.as_os_str().as_bytes()).map_err(Error::other)
    }

    /// What the copy of VoltGet running from `exe` is.
    pub fn installed(exe: &Path) -> Installed {
        let Some(dir) = exe.parent() else { return Installed::Other };
        if dir == Path::new(PACKAGE_DIR) {
            let ours = Path::new(INSTALLER).is_file() && Path::new(PKEXEC).is_file();
            return if ours { Installed::Package } else { Installed::Other };
        }
        let portable = ["install-user.sh", "voltget-cli", "media/manifest.json"].iter().all(|f| dir.join(f).is_file());
        // SAFETY: plain queries.
        let mine = std::fs::metadata(dir).is_ok_and(|m| m.uid() == unsafe { libc::geteuid() })
            && c(dir).is_ok_and(|d| unsafe { libc::access(d.as_ptr(), libc::W_OK | libc::X_OK) } == 0);
        if portable && mine { Installed::Folder(dir.to_path_buf()) } else { Installed::Other }
    }

    /// Install a verified `.deb`. Returns once the package manager is done;
    /// refused or dismissed at the password, nothing has changed.
    pub fn install_package(package: &StagedPackage) -> Result<()> {
        let done = Command::new(PKEXEC)
            .arg(INSTALLER)
            .arg(&package.path)
            .arg(package.version.to_string())
            .arg(&package.signature)
            .stdin(Stdio::null())
            .output()?;
        if done.status.success() {
            return Ok(());
        }
        let why: String = String::from_utf8_lossy(&done.stderr).trim().chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect();
        Err(Error::other(format!("{}: {why}", done.status)))
    }

    /// Put a verified `.tar.gz` in the place of the files in `dir`.
    pub fn replace_folder(package: &mut StagedPackage, dir: &Path) -> Result<()> {
        let work = dir.join(WORK);
        clear(&work)?;
        std::fs::create_dir(&work)?;
        let new = work.join("new");
        std::fs::create_dir(&new)?;
        let done = unpack(package, &new).and_then(|()| try_it(&new)).and_then(|()| exchange_all(&new, &work.join("old"), dir));
        // Either way: the files that are not in use now.
        if let Err(e) = clear(&work) {
            tracing::warn!(error = %e, "the update's leftovers stay in {WORK}");
        }
        done
    }

    /// Remove what an update that was stopped halfway left.
    pub fn clear(work: &Path) -> Result<()> {
        match std::fs::symlink_metadata(work) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(work),
            Ok(_) => std::fs::remove_file(work),
        }
    }

    /// From the handle the signature was checked through, not from a name.
    fn unpack(package: &mut StagedPackage, to: &Path) -> Result<()> {
        let from = package.file()?.try_clone()?;
        let s = Command::new("tar")
            .args(["-xzf", "-", "--strip-components=1", "--no-same-owner", "-C"])
            .arg(to)
            .env_clear()
            .env("PATH", PATH)
            .stdin(Stdio::from(from))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if s.success() { Ok(()) } else { Err(Error::other(format!("unpacking: {s}"))) }
    }

    /// Whether the new programs start on this system at all (a newer C
    /// library than it has, for one, would show here and not afterwards).
    fn try_it(new: &Path) -> Result<()> {
        if !new.join("voltget").is_file() {
            return Err(Error::other("the package holds no voltget"));
        }
        let s = Command::new(new.join("voltget-cli")).arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
        if s.success() { Ok(()) } else { Err(Error::other(format!("the new version does not start here: {s}"))) }
    }

    enum Moved {
        Exchanged(PathBuf, PathBuf),
        /// A file system that cannot exchange: the old one was put aside.
        Aside { aside: PathBuf, place: PathBuf, new: PathBuf },
        Added(PathBuf, PathBuf),
    }

    fn exchange_all(new: &Path, old: &Path, dir: &Path) -> Result<()> {
        std::fs::create_dir(old)?;
        let mut names: Vec<_> = std::fs::read_dir(new)?.map(|e| e.map(|e| e.file_name())).collect::<Result<_>>()?;
        // The program itself last: until then a restart is the old version.
        names.sort_by_key(|n| (n == "voltget", n.clone()));
        let mut moved = Vec::new();
        for n in names {
            let (from, place) = (new.join(&n), dir.join(&n));
            let one = match std::fs::symlink_metadata(&place) {
                Err(_) => std::fs::rename(&from, &place).map(|()| Moved::Added(from, place)),
                Ok(_) => match exchange(&from, &place) {
                    Ok(()) => Ok(Moved::Exchanged(from, place)),
                    Err(_) => aside(&from, &place, &old.join(&n)),
                },
            };
            match one {
                Ok(m) => moved.push(m),
                Err(e) => {
                    for m in moved.into_iter().rev() {
                        let back = match &m {
                            Moved::Exchanged(a, b) => exchange(a, b),
                            Moved::Aside { aside, place, new } => std::fs::rename(place, new).and_then(|()| std::fs::rename(aside, place)),
                            Moved::Added(from, place) => std::fs::rename(place, from),
                        };
                        if let Err(e) = back {
                            tracing::error!(error = %e, "a file of the previous version could not be put back");
                        }
                    }
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn aside(from: &Path, place: &Path, aside: &Path) -> Result<Moved> {
        std::fs::rename(place, aside)?;
        if let Err(e) = std::fs::rename(from, place) {
            std::fs::rename(aside, place)?;
            return Err(e);
        }
        Ok(Moved::Aside { aside: aside.into(), place: place.into(), new: from.into() })
    }

    /// Two names change places in one step: there is no moment without either.
    fn exchange(a: &Path, b: &Path) -> Result<()> {
        let (a, b) = (c(a)?, c(b)?);
        // SAFETY: two NUL-terminated paths, alive for the call.
        match unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), libc::RENAME_EXCHANGE) } {
            0 => Ok(()),
            _ => Err(Error::last_os_error()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn scratch(tag: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("voltget-replace-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(d.join("w/new/media")).unwrap();
            d
        }
        fn put(p: PathBuf, s: &str) {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        }
        fn read(p: PathBuf) -> String {
            std::fs::read_to_string(p).unwrap_or_default()
        }

        #[test]
        fn every_file_of_the_new_version_takes_its_place_and_the_users_own_stay() {
            let d = scratch("ok");
            for (f, s) in [("voltget", "1"), ("media/x", "1"), ("notes.txt", "mine")] {
                put(d.join(f), s);
            }
            for (f, s) in [("voltget", "2"), ("media/x", "2"), ("added", "2")] {
                put(d.join("w/new").join(f), s);
            }
            exchange_all(&d.join("w/new"), &d.join("w/old"), &d).unwrap();
            assert_eq!([read(d.join("voltget")), read(d.join("media/x")), read(d.join("added")), read(d.join("notes.txt"))], ["2", "2", "2", "mine"]);
            let _ = std::fs::remove_dir_all(d);
        }

        #[test]
        fn a_failure_partway_puts_everything_back() {
            // SAFETY: a plain query. Root writes anywhere: nothing would fail.
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            use std::os::unix::fs::PermissionsExt;
            let d = scratch("back");
            for f in ["voltget", "media/x"] {
                put(d.join(f), "1");
                put(d.join("w/new").join(f), "2");
            }
            put(d.join("w/new/added"), "2");
            // A folder that may not be moved (its `..` cannot be rewritten).
            put(d.join("w/new/stuck/x"), "2");
            put(d.join("stuck/x"), "1");
            for p in ["w/new/stuck", "stuck"] {
                std::fs::set_permissions(d.join(p), std::fs::Permissions::from_mode(0o500)).unwrap();
            }
            let failed = exchange_all(&d.join("w/new"), &d.join("w/old"), &d);
            for p in ["w/new/stuck", "stuck"] {
                std::fs::set_permissions(d.join(p), std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            assert!(failed.is_err());
            assert_eq!([read(d.join("voltget")), read(d.join("media/x")), read(d.join("stuck/x"))], ["1", "1", "1"]);
            assert!(!d.join("added").exists());
            let _ = std::fs::remove_dir_all(d);
        }

        #[test]
        fn only_a_folder_of_ones_own_or_the_package_is_updated() {
            let d = scratch("kind");
            assert_eq!(installed(&d.join("voltget")), Installed::Other);
            for f in ["install-user.sh", "voltget-cli", "media/manifest.json"] {
                put(d.join(f), "");
            }
            assert_eq!(installed(&d.join("voltget")), Installed::Folder(d.clone()));
            assert_eq!(installed(Path::new("/opt/voltget/voltget")), Installed::Other);
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arguments_are_the_nsis_update_contract_and_only_that() {
        assert_eq!(INSTALLER_ARGS, ["/P", "/UPDATE", "/R"]);
        for a in INSTALLER_ARGS {
            assert!(!a.contains(' ') && !a.contains('"') && !a.contains('&') && !a.contains('%'));
        }
    }
}
