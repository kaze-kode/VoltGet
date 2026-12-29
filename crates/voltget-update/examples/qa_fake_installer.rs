// SPDX-License-Identifier: AGPL-3.0-only
//! Stands in for the NSIS installer during QA of the running app.
//!
//! VoltGet starts the staged, verified package exactly as it would start a
//! real installer. This program records how it was started, then — as the
//! real one does with `/R` — starts VoltGet again, telling a development
//! build it is now the version this "installer" carried (read from its own
//! staged file name). That exercises the whole hand-over: verification,
//! the clean shutdown, the arguments, the relaunch, the single instance and
//! the "updated" recovery, without installing anything.
//!
//! Environment (inherited from the app under QA):
//! * `VOLTGET_QA_INSTALLER_LOG` — where to append what happened.
//! * `VOLTGET_QA_RELAUNCH` — the VoltGet executable to start afterwards.

use std::io::Write;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let me = std::env::current_exe().unwrap_or_default();
    let name = me.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // VoltGet-<version>-setup.exe, as VoltGet names a staged package.
    let version = name.strip_prefix("VoltGet-").and_then(|r| r.strip_suffix("-setup.exe")).map(str::to_string);

    let log = |line: &str| {
        if let Some(path) = std::env::var_os("VOLTGET_QA_INSTALLER_LOG") {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{line}");
            }
        }
    };
    log(&format!("started name={name} args={:?} cwd={:?}", &args[1..], std::env::current_dir().ok()));
    log(&format!("version={}", version.as_deref().unwrap_or("?")));

    // The real installer waits for VoltGet to close, closing it itself if
    // it must. Give the app time to finish its clean shutdown.
    std::thread::sleep(std::time::Duration::from_secs(3));

    if args.iter().any(|a| a == "/R") {
        if let (Some(exe), Some(v)) = (std::env::var_os("VOLTGET_QA_RELAUNCH"), version) {
            let started = std::process::Command::new(&exe).env("VOLTGET_DEV_UPDATE_VERSION", &v).spawn();
            log(&format!("relaunch={exe:?} as={v} ok={}", started.is_ok()));
        }
    }
    log("done");
}
