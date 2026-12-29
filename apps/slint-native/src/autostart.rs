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

use crate::error::UiError as BridgeError;

/// The argument the Run value passes.
pub const STARTUP: &str = "--startup";

/// The Run value's name.
#[cfg_attr(target_os = "linux", allow(dead_code))]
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
            let with = if cfg!(windows) { "with Windows" } else { "when you sign in" };
            return Err(format!("this copy of VoltGet cannot start {with} ({refusal:?})"));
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

/// Where this system keeps the sign-in launch: the registry's Run value on
/// Windows, the XDG autostart entry on Linux ([`xdg`]).
#[cfg(not(target_os = "linux"))]
fn user_store() -> Registry {
    Registry::user()
}

#[cfg(target_os = "linux")]
fn user_store() -> xdg::Autostart {
    xdg::Autostart::user()
}

/// The user's registry.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub struct Registry {
    run_key: String,
    approved_key: String,
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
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
    if repair(&user_store(), &exe, allowed) {
        tracing::info!(exe = %exe.display(), "startup registration now points at this copy of VoltGet");
    }
}

/// Whether VoltGet starts at sign-in now (Options › General).
pub fn is_on() -> bool {
    let (exe, allowed) = this_exe();
    status(&user_store(), &exe, allowed).enabled
}

/// Turn starting at sign-in on or off.
pub fn turn(on: bool) -> Result<(), String> {
    let (exe, allowed) = this_exe();
    set(&user_store(), &exe, allowed, on)
}

pub async fn autostart_get() -> Status {
    let (exe, allowed) = this_exe();
    status(&user_store(), &exe, allowed)
}

pub async fn autostart_set(enabled: bool) -> Result<Status, BridgeError> {
    let (exe, allowed) = this_exe();
    let store = user_store();
    set(&store, &exe, allowed, enabled).map_err(|message| BridgeError { kind: "autostart", message })?;
    Ok(status(&store, &exe, allowed))
}

/// Start at sign-in on Linux: the XDG autostart entry
/// `$XDG_CONFIG_HOME/autostart/com.voltget.desktop.desktop` (an absolute
/// `XDG_CONFIG_HOME`, else `~/.config`), which GNOME, KDE Plasma, Xfce and
/// the others start at sign-in. As the Run value on Windows, the file *is*
/// the setting.
///
/// VoltGet's own entry carries `X-VoltGet-Autostart=1`: only a regular file
/// with that mark is read as the setting or ever removed, and a link there is
/// never followed. It is written whole (a temporary file, then a rename) with
/// mode 0644, in a folder made 0700 when it is missing.
#[cfg(target_os = "linux")]
pub mod xdg {
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    /// The entry's name: the application id, as the package's own entry.
    pub const FILE: &str = "com.voltget.desktop.desktop";
    /// The key that marks the entry as VoltGet's own.
    pub const MARK_KEY: &str = "X-VoltGet-Autostart";
    /// The most of an entry that is read.
    const MAX: u64 = 64 * 1024;

    /// The user's configuration folder: an absolute `XDG_CONFIG_HOME`, else
    /// `$HOME/.config` (the XDG Base Directory rule: a relative value is ignored).
    pub fn config_home(xdg: Option<&std::ffi::OsStr>, home: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
        if let Some(x) = xdg.map(PathBuf::from).filter(|p| p.is_absolute()) {
            return Some(x);
        }
        home.map(PathBuf::from).filter(|p| p.is_absolute()).map(|h| h.join(".config"))
    }

    /// One argument of an `Exec` line, quoted as the Desktop Entry
    /// specification says: in double quotes, with `"`, `` ` ``, `$` and `\`
    /// escaped by a backslash, and a literal `%` written `%%`.
    pub fn exec_quote(arg: &str) -> String {
        let mut s = String::with_capacity(arg.len() + 2);
        s.push('"');
        for c in arg.chars() {
            match c {
                '"' | '`' | '$' | '\\' => {
                    s.push('\\');
                    s.push(c);
                }
                '%' => s.push_str("%%"),
                c => s.push(c),
            }
        }
        s.push('"');
        s
    }

    /// A value of type `string` as written in the file: a backslash is `\\`.
    fn escape_value(s: &str) -> String {
        s.replace('\\', "\\\\")
    }

    /// A `string` value as read: `\s`, `\n`, `\t`, `\r` and `\\`.
    fn unescape_value(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut it = s.chars();
        while let Some(c) = it.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match it.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(o) => out.push(o),
                None => out.push('\\'),
            }
        }
        out
    }

    /// The program of an `Exec` line VoltGet wrote: one quoted path, then
    /// `--startup` and nothing else.
    pub fn exec_program(exec: &str) -> Option<PathBuf> {
        let exec = unescape_value(exec);
        let rest = exec.trim_start().strip_prefix('"')?;
        let mut out = String::new();
        let mut it = rest.chars();
        loop {
            match it.next()? {
                '\\' => out.push(it.next()?),
                '"' => break,
                '%' => {
                    if it.next()? != '%' {
                        return None;
                    }
                    out.push('%');
                }
                c => out.push(c),
            }
        }
        let tail: String = it.collect();
        (tail.trim() == super::STARTUP && !out.is_empty()).then(|| PathBuf::from(out))
    }

    /// A key's value in the `[Desktop Entry]` group.
    pub fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
        let mut in_entry = false;
        for line in text.lines() {
            let l = line.trim();
            if l.starts_with('[') {
                in_entry = l == "[Desktop Entry]";
                continue;
            }
            if !in_entry || l.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = l.split_once('=') {
                if k.trim() == key {
                    return Some(v.trim());
                }
            }
        }
        None
    }

    /// The entry for `exe`, started with `--startup` (the Windows Run
    /// value's argument: with "Start minimized" on, that launch stays in the
    /// notification area, `autostart::start_mode`).
    pub fn entry(exe: &Path) -> Result<String, String> {
        let p = exe.to_str().ok_or("the program's path is not text")?;
        if !exe.is_absolute() || p.chars().any(char::is_control) {
            return Err("the program's path cannot be written in a sign-in entry".into());
        }
        Ok(format!(
            "[Desktop Entry]\nType=Application\nVersion=1.0\nName=VoltGet\nComment=Download files, videos and torrents\nExec={} {}\nIcon=com.voltget.desktop\nTerminal=false\nStartupNotify=false\nX-GNOME-Autostart-enabled=true\nHidden=false\n{MARK_KEY}=1\n",
            escape_value(&exec_quote(p)),
            super::STARTUP
        ))
    }

    /// The user's autostart folder.
    pub struct Autostart {
        dir: Option<PathBuf>,
    }

    impl Autostart {
        pub fn user() -> Self {
            Self::at(config_home(std::env::var_os("XDG_CONFIG_HOME").as_deref(), std::env::var_os("HOME").as_deref()))
        }

        /// Under another configuration folder: for tests, which must never
        /// touch the user's own.
        pub fn at(config: Option<PathBuf>) -> Self {
            Self { dir: config.map(|c| c.join("autostart")) }
        }

        pub fn file(&self) -> Option<PathBuf> {
            self.dir.as_ref().map(|d| d.join(FILE))
        }

        /// The entry's text when it is VoltGet's own: a regular file, opened
        /// without following a link, and marked.
        fn ours(&self) -> Option<String> {
            let f = self.file()?;
            let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&f).ok()?;
            let meta = file.metadata().ok()?;
            if !meta.is_file() || meta.len() > MAX {
                return None;
            }
            let mut text = String::new();
            Read::by_ref(&mut file).take(MAX).read_to_string(&mut text).ok()?;
            (value(&text, MARK_KEY) == Some("1")).then_some(text)
        }

        fn write(&self, exe: &Path) -> Result<(), String> {
            let dir = self.dir.as_ref().ok_or("there is no home folder to keep the sign-in entry in")?;
            let text = entry(exe)?;
            if std::fs::symlink_metadata(dir).is_err() {
                std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
            }
            let tmp = dir.join(format!(".{FILE}.{}.tmp", std::process::id()));
            // a leftover of an earlier attempt (removing a link removes only the link)
            let _ = std::fs::remove_file(&tmp);
            let done = (|| -> std::io::Result<()> {
                let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o644).custom_flags(libc::O_NOFOLLOW).open(&tmp)?;
                // the mode itself, whatever the umask
                f.set_permissions(std::fs::Permissions::from_mode(0o644))?;
                f.write_all(text.as_bytes())?;
                f.sync_all()?;
                std::fs::rename(&tmp, dir.join(FILE))
            })();
            if let Err(e) = done {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("writing the sign-in entry: {e}"));
            }
            Ok(())
        }
    }

    impl super::Store for Autostart {
        /// VoltGet's own entry, when it is on, as the Run value it stands for.
        fn run_value(&self) -> Option<String> {
            let text = self.ours()?;
            let off = value(&text, "Hidden").is_some_and(|v| v.eq_ignore_ascii_case("true")) || value(&text, "X-GNOME-Autostart-enabled").is_some_and(|v| v.eq_ignore_ascii_case("false"));
            if off {
                return None;
            }
            let exec = value(&text, "Exec").unwrap_or_default();
            // an Exec VoltGet did not write reads as another copy's (`stale`), and is rewritten by `repair`
            Some(exec_program(exec).map(|p| super::command_line(&p)).unwrap_or_else(|| exec.to_string()))
        }

        fn set_run_value(&self, command: &str) -> Result<(), String> {
            let exe = super::target_of(command).ok_or("not a command VoltGet writes")?;
            self.write(&exe)
        }

        /// Only VoltGet's own marked entry is removed; anything else there is left alone.
        fn delete_run_value(&self) -> Result<(), String> {
            if self.ours().is_none() {
                return Ok(());
            }
            let Some(f) = self.file() else { return Ok(()) };
            match std::fs::remove_file(&f) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("removing the sign-in entry: {e}")),
            }
        }

        /// No separate "turned off" switch is read: a desktop's own off
        /// (`Hidden=true`) reads as off.
        fn approved(&self) -> Option<bool> {
            None
        }

        fn delete_approved(&self) -> Result<(), String> {
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::{set, status, Store};
        use super::*;

        fn base(name: &str) -> PathBuf {
            let d = std::env::temp_dir().join(format!("voltget-autostart-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            d
        }

        #[test]
        fn the_config_folder_is_an_absolute_xdg_config_home_or_home_config() {
            use std::ffi::OsStr;
            assert_eq!(config_home(Some(OsStr::new("/x/cfg")), Some(OsStr::new("/home/u"))), Some(PathBuf::from("/x/cfg")));
            assert_eq!(config_home(Some(OsStr::new("rel/cfg")), Some(OsStr::new("/home/u"))), Some(PathBuf::from("/home/u/.config")));
            assert_eq!(config_home(None, Some(OsStr::new("/home/u"))), Some(PathBuf::from("/home/u/.config")));
            assert_eq!(config_home(None, None), None);
        }

        #[test]
        fn exec_is_quoted_as_the_spec_says_and_read_back() {
            for p in ["/usr/lib/voltget/voltget", "/opt/Volt Get/voltget", "/home/u/a$b`c\\d\"e%f/voltget"] {
                let line = escape_value(&format!("{} {}", exec_quote(p), crate::autostart::STARTUP));
                assert_eq!(exec_program(&line), Some(PathBuf::from(p)), "{line}");
            }
            assert_eq!(exec_quote("/a b/$x"), "\"/a b/\\$x\"");
            assert_eq!(exec_quote("/a%b"), "\"/a%%b\"");
            assert_eq!(exec_program("\"/usr/bin/voltget\" --startup --evil"), None);
            assert_eq!(exec_program("/usr/bin/voltget --startup"), None);
        }

        #[test]
        fn on_writes_a_marked_entry_0644_and_off_removes_only_it() {
            let cfg = base("onoff");
            let store = Autostart::at(Some(cfg.clone()));
            let exe = Path::new("/usr/lib/voltget/voltget");
            assert!(!status(&store, exe, Ok(())).enabled);
            set(&store, exe, Ok(()), true).unwrap();
            let f = store.file().unwrap();
            let text = std::fs::read_to_string(&f).unwrap();
            assert!(text.contains("Exec=\"/usr/lib/voltget/voltget\" --startup\n"), "{text}");
            for line in ["X-GNOME-Autostart-enabled=true", "Hidden=false", "X-VoltGet-Autostart=1", "Type=Application"] {
                assert!(text.lines().any(|l| l == line), "{line}: {text}");
            }
            assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o644);
            assert_eq!(std::fs::metadata(cfg.join("autostart")).unwrap().permissions().mode() & 0o777, 0o700);
            let s = status(&store, exe, Ok(()));
            assert!(s.enabled && !s.stale && !s.blocked, "{s:?}");
            assert!(status(&store, Path::new("/elsewhere/voltget"), Ok(())).stale);
            // no temporary file is left behind
            assert_eq!(std::fs::read_dir(cfg.join("autostart")).unwrap().count(), 1);
            set(&store, exe, Ok(()), false).unwrap();
            assert!(!f.exists());
            // a file that is not VoltGet's is neither read as on nor removed
            std::fs::write(&f, "[Desktop Entry]\nType=Application\nExec=voltget\n").unwrap();
            assert!(!status(&store, exe, Ok(())).enabled);
            store.delete_run_value().unwrap();
            assert!(f.exists());
            // a desktop's own off reads as off
            std::fs::write(&f, entry(exe).unwrap().replace("Hidden=false", "Hidden=true")).unwrap();
            assert!(!status(&store, exe, Ok(())).enabled);
            std::fs::remove_dir_all(&cfg).unwrap();
        }

        #[test]
        fn a_link_there_is_never_followed_nor_removed() {
            let cfg = base("link");
            let store = Autostart::at(Some(cfg.clone()));
            let dir = cfg.join("autostart");
            std::fs::create_dir_all(&dir).unwrap();
            let target = cfg.join("elsewhere.desktop");
            std::fs::write(&target, entry(Path::new("/usr/lib/voltget/voltget")).unwrap()).unwrap();
            let f = store.file().unwrap();
            std::os::unix::fs::symlink(&target, &f).unwrap();
            assert_eq!(store.run_value(), None, "a link is not read");
            store.delete_run_value().unwrap();
            assert!(std::fs::symlink_metadata(&f).is_ok() && target.exists(), "neither the link nor its target removed");
            // turning on replaces the link itself, never writing through it
            set(&store, Path::new("/usr/lib/voltget/voltget"), Ok(()), true).unwrap();
            assert!(std::fs::symlink_metadata(&f).unwrap().file_type().is_file());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), entry(Path::new("/usr/lib/voltget/voltget")).unwrap());
            std::fs::remove_dir_all(&cfg).unwrap();
        }

        #[test]
        fn a_refused_copy_writes_nothing() {
            let cfg = base("refused");
            let store = Autostart::at(Some(cfg.clone()));
            assert!(set(&store, Path::new("/usr/lib/voltget/voltget"), Err(crate::autostart::Refusal::DevelopmentBuild), true).is_err());
            assert!(!cfg.exists());
        }
    }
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

// Linux keeps its sign-in entry in `xdg`; these stand in for `Registry` off Windows.
#[cfg(not(windows))]
#[cfg_attr(target_os = "linux", allow(dead_code))]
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
