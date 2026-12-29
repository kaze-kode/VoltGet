// SPDX-License-Identifier: AGPL-3.0-only
//! Installs a VoltGet `.deb` update, as root (Linux; `launch::linux`).
//!
//! Started by VoltGet through `pkexec` after the user gave the system their
//! password: `voltget-install-update <package> <version> <signature>`. What
//! it is given comes from a user's own folder and is trusted for nothing:
//!
//! 1. The package is copied to a folder only root can write.
//! 2. The copy's signature is verified with the key built into this program,
//!    for exactly that version.
//! 3. It must be the `voltget` package for this system, newer than the one
//!    installed.
//! 4. `apt-get` installs the copy, with its dependencies.
//!
//! No option, path or name of anything else is taken, and nothing is read
//! from the environment.

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(match linux::run() {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("voltget-install-update: {why}");
            1
        }
    });
}

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, OpenOptions};
    use std::io::{self, Read, Seek};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    use std::path::Path;
    use std::process::{Command, Stdio};

    use voltget_update::manifest::{MAX_PACKAGE_BYTES, MAX_SIGNATURE_LEN};
    use voltget_update::verify::verify_file;
    use voltget_update::{AppVersion, Target, TrustedKey};

    const FOLDER: &str = "/var/cache/voltget-update";

    /// The same public key as VoltGet's own (`updater.json`, or the build
    /// variable a test build sets).
    fn key() -> Result<TrustedKey, String> {
        let file: serde_json::Value = serde_json::from_str(include_str!("../../../../apps/desktop/src-tauri/updater.json")).map_err(|e| e.to_string())?;
        let text = option_env!("VOLTGET_UPDATER_PUBKEY").or(file["pubkey"].as_str()).unwrap_or_default().trim();
        if text.is_empty() {
            return Err("this build has no update key".into());
        }
        TrustedKey::from_tauri(text).map_err(|e| e.to_string())
    }

    fn tool(program: &str) -> Command {
        let mut c = Command::new(program);
        c.env_clear().env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin").env("LC_ALL", "C").env("DEBIAN_FRONTEND", "noninteractive").current_dir("/").stdin(Stdio::null());
        c
    }

    fn says(c: &mut Command) -> Result<String, String> {
        let out = c.output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn run() -> Result<(), String> {
        let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.into_string().map_err(|_| "an argument is not text".to_string())).collect::<Result<_, _>>()?;
        let [package, version, signature] = args.as_slice() else { return Err("usage: voltget-install-update <package> <version> <signature>".into()) };
        // SAFETY: a plain query.
        if unsafe { libc::geteuid() } != 0 {
            return Err("only root installs packages".into());
        }
        let version = AppVersion::parse(version).map_err(|e| e.to_string())?;
        if signature.len() > MAX_SIGNATURE_LEN {
            return Err("the signature is too long".into());
        }
        let key = key()?;
        // SAFETY: this process's own setting.
        unsafe { libc::umask(0o022) };

        match fs::DirBuilder::new().mode(0o755).create(FOLDER) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(format!("{FOLDER}: {e}")),
            _ => {}
        }
        let m = fs::symlink_metadata(FOLDER).map_err(|e| e.to_string())?;
        if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
            return Err(format!("{FOLDER} is not root's own folder"));
        }
        let copy = Path::new(FOLDER).join(format!("voltget_{version}_amd64.deb"));
        let done = install(package, &version, signature, &key, &copy);
        let _ = fs::remove_file(&copy);
        done
    }

    fn install(package: &str, version: &AppVersion, signature: &str, key: &TrustedKey, copy: &Path) -> Result<(), String> {
        let e = |what: &'static str| move |e: io::Error| format!("{what}: {e}");
        // Never waits on a pipe, never follows a link.
        let from = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(package).map_err(e("the package"))?;
        let m = from.metadata().map_err(e("the package"))?;
        if !m.is_file() || m.len() > MAX_PACKAGE_BYTES {
            return Err("the package is not a file of a sensible size".into());
        }
        let _ = fs::remove_file(copy);
        let mut to = OpenOptions::new().read(true).write(true).create_new(true).mode(0o644).open(copy).map_err(e("the copy"))?;
        io::copy(&mut from.take(MAX_PACKAGE_BYTES), &mut to).map_err(e("the copy"))?;
        to.sync_all().map_err(e("the copy"))?;
        // What is verified is the copy, read back from its start.
        to.rewind().map_err(e("the copy"))?;
        verify_file(&mut to, signature, key, version, Target::LINUX_X64_DEB.magic).map_err(|e| e.to_string())?;
        drop(to);

        let field = |f: &str| says(tool("dpkg-deb").arg("-f").arg(copy).arg(f));
        if field("Package")? != "voltget" || field("Version")? != version.to_string() || field("Architecture")? != "amd64" {
            return Err("the package is not this VoltGet version for this system".into());
        }
        let installed = says(tool("dpkg-query").args(["-W", "-f=${Version}", "voltget"]))?;
        let installed = AppVersion::parse(&installed).map_err(|e| format!("the installed version: {e}"))?;
        if *version <= installed {
            return Err(format!("{installed} is installed; {version} is not newer"));
        }
        let status = tool("apt-get").args(["install", "-y", "-o", "DPkg::Lock::Timeout=120"]).arg(copy).stdout(Stdio::null()).status().map_err(e("apt-get"))?;
        if status.success() { Ok(()) } else { Err(format!("apt-get: {status}")) }
    }
}
