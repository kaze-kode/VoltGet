// SPDX-License-Identifier: AGPL-3.0-only
//! Help-menu and row actions of the main window that need no window of their
//! own: Keyboard Shortcuts (main/ShortcutsDialog.tsx) and Check for Updates
//! (main/UpdateDialog.tsx) as in-window dialogs, Export Diagnostics
//! (platform.rs `export_diagnostics`) and Preview (native.rs
//! `preview_download`). A refused command is said as the reference says it
//! (app/errors.ts `commandError`), never only logged.

use std::cell::RefCell;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app;
use crate::error::UiError;
use crate::i18n::I18n;

// ── a refused command, as a toast ──

/// `COMMAND_ERROR` (app/errors.ts): the message key for a refusal's kind.
pub fn command_error_key(kind: &str) -> &'static str {
    match kind {
        "unknown_download" => "error.command.unknownDownload",
        "invalid_transition" => "error.command.invalidTransition",
        "invalid_request" => "error.command.invalidRequest",
        "store" => "error.command.store",
        "engine" => "error.command.engine",
        "awaiting_confirmation" => "error.command.awaitingConfirmation",
        "missing_file" => "error.command.missingFile",
        "open" => "error.command.open",
        "io" => "error.command.io",
        "too_large" => "error.command.tooLarge",
        "window" => "error.command.window",
        "registration" => "error.command.registration",
        "preview_not_ready" => "error.command.previewNotReady",
        _ => "error.command.generic",
    }
}

/// `fail(e)`: the refusal in the user's language. The Core's own sentence is
/// English and is never shown as the message.
pub fn command_failed(e: &UiError) {
    log_refusal(e);
    if e.kind == "files_in_use" {
        // `CoreEvent::FilesKept` said which file, and why (F01).
        return;
    }
    let t = app::lang();
    // Said in the main window, which may be closed to the notification area
    // while Add Download or a Progress window is open: nothing was seen then.
    if !crate::windows::main_visible() {
        crate::windows::show_main();
    }
    crate::windows::in_app_toast(t.s(command_error_key(e.kind)), String::new(), crate::notice::NoticeKind::Warn, None, |_| {});
}

/// What a refusal leaves in the log: its kind and the Core's own sentence,
/// nothing else (a refused login's never carries the password).
pub fn log_refusal(e: &UiError) {
    tracing::warn!(kind = e.kind, error = %e.message, "command refused");
}

// ── the in-window dialogs that only tell ──

/// Told which button was pressed: "close", "action", "extra" or "link".
pub type Answer = Box<dyn Fn(&str)>;

thread_local! {
    static ACTION: RefCell<Option<Answer>> = const { RefCell::new(None) };
}

pub fn kv(rows: Vec<(String, String)>) -> ModelRc<crate::KvRow> {
    ModelRc::new(VecModel::from(rows.into_iter().map(|(key, value)| crate::KvRow { key: key.into(), value: value.into() }).collect::<Vec<_>>()))
}

pub fn show(view: crate::InfoView, action: Option<Answer>) {
    let Some(m) = crate::windows::main() else { return };
    ACTION.with(|a| *a.borrow_mut() = action);
    m.win.set_info(view);
}

/// Close, Escape, the backdrop, or the dialog's own action.
pub fn info_answer(a: &str) {
    if let Some(m) = crate::windows::main() {
        m.win.set_info(Default::default());
    }
    if let Some(f) = ACTION.with(|x| x.borrow_mut().take()) {
        f(a);
    }
}

/// `NAVIGATION` (ShortcutsDialog.tsx): keys that move around the window
/// rather than run a command.
// Round 98 (M12): only the keys this window answers. The list also named Shift+F10, the arrows across cells,
// the three column keys, Ctrl+Space and Ctrl+V, none of which does anything here.
const NAVIGATION: [(&str, &str); 4] = [
    ("Enter", "shortcuts.primary"),
    ("F10 / Alt", "shortcuts.menu"),
    ("Ctrl+Click", "shortcuts.ctrlClick"),
    ("Shift+Click", "shortcuts.shiftClick"),
];

/// `shortcutRows`: every command with a shortcut, under its own label, then
/// the navigation keys.
pub fn shortcut_rows(t: &I18n) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> =
        crate::commands::COMMANDS.iter().filter_map(|c| c.shortcut.map(|s| (crate::commands::shortcut_text(&s, t), t.s(c.label)))).collect();
    rows.extend(NAVIGATION.iter().map(|(k, label)| {
        let k = if *k == "Enter" { t.s("key.enter") } else { k.replacen("Shift", &t.s("key.shift"), 1).replacen("Ctrl", &t.s("key.ctrl"), 1) };
        (k, t.s(label))
    }));
    rows
}

/// The widest key, which sizes the key column (the keys are monospaced).
fn widest(rows: &[(String, String)]) -> String {
    rows.iter().map(|r| &r.0).max_by_key(|k| k.chars().count()).cloned().unwrap_or_default()
}

/// E4: Keyboard Shortcuts (Ctrl+/).
pub fn shortcuts() {
    let t = app::lang();
    let rows = shortcut_rows(&t);
    show(
        crate::InfoView {
            shown: true,
            wide: false,
            title: t.s("shortcuts.title").into(),
            widest_key: widest(&rows).into(),
            rows: kv(rows),
            close: t.s("common.close").into(),
            close_primary: true,
            enter_closes: true,
            // round 98 (V2, seen on screen): from its top. Opened at its end (where the reference's focused
            // button is), a list taller than the window began with its title and first rows out of sight.
            to_end: false,
            ..Default::default()
        },
        None,
    );
}

// ── E8: Check for Updates ──

/// `FAULT` (model/updateView.ts): what an updater fault says.
pub fn fault_key(fault: &str) -> &'static str {
    match fault {
        "not_configured" => "update.notConfigured",
        "offline" => "update.fault.offline",
        "timeout" => "update.fault.timeout",
        "server_error" => "update.fault.server",
        "rate_limited" => "update.fault.rateLimited",
        "not_found" => "update.fault.notFound",
        "malformed_manifest" | "manifest_too_large" | "no_windows_asset" | "stale_manifest" => "update.fault.malformed",
        "insecure_url" | "untrusted_host" | "signature_missing" | "signature_invalid" | "version_mismatch" | "not_an_installer" | "hash_mismatch" => "update.rejected.body",
        "package_too_large" | "size_mismatch" => "update.fault.size",
        "disk_full" => "update.fault.disk",
        "storage" | "cancelled" => "update.fault.storage",
        "install_failed" => "update.fault.install",
        _ => "update.fault.generic",
    }
}

/// Round 98 (M9): the updater's answer as a card in the About window: its tone, title and text.
pub fn update_card(t: &I18n, status: &voltget_app_api::update::UpdateStatus) -> (i32, String, String) {
    use voltget_app_api::update::UpdateState as S;
    let tone = match status.state {
        S::UpToDate => 2,
        S::Failed => 4,
        S::Checking | S::Idle => 5,
        _ => 3,
    };
    let (v, ..) = crate::updater::view(t, status, false, false);
    match status.state {
        // Its title is only the dialog's name: the sentence is the text.
        S::UpToDate | S::Checking | S::Idle | S::Verifying | S::Installing => (tone, v.body.into(), String::new()),
        S::Failed => (tone, v.title.into(), v.body.into()),
        _ => (tone, v.title.into(), String::new()),
    }
}

/// E8: Help › Check for Updates, and Options': the updater's own check, its
/// answer in the update dialog.
pub fn check_updates() {
    crate::updater::check();
}

// ── E6, E7 ──

/// E6: Help › Export Diagnostics: the support bundle (secrets and the user
/// folder taken out by the Core) to a file the user picks. Nothing is sent.
pub fn export_diagnostics() {
    let Some(m) = crate::windows::main() else { return };
    let dialog = rfd::FileDialog::new().set_file_name("voltget-diagnostics.json").add_filter("VoltGet diagnostics", &["json"]);
    crate::aside::pick(m.win.window(), dialog, crate::aside::Ask::Save, write_diagnostics);
}

fn write_diagnostics(file: std::path::PathBuf) {
    let dir = app::log_dir();
    let made = async move {
        let doc = app::core().diagnostics_bundle(dir.as_deref()).await;
        let written = move || serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string()).and_then(|b| std::fs::write(&file, b).map_err(|e| e.to_string()));
        tokio::task::spawn_blocking(written).await.unwrap_or_else(|e| Err(e.to_string()))
    };
    app::spawn(made, |written| {
        match written {
            Ok(()) => crate::windows::in_app_toast(app::lang().s("diag.saved"), String::new(), crate::notice::NoticeKind::Success, None, |_| {}),
            Err(e) => command_failed(&UiError { kind: "io", message: e }),
        }
    });
}

/// A preview the Core made lives in its own `state\preview` folder: nothing
/// else is opened from here.
pub fn is_preview_path(path: &std::path::Path) -> bool {
    path.parent().is_some_and(|d| d.file_name().is_some_and(|n| n == "preview") && d.parent().is_some_and(|s| s.file_name().is_some_and(|n| n == "state")))
}

/// E7: Preview: the Core copies what has arrived from the start of the file
/// into a preview and the shell opens that copy, never the partial file.
pub fn preview(id: u64) {
    app::spawn(async move { app::core().preview(voltget_app_api::DownloadId(id)).await }, |r| match r {
        Ok(p) => {
            if !crate::shellops::open_preview(&p.path) {
                command_failed(&UiError { kind: "open", message: "not a preview".into() });
            }
        }
        Err(e) => {
            let not_ready = matches!(&e, voltget_app_api::CoreApiError::InvalidRequest(m) if m.starts_with("not enough"));
            let mut ue = UiError::from(e);
            if not_ready {
                ue.kind = "preview_not_ready";
            }
            command_failed(&ue);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shortcuts_list_every_command_key_then_the_navigation_keys() {
        let t = I18n::new("en");
        let rows = shortcut_rows(&t);
        let keys: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(
            keys,
            [
                "Ctrl+N", "Ctrl+B", "Ctrl+T", "Space", "Alt+Enter", "Delete", "Shift+Delete", "Ctrl+,", "F1", "Ctrl+/", "F5", "Ctrl+F", "Ctrl+A",
                "Enter", "F10 / Alt", "Ctrl+Click", "Shift+Click"
            ]
        );
        assert_eq!(rows[3].1, "Pause or resume");
        assert_eq!(rows[8].1, "VoltGet Guide");
        assert_eq!(widest(&rows), "Shift+Delete");
        // every label is a real message in every language the app ships
        for loc in ["ar", "fa", "de"] {
            let t = I18n::new(loc);
            assert!(shortcut_rows(&t).iter().all(|r| !r.1.is_empty() && !r.1.contains("shortcuts.")), "{loc}");
        }
    }

    #[test]
    fn every_command_refusal_and_update_fault_has_a_message() {
        let t = I18n::new("en");
        for k in ["unknown_download", "invalid_request", "store", "engine", "open", "io", "preview_not_ready", "anything"] {
            assert!(t.has(command_error_key(k)), "{k}");
        }
        for f in ["not_configured", "offline", "timeout", "server_error", "rate_limited", "not_found", "signature_invalid", "disk_full", "install_failed", "stale_manifest", "hash_mismatch", "x"] {
            assert!(t.has(fault_key(f)), "{f}");
        }
    }

    #[test]
    fn only_a_file_in_the_cores_preview_folder_is_opened() {
        let [own, download, other] = if cfg!(windows) {
            [r"C:\Users\u\AppData\Roaming\com.voltget.desktop\state\preview\7.mp4", r"C:\Users\u\Downloads\movie.mp4", r"C:\x\preview\7.mp4"]
        } else {
            ["/home/u/.local/share/com.voltget.desktop/state/preview/7.mp4", "/home/u/Downloads/movie.mp4", "/x/preview/7.mp4"]
        };
        assert!(is_preview_path(std::path::Path::new(own)));
        assert!(!is_preview_path(std::path::Path::new(download)));
        assert!(!is_preview_path(std::path::Path::new(other)));
    }

    /// Round 98 (M12, V2): the list names only keys that do something here, and opens from its top.
    #[test]
    fn the_shortcuts_list_names_no_dead_key() {
        let rows = shortcut_rows(&I18n::new("en"));
        for dead in ["Shift+F10", "Ctrl+V", "Ctrl+Space", "Ctrl++"] {
            assert!(rows.iter().all(|r| r.0 != dead), "{dead} does nothing in this window");
        }
        assert!(rows.iter().all(|r| !r.0.contains('\u{2190}')), "nor the arrow keys across cells and columns");
        let src = include_str!("tools.rs").replace("\r\n", "\n");
        let f = &src[src.find("pub fn shortcuts() {").expect("shortcuts")..];
        assert!(f[..f.find("\n}\n").unwrap()].contains("to_end: false,"), "its title and first rows are in sight when it opens");
    }
}
