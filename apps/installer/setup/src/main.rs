// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet Setup.
//!
//! One executable, four ways to run:
//!
//! * interactive: the approved window (Language, Welcome, Advanced Options,
//!   Installing, Complete), native (Slint), unelevated;
//! * passive (`/P /UPDATE /R`, the in-app updater): the Installing screen only;
//! * silent (`/S`): no window, an exit code;
//! * the elevated helper (`--elevated-helper …`): no window, started by UAC
//!   for an All users install, serving the engine's typed schema.
//!
//! See `docs/INSTALLER-ENGINEERING.md`.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod app;
mod cli;
mod flow;
mod frame;
mod helper_main;
mod i18n;
mod log;
mod text;

#[cfg(feature = "sandbox")]
use std::path::Path;

use voltget_installer::existing;
use voltget_installer::payload::Payload;

use voltget_installer::sys::{shell, System};
use voltget_installer::txn;

/// The payload (scripts/build-setup.mjs → voltget-pack → build.rs).
static PAYLOAD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/payload.bin"));

/// A QA build's mark. scripts/build-setup.mjs refuses to ship a binary that
/// carries it: a sandbox build writes into a sandbox and takes its payload
/// from a file.
#[cfg(feature = "sandbox")]
pub static QA_BUILD_MARK: &str = "VOLTGET-QA-SANDBOX-BUILD";

/// The machine, or (QA builds only) a sandbox.
pub fn system() -> Result<System, String> {
    #[cfg(feature = "sandbox")]
    if let Some(root) = std::env::var_os("VOLTGET_SETUP_SANDBOX") {
        std::hint::black_box(QA_BUILD_MARK);
        return Ok(System::sandbox(Path::new(&root), "setup-qa"));
    }
    System::real()
}

fn payload_bytes() -> &'static [u8] {
    #[cfg(feature = "sandbox")]
    if let Ok(p) = std::env::var("VOLTGET_SETUP_PAYLOAD_FILE") {
        if let Ok(b) = std::fs::read(p) {
            return Box::leak(b.into_boxed_slice());
        }
    }
    PAYLOAD
}

fn message_box(l: voltget_installer::lang::Language, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONSTOP, MB_OK, MB_RIGHT, MB_RTLREADING};
    let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (t, c) = (w(text), w(&i18n::text(l, "window.title")));
    let rtl = if voltget_installer::lang::rtl(l) { MB_RIGHT | MB_RTLREADING } else { 0 };
    unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_OK | MB_ICONSTOP | rtl) };
}

fn silent(sys: &System, payload: &Payload, args: &cli::Args) -> i32 {
    use cli::exit;
    let installed = existing::find(sys);
    let choice = if args.update {
        app::update_choice(sys, args)
    } else {
        None
    };
    let choice = choice.unwrap_or_else(|| {
        let scope = args.scope.unwrap_or_else(|| existing::default_scope(&installed));
        let fixed = existing::decide(&installed, scope, &payload.manifest.version).fixed_dir().cloned();
        flow::Choice {
            scope,
            dir: args.dir.clone().or_else(|| fixed.map(|d| d.display().to_string())).unwrap_or_else(|| sys.places.default_dir(scope).display().to_string()),
            desktop: !args.no_desktop,
            launch: args.launch || args.restart,
            autostart: args.autostart,
            // /LANG=, else what an installed copy recorded; else nothing.
            language: i18n::unattended(sys, args).map(|l| l.tag.to_string()),
        }
    });
    match flow::run(sys, payload, &choice, &flow::Control::default(), &flow::NoSink, args.update) {
        flow::Outcome::Done { .. } => exit::OK,
        flow::Outcome::Declined => exit::DECLINED,
        flow::Outcome::InUse => exit::IN_USE,
        o if o.is_conflict() => exit::CONFLICT,
        flow::Outcome::Failed { .. } => exit::FAILED,
    }
}

fn main() {
    // A setup in the Downloads folder loads DLLs from System32 only, in
    // every mode (SEC-07), from the first line: the elevated helper, a
    // silent install, the usage message box and the native window (which,
    // unlike WebView2, needs nothing from beside it). Its static imports are
    // System32-only by the link flag in build.rs.
    shell::harden_dll_search();
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let args = match cli::parse(&raw) {
        Ok(a) => a,
        Err(e) => {
            log::line(&format!("usage: {e}"));
            if !raw.iter().any(|a| a.eq_ignore_ascii_case("/S")) {
                // A command-line diagnostic, for whoever wrote the command: English.
                message_box(i18n::early(None), &format!("VoltGet Setup: {e}."));
            }
            std::process::exit(cli::exit::USAGE);
        }
    };
    if let Some(h) = args.helper {
        std::process::exit(helper_main::run(&h, payload_bytes()));
    }
    log::line(&format!("start: version {} {}", env!("VOLTGET_PAYLOAD_VERSION"), raw.iter().filter(|a| !a.to_ascii_uppercase().starts_with("/D=")).cloned().collect::<Vec<_>>().join(" ")));

    let payload: &'static Payload<'static> = match Payload::parse(payload_bytes()) {
        Ok(p) => Box::leak(Box::new(p)),
        Err(e) => {
            log::line(&format!("payload: {e}"));
            if !args.silent {
                let l = i18n::early(args.lang);
                message_box(l, &i18n::text(l, "setup.damaged"));
            }
            std::process::exit(cli::exit::FAILED);
        }
    };
    let sys = match system() {
        Ok(s) => s,
        Err(e) => {
            log::line(&e);
            std::process::exit(cli::exit::FAILED);
        }
    };
    // The setup's own half of an all-users install that never finished.
    txn::recover_me(&sys);
    app::clean_temp_leftovers();

    if args.silent {
        std::process::exit(silent(&sys, payload, &args));
    }

    // The window never runs elevated: started with "Run as administrator",
    // setup starts itself again as the signed-in user, through the desktop.
    let sandboxed = cfg!(feature = "sandbox") && std::env::var_os("VOLTGET_SETUP_SANDBOX").is_some();
    if shell::is_elevated() && !args.no_relaunch && !sandboxed {
        if let Ok(exe) = std::env::current_exe() {
            let mut again = raw.clone();
            again.insert(0, "/NORELAUNCH".into());
            if shell::launch_as_user(&exe, &again.join(" ")).is_ok() {
                log::line("start: relaunched unelevated");
                return;
            }
        }
        log::line("start: elevated, and could not start unelevated; continuing");
    }

    app::run(sys, payload, args);
}
