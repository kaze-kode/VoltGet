// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's uninstaller (`uninstall.exe` in the install folder).
//!
//! * Just me: removes the program and this user's registrations. No UAC.
//! * All users: the machine part (Program Files, HKLM, the common Start Menu
//!   and Public Desktop) runs in a copy of this program elevated by UAC — the
//!   one in the protected install folder, never a temporary copy — and the
//!   person's own registrations are removed afterwards, unelevated, for them.
//!   Declining UAC removes nothing.
//!
//! Never removed: any user's VoltGet data (settings, the job store, history,
//! credentials, torrent state) and their downloads.
//!
//! `/S`: silent (exit code 0 removed, 1 failed, 3 elevation declined,
//! 5 VoltGet running). `--elevated-machine` is the elevated part; it acts only
//! on the folder it runs from, and only if that folder is the machine's
//! registered VoltGet.
//!
//! Its dialogs speak the language this install recorded (as the NSIS
//! uninstaller did), else Windows' display language, else English: the
//! setup's own catalogs (`voltget_installer::lang`).

#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};

use voltget_installer::lang::{self, Language};
use voltget_installer::scope::{same_path, Scope};
use voltget_installer::sys::shell::{self, Elevation};
use voltget_installer::sys::{rm, System};
use voltget_installer::{existing, names, uninstall, Hive};
use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_DELAY_UNTIL_REBOOT};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_RIGHT, MB_RTLREADING, MB_YESNO};

/// The files a pre-record (NSIS) install placed, for a folder with no record.
const KNOWN: [&str; 4] = ["VoltGet.exe", "voltget-cli.exe", "voltget-nm-host.exe", "notification-icon.png"];

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn dialog(l: Language, key: &str, style: u32) -> i32 {
    let (t, c) = (wide(&lang::text(l, key)), wide(&lang::text(l, "uninstall.title")));
    let rtl = if lang::rtl(l) { MB_RIGHT | MB_RTLREADING } else { 0 };
    unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), style | rtl) }
}

fn ask(l: Language, key: &str) -> bool {
    dialog(l, key, MB_YESNO | MB_ICONQUESTION) == IDYES
}

fn tell(l: Language, key: &str, warn: bool) {
    dialog(l, key, MB_OK | if warn { MB_ICONWARNING } else { MB_ICONINFORMATION });
}

/// A QA build's mark. scripts/build-setup.mjs refuses to ship a binary that
/// carries it.
#[cfg(feature = "sandbox")]
pub static QA_BUILD_MARK: &str = "VOLTGET-QA-SANDBOX-BUILD";

/// The machine, or (QA builds only) VoltGet Setup's sandbox.
fn system() -> Result<System, String> {
    #[cfg(feature = "sandbox")]
    if let Some(root) = std::env::var_os("VOLTGET_SETUP_SANDBOX") {
        std::hint::black_box(QA_BUILD_MARK);
        return Ok(System::sandbox(Path::new(&root), "setup-qa"));
    }
    System::real()
}

/// Whether this is the elevated part. A QA sandbox has no UAC: its machine
/// part runs as the invoker.
fn elevated(sys: &System) -> bool {
    shell::is_elevated() || (cfg!(feature = "sandbox") && sys.is_sandbox())
}

/// The machine part, through UAC (a QA sandbox: as the invoker, or declined
/// when VOLTGET_SETUP_TEST_UAC=decline).
fn run_elevated(me: &Path, params: &str) -> Elevation {
    #[cfg(feature = "sandbox")]
    {
        if std::env::var("VOLTGET_SETUP_TEST_UAC").as_deref() == Ok("decline") {
            return Elevation::Declined;
        }
        if std::env::var_os("VOLTGET_SETUP_SANDBOX").is_some() {
            return shell::run_as_invoker(me, params);
        }
    }
    shell::run_elevated(me, params)
}

/// Where this executable moves to so its folder can go: the temp folder (a
/// QA sandbox: its own root).
fn away_dir() -> PathBuf {
    #[cfg(feature = "sandbox")]
    if let Some(root) = std::env::var_os("VOLTGET_SETUP_TEST_AWAY").or_else(|| std::env::var_os("VOLTGET_SETUP_SANDBOX")) {
        return PathBuf::from(root);
    }
    std::env::temp_dir()
}

/// Which install this folder is: the machine's or this user's.
fn scope_of(sys: &System, dir: &Path) -> Option<Scope> {
    existing::find(sys).into_iter().find(|i| same_path(&i.dir, dir)).map(|i| i.scope)
}

/// Take this running executable out of the folder, so the folder can go
/// (unless `keep`: see `uninstall::keeps_folder`). What is returned is for
/// [`finish_later`], when this process is about to end.
fn remove_self(dir: &Path, keep: bool) -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    if !same_path(me.parent().unwrap_or(Path::new("")), dir) || !me.exists() {
        return None;
    }
    // Started from the folder itself, this process would keep it.
    let _ = std::env::set_current_dir(std::env::temp_dir());
    let away = away_dir().join(format!("voltget-uninstall-{}.exe", std::process::id()));
    if std::fs::rename(&me, &away).is_ok() {
        // Deleted at the next restart when allowed (elevated); otherwise the
        // next VoltGet Setup run clears it from the temp folder.
        at_restart(&away);
        if !keep {
            let _ = std::fs::remove_dir(dir);
        }
        return None;
    }
    // The temp folder is on another drive, where nothing can be moved to:
    // uninstall.exe stayed for good, and with it the folder (RC4).
    let aside = uninstall::set_aside(dir, &me)?;
    if at_restart(&aside) {
        // In this order; a folder goes only when it is empty by then.
        at_restart(aside.parent()?);
        if !keep {
            at_restart(dir);
        }
        return None;
    }
    // Never a program in the temp folder with an administrator's rights.
    (!shell::is_elevated()).then_some(aside)
}

/// Have Windows delete `p` at the next restart (administrators only).
fn at_restart(p: &Path) -> bool {
    let w = wide(&p.to_string_lossy());
    // SAFETY: one NUL-terminated path that outlives the call; no target.
    unsafe { MoveFileExW(w.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) != 0 }
}

/// Start a copy in the temp folder that deletes `aside` once this ends. The
/// next VoltGet Setup run clears the copy.
fn finish_later(aside: &Path) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let temp = std::env::temp_dir();
    let copy = temp.join(format!("voltget-uninstall-{}.exe", std::process::id()));
    if std::fs::copy(aside, &copy).is_ok() {
        let _ = std::process::Command::new(&copy).arg(FINISH).arg(aside).current_dir(&temp).creation_flags(CREATE_NO_WINDOW).spawn();
    }
}

/// The argument of the copy [`finish_later`] starts, before the file.
const FINISH: &str = "--finish";

fn main() {
    // It elevates itself for an all-users removal: DLLs from System32 only
    // (SEC-07). Its dialogs need nothing else.
    shell::harden_dll_search();
    let mut given = std::env::args_os().skip(1);
    if given.next().is_some_and(|a| a == FINISH) {
        if let (Some(aside), Ok(me)) = (given.next(), std::env::current_exe()) {
            for _ in 0..120 {
                if uninstall::finish(Path::new(&aside), &me) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
        return;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let silent = args.iter().any(|a| a.eq_ignore_ascii_case("/S"));
    let elevated_part = args.iter().any(|a| a == "--elevated-machine");
    std::process::exit(run(silent, elevated_part));
}

fn run(silent: bool, elevated_part: bool) -> i32 {
    let Ok(me) = std::env::current_exe() else { return 1 };
    let dir: PathBuf = me.parent().map(Path::to_path_buf).unwrap_or_default();
    let sys = match system() {
        Ok(s) => s,
        Err(_) => return 1,
    };

    if elevated_part {
        // Only the folder this runs from, only if it is the machine's VoltGet.
        if !elevated(&sys) || scope_of(&sys, &dir) != Some(Scope::Machine) {
            return 1;
        }
        return match uninstall::remove_install(&sys, &dir, Scope::Machine, &KNOWN) {
            Ok(_) => {
                if let Some(aside) = remove_self(&dir, uninstall::keeps_folder(&sys, &dir, Scope::Machine)) {
                    finish_later(&aside);
                }
                0
            }
            Err(_) => 1,
        };
    }

    let Some(scope) = scope_of(&sys, &dir).or_else(|| uninstall::read_record(&dir).ok().map(|r| r.scope)) else {
        if !silent {
            tell(lang::display().unwrap_or(lang::ENGLISH), "uninstall.unregistered", true);
        }
        return 1;
    };
    // Read now: the removal takes the recorded language with it.
    let l = lang::recorded(&sys, Hive::from(scope)).or_else(lang::display).unwrap_or(lang::ENGLISH);

    if !silent {
        let q = match scope {
            Scope::User => "uninstall.confirm_user",
            Scope::Machine => "uninstall.confirm_machine",
        };
        if !ask(l, q) {
            return 1;
        }
    }

    // VoltGet running: ask it to close the way Windows does; never force it.
    let exes = [dir.join(names::APP_EXE), dir.join("voltget-cli.exe")];
    if rm::holders(&exes).map(|h| !h.is_empty()).unwrap_or(false) {
        let ok = !silent && ask(l, "uninstall.running_ask");
        if !ok || !rm::close_gracefully(&exes).unwrap_or(false) {
            if !silent {
                tell(l, "uninstall.still_running", true);
            }
            return 5;
        }
    }

    match scope {
        Scope::User => {
            if uninstall::remove_install(&sys, &dir, Scope::User, &KNOWN).is_err() {
                if !silent {
                    tell(l, "uninstall.failed", true);
                }
                return 1;
            }
        }
        Scope::Machine => {
            if shell::is_elevated() {
                if uninstall::remove_install(&sys, &dir, Scope::Machine, &KNOWN).is_err() {
                    return 1;
                }
            } else {
                match run_elevated(&me, "--elevated-machine") {
                    Elevation::Started(p) => {
                        if p.wait(None) != Some(0) {
                            if !silent {
                                tell(l, "uninstall.failed_machine", true);
                            }
                            return 1;
                        }
                    }
                    Elevation::Declined => {
                        if !silent {
                            tell(l, "uninstall.declined", true);
                        }
                        return 3;
                    }
                    Elevation::Failed(_) => return 1,
                }
            }
        }
    }
    // This person's own registrations, as them.
    let _ = uninstall::remove_mine(&sys, &dir);
    let rest = remove_self(&dir, uninstall::keeps_folder(&sys, &dir, scope));
    if !silent {
        tell(l, "uninstall.done", false);
    }
    if let Some(aside) = rest {
        finish_later(&aside);
    }
    0
}
