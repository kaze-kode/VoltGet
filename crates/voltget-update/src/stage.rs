// SPDX-License-Identifier: AGPL-3.0-only
//! The staging folder: where an update package is downloaded, verified and
//! kept until it is installed.
//!
//! The folder is VoltGet's own (`<app data>/state/updates`). Nothing from a
//! manifest reaches a path: file names are built from a parsed version and
//! a fixed pattern, so a release cannot name a file, a folder or a
//! traversal. The folder itself must not be a link, and a staged package is
//! opened without following one.
//!
//! A package is downloaded to `VoltGet-<v>-setup.exe.part`, the one name an
//! interrupted download can be resumed from, and is renamed to
//! `VoltGet-<v>-setup.exe` after its signature has verified. When that name
//! cannot be used (an antivirus still holds a file just deleted there), an
//! attempt falls back to `VoltGet-<v>-setup.exe.<attempt>.part`, a fresh
//! name that is never resumed. A `.part` file is never offered, verified
//! for installing or started: only a promoted package is. That first
//! check decides Ready; it is not what makes installing safe (another
//! process of the same user could replace the file afterwards). What does is
//! the check just before installing: through a handle that refuses writers,
//! renamers and deleters for as long as it is open, so the file that was
//! checked is the file the installer starts from. A restart checks again
//! too.
//!
//! [`Staging::sweep`] removes what is no longer wanted: partial packages,
//! packages for other versions, and nothing that does not match the
//! pattern — the folder never grows, and cleaning it can never take a file
//! VoltGet did not write.

use std::fs::{self, File};
use std::path::{Path, PathBuf};

use crate::manifest::{Asset, Target};
use crate::verify::{self, TrustedKey};
use crate::version::AppVersion;
use crate::{FaultCode, Result, UpdateError};

const PREFIX: &str = "VoltGet-";
const STEM: &str = "-setup";
const PART: &str = ".part";

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// The staging folder.
#[derive(Debug, Clone)]
pub struct Staging {
    dir: PathBuf,
    target: Target,
}

/// A verified package, held open so it cannot change before it is used.
#[derive(Debug)]
pub struct StagedPackage {
    pub path: PathBuf,
    pub version: AppVersion,
    pub size: u64,
    /// Its verified signature, for an installer that checks again itself.
    pub signature: String,
    /// Kept for its lifetime. On Windows no other process may write, rename
    /// or delete the file while this is open; elsewhere it is the file that
    /// was verified, whatever its name comes to point at.
    guard: File,
}

impl StagedPackage {
    /// The verified file itself, at its start.
    pub fn file(&mut self) -> std::io::Result<&mut File> {
        use std::io::Seek;
        self.guard.rewind()?;
        Ok(&mut self.guard)
    }
}

fn storage(why: impl Into<String>) -> UpdateError {
    UpdateError::new(FaultCode::Storage, why)
}

/// Whether `meta` describes a link or other reparse point.
fn is_link(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

impl Staging {
    /// Use `dir`, creating it. Refused if it is a link or not a folder.
    pub fn open(dir: impl Into<PathBuf>, target: Target) -> Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|e| storage(format!("creating the staging folder: {e}")))?;
        let meta = fs::symlink_metadata(&dir).map_err(|e| storage(format!("reading the staging folder: {e}")))?;
        if is_link(&meta) || !meta.is_dir() {
            return Err(storage("the staging folder is a link or not a folder"));
        }
        Ok(Self { dir, target })
    }

    /// `VoltGet-1.2.3-setup.exe`, `-setup.deb`, …
    fn name(&self, v: &AppVersion) -> String {
        format!("{PREFIX}{v}{STEM}{}", self.target.suffix)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn package_path(&self, v: &AppVersion) -> PathBuf {
        self.dir.join(self.name(v))
    }

    /// The partial download of `v` that a later attempt may resume.
    pub fn resumable_part_path(&self, v: &AppVersion) -> PathBuf {
        self.dir.join(format!("{}{PART}", self.name(v)))
    }

    /// A new partial-download name for `v`. `attempt` is any number unique
    /// to this download attempt.
    pub fn part_path(&self, v: &AppVersion, attempt: u64) -> PathBuf {
        self.dir.join(format!("{}.{attempt:016x}{PART}", self.name(v)))
    }

    /// A verified partial download becomes the package.
    pub fn promote(&self, part: &Path, v: &AppVersion) -> Result<PathBuf> {
        if part.parent() != Some(self.dir.as_path()) {
            return Err(storage("a partial download outside the staging folder"));
        }
        let to = self.package_path(v);
        let _ = fs::remove_file(&to);
        // An antivirus looking at the new file can hold it for a moment.
        let mut tries = 0;
        loop {
            match fs::rename(part, &to) {
                Ok(()) => return Ok(to),
                Err(e) if tries < 5 && e.raw_os_error() == Some(32) => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(200 * tries));
                }
                Err(e) => return Err(storage(format!("keeping the verified package: {e}"))),
            }
        }
    }

    /// Remove `v`'s package and every partial download.
    pub fn discard(&self, v: &AppVersion) {
        let _ = fs::remove_file(self.package_path(v));
        self.sweep(None);
    }

    /// Remove every staged file except `keep`'s finished package. Only
    /// regular files named by this module's pattern are touched. Returns
    /// how many were removed.
    pub fn sweep(&self, keep: Option<&AppVersion>) -> usize {
        self.sweep_keeping(keep, None)
    }

    /// [`sweep`](Self::sweep), also keeping `partial`'s resumable partial
    /// download.
    pub fn sweep_keeping(&self, keep: Option<&AppVersion>, partial: Option<&AppVersion>) -> usize {
        let Ok(entries) = fs::read_dir(&self.dir) else { return 0 };
        let keep = keep.map(|v| self.name(v));
        let partial = partial.map(|v| format!("{}{PART}", self.name(v)));
        let mut removed = 0;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !self.ours(name) || keep.as_deref() == Some(name) || partial.as_deref() == Some(name) {
                continue;
            }
            // `DirEntry::metadata` does not follow links on Windows.
            let Ok(meta) = entry.metadata() else { continue };
            if is_link(&meta) || !meta.is_file() {
                continue;
            }
            if fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
        removed
    }

    /// Open `v`'s staged package, check its size, its signature and its
    /// SHA-256 — through a handle that shuts out writers and deleters (on
    /// Windows) and does not follow a link.
    pub fn open_verified(&self, v: &AppVersion, asset: &Asset, key: &TrustedKey) -> Result<StagedPackage> {
        self.open_verified_at(self.package_path(v), v, asset, key)
    }

    /// The same, for a partial download before it is promoted.
    pub fn open_verified_at(&self, path: PathBuf, v: &AppVersion, asset: &Asset, key: &TrustedKey) -> Result<StagedPackage> {
        if path.parent() != Some(self.dir.as_path()) {
            return Err(storage("a package outside the staging folder"));
        }
        let mut file = open_exclusive(&path)?;
        let meta = file.metadata().map_err(|e| storage(format!("reading the staged package: {e}")))?;
        if is_link(&meta) || !meta.is_file() {
            return Err(storage("the staged package is a link"));
        }
        let size = meta.len();
        if size != asset.size {
            return Err(UpdateError::new(FaultCode::SizeMismatch, format!("the package is {size} bytes, the release says {}", asset.size)));
        }
        let sha256 = verify::verify_file(&mut file, &asset.signature, key, v, self.target.magic)?;
        if sha256 != asset.sha256 {
            return Err(UpdateError::new(FaultCode::HashMismatch, format!("the package's SHA-256 is {sha256}, the release says {}", asset.sha256)));
        }
        Ok(StagedPackage { path, version: v.clone(), size, signature: asset.signature.clone(), guard: file })
    }

    /// Whether a file name is one this module writes for this target.
    fn ours(&self, name: &str) -> bool {
        let Some(rest) = name.strip_prefix(PREFIX) else { return false };
        let rest = match rest.strip_suffix(PART) {
            // `…-setup.exe.<16 hex>.part`, or the plain `…-setup.exe.part`.
            Some(r) => match r.rsplit_once('.') {
                Some((head, tag)) if tag.len() == 16 && tag.bytes().all(|b| b.is_ascii_hexdigit()) => head,
                _ => r,
            },
            None => rest,
        };
        rest.strip_suffix(self.target.suffix).and_then(|r| r.strip_suffix(STEM)).is_some_and(|v| AppVersion::parse(v).is_ok())
    }
}

#[cfg(windows)]
fn open_exclusive(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    std::fs::OpenOptions::new()
        .read(true)
        // Others may read (the installer, Defender); nobody may write,
        // rename or delete it while VoltGet holds this.
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| storage(format!("opening the staged package: {e}")))
}

#[cfg(not(windows))]
fn open_exclusive(path: &Path) -> Result<File> {
    // No sharing modes here: what is installed is read from this handle, or
    // verified again by whoever installs it.
    if fs::symlink_metadata(path).is_ok_and(|m| is_link(&m)) {
        return Err(storage("the staged package is a link"));
    }
    File::open(path).map_err(|e| storage(format!("opening the staged package: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voltget-update-stage-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn names_come_from_the_version_alone() {
        let s = Staging::open(scratch("names"), Target::WINDOWS_X64).unwrap();
        let v = AppVersion::parse("1.2.3").unwrap();
        assert!(s.package_path(&v).ends_with("VoltGet-1.2.3-setup.exe"));
        assert!(s.part_path(&v, 0xab).ends_with("VoltGet-1.2.3-setup.exe.00000000000000ab.part"));
        assert!(s.package_path(&v).starts_with(s.dir()));
        for (t, name) in [(Target::LINUX_X64_DEB, "VoltGet-1.2.3-setup.deb"), (Target::LINUX_X64_TAR, "VoltGet-1.2.3-setup.tar.gz"), (Target::ANDROID_ARM64, "VoltGet-1.2.3-setup.apk")] {
            let other = Staging::open(s.dir(), t).unwrap();
            assert!(other.package_path(&v).ends_with(name));
            assert!(other.ours(name) && !s.ours(name), "{name}");
        }
        let _ = fs::remove_dir_all(s.dir());
    }

    #[test]
    fn sweep_removes_only_its_own_files() {
        let s = Staging::open(scratch("sweep"), Target::WINDOWS_X64).unwrap();
        let d = s.dir().to_path_buf();
        for n in [
            "VoltGet-1.0.0-setup.exe",
            "VoltGet-1.0.1-setup.exe.part",
            "VoltGet-1.0.1-setup.exe.00000000deadbeef.part",
            "VoltGet-1.0.1-setup.exe.xyz.part",
            "VoltGet-1.0.2-setup.exe",
            "user-notes.txt",
            "VoltGet-x-setup.exe",
            "VoltGet-1.0.0-setup.exe.bak",
        ] {
            fs::write(d.join(n), b"x").unwrap();
        }
        fs::create_dir(d.join("VoltGet-9.9.9-setup.exe")).unwrap();
        let keep = AppVersion::parse("1.0.2").unwrap();
        assert_eq!(s.sweep(Some(&keep)), 3);
        let mut left: Vec<String> = fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(
            left,
            [
                "VoltGet-1.0.0-setup.exe.bak",
                "VoltGet-1.0.1-setup.exe.xyz.part",
                "VoltGet-1.0.2-setup.exe",
                "VoltGet-9.9.9-setup.exe",
                "VoltGet-x-setup.exe",
                "user-notes.txt"
            ]
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_resumable_partial_is_kept_only_when_asked_for() {
        let s = Staging::open(scratch("keep-partial"), Target::WINDOWS_X64).unwrap();
        let v = AppVersion::parse("1.1.0").unwrap();
        let other = AppVersion::parse("1.0.9").unwrap();
        for p in [s.resumable_part_path(&v), s.resumable_part_path(&other), s.part_path(&v, 7)] {
            fs::write(p, b"MZ").unwrap();
        }
        assert_eq!(s.sweep_keeping(None, Some(&v)), 2);
        assert!(s.resumable_part_path(&v).exists());
        assert_eq!(s.sweep(None), 1, "a plain sweep takes it too");
        let _ = fs::remove_dir_all(s.dir());
    }

    #[test]
    fn a_missing_package_is_a_storage_fault() {
        let s = Staging::open(scratch("missing"), Target::WINDOWS_X64).unwrap();
        let v = AppVersion::parse("1.0.0").unwrap();
        let key = crate::testing::TestSigner::generate().key();
        let asset = Asset { url: String::new(), mirror_url: None, signature: "c2ln".into(), size: 1, sha256: "0".repeat(64) };
        assert_eq!(s.open_verified(&v, &asset, &key).unwrap_err().code, FaultCode::Storage);
        let outside = std::env::temp_dir().join("VoltGet-1.0.0-setup.exe");
        assert_eq!(s.open_verified_at(outside, &v, &asset, &key).unwrap_err().code, FaultCode::Storage);
        let _ = fs::remove_dir_all(s.dir());
    }
}
