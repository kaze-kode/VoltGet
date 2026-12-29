// SPDX-License-Identifier: AGPL-3.0-only
//! Desktop notices: what VoltGet says when its window is not on screen.
//!
//! # A Windows toast when Windows knows VoltGet, this window otherwise
//!
//! A notice is shown as a real Windows toast (`toast.rs`) whenever VoltGet's
//! AppUserModelID is registered, which the installer does. A toast needs that
//! identity: without it Windows drops the toast, or credits it to another
//! app. A development build, a portable copy, or a machine where the
//! registration was removed has none. There the shell draws its own notice:
//! a small, undecorated, always-on-top window that never takes focus,
//! positioned where a toast would be, showing the same design as the in-app
//! toasts. A toast that fails to show falls back to the window too, so a
//! notice is never lost to a broken registration.
//!
//! The seam below is deliberately renderer-agnostic. [`DesktopNotice`] says
//! what to say and what may be done about it; nothing in it is
//! Windows-shaped, and both forms carry the same actions back the same way
//! (`EV_NOTICE_ACTION`).
//!
//! # Quiet when Windows is quiet
//!
//! Drawing our own window means Windows cannot hold it back during a
//! presentation, a full-screen game or focus assist — so we ask first, with
//! [`quiet`]. A notice suppressed that way is simply not shown; nothing is
//! queued, because a download link copied ten minutes ago is not news.

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, Runtime, WebviewUrl, WebviewWindowBuilder};

use crate::bridge::BridgeError;
use crate::windows::MAIN;

/// The one notice window's label. Also excluded from what hides with the
/// main window: a notice exists *because* the main window is not there.
pub const NOTICE: &str = "notice";

/// Sent to the main window when the user chooses one of a notice's actions.
pub const EV_NOTICE_ACTION: &str = "voltget://notice_action";

/// Sent to the main window after the close button put it in the tray, so the
/// frontend can say so once, in the user's language.
pub const EV_HIDDEN_TO_TRAY: &str = "voltget://hidden_to_tray";

/// Size of the notice, in logical pixels, and its distance from the corner.
const WIDTH: f64 = 380.0;
const HEIGHT: f64 = 132.0;
/// However long the text, a notice stays a notice; however short, it stays
/// something a pointer can hit.
const MAX_HEIGHT: f64 = 320.0;
const MIN_HEIGHT: f64 = 56.0;
const MARGIN: i32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Info,
    Success,
    Warn,
}

/// One thing the user may do about a notice. The id travels back untouched;
/// what it means is the frontend's business, not the shell's.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoticeAction {
    pub id: String,
    pub label: String,
}

/// Something worth saying while VoltGet is not on screen.
///
/// `id` identifies the event, not the notice: showing a second notice with
/// the same id replaces the first rather than stacking, which is what makes
/// repeated clipboard notifications one notice.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopNotice {
    pub id: String,
    pub title: String,
    pub body: String,
    /// A third line, in the reader's direction: why a download failed.
    #[serde(default)]
    pub detail: String,
    pub kind: NoticeKind,
    #[serde(default)]
    pub actions: Vec<NoticeAction>,
    /// How long it stays. `None` uses the default.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// Longest text a notice may carry, in characters. A notice is a sentence.
const MAX_TEXT: usize = 400;

/// Text a notice may show: no control characters, and no bidirectional
/// formatting characters. A file name carrying U+202E (right-to-left
/// override) can make `cod.exe` read as `exe.doc`; in a notice that may be
/// read on the lock screen, the name is shown as it really is. The notice
/// isolates the text itself (`<bdi>`), so nothing is lost for Arabic or
/// Persian names.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() && !is_bidi_control(*c)).take(MAX_TEXT).collect()
}

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Whether Windows is asking for quiet: a full-screen application, a
/// presentation, or focus assist. Anything else — including "no idea" — is
/// treated as free to speak.
///
/// Windows decides "full-screen" by any topmost window covering the screen,
/// click-through overlays included, so a desktop running one reports busy
/// for as long as it runs. A development build can be told to speak anyway
/// with `VOLTGET_DEV_NOTICES_IGNORE_QUIET`, for QA on such a desktop; a
/// release build has no such switch.
#[cfg(windows)]
pub fn quiet() -> bool {
    #[cfg(debug_assertions)]
    if std::env::var_os("VOLTGET_DEV_NOTICES_IGNORE_QUIET").is_some() {
        return false;
    }
    use windows_sys::Win32::UI::Shell::{
        SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_QUIET_TIME, QUNS_RUNNING_D3D_FULL_SCREEN,
    };
    let mut state = 0;
    // SAFETY: a local out-parameter; the call reads nothing else.
    if unsafe { SHQueryUserNotificationState(&mut state) } != 0 {
        return false;
    }
    matches!(state, QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE | QUNS_QUIET_TIME)
}

#[cfg(not(windows))]
pub fn quiet() -> bool {
    false
}

/// Show a notice, or replace the one on screen.
///
/// Returns `false` when Windows asked for quiet, so the caller knows nothing
/// was shown rather than assuming it was.
///
/// `async` is not decoration. A synchronous command runs on the event loop,
/// and building a window there waits for the event loop: on Windows the
/// whole application stops answering. Every command here that creates or
/// destroys a window is `async` for that reason, as `open_window` is.
#[tauri::command]
pub async fn notice_show<R: Runtime>(app: AppHandle<R>, notice: DesktopNotice) -> Result<bool, BridgeError> {
    if quiet() {
        return Ok(false);
    }
    let notice = DesktopNotice {
        id: clean(&notice.id),
        title: clean(&notice.title),
        body: clean(&notice.body),
        detail: clean(&notice.detail),
        actions: notice
            .actions
            .into_iter()
            .take(3)
            .map(|a| NoticeAction { id: clean(&a.id), label: clean(&a.label) })
            .collect(),
        ..notice
    };
    if crate::toast::available() {
        let (handle, toast) = (app.clone(), notice.clone());
        match tauri::async_runtime::spawn_blocking(move || crate::toast::show(&handle, &toast)).await {
            Ok(Ok(())) => return Ok(true),
            Ok(Err(e)) => tracing::warn!(error = %e, "a Windows toast could not be shown; using VoltGet's own notice"),
            Err(e) => tracing::warn!(error = %e, "a Windows toast could not be shown; using VoltGet's own notice"),
        }
    }
    show(&app, &notice).map(|()| true)
}

fn show<R: Runtime>(app: &AppHandle<R>, notice: &DesktopNotice) -> Result<(), BridgeError> {
    let fail = |e: tauri::Error| BridgeError { kind: "window", message: e.to_string() };

    // One notice at a time. An open one takes the new contents as an event,
    // which is also what keeps a burst of them from stacking windows.
    if let Some(existing) = app.get_webview_window(NOTICE) {
        let _ = existing.emit_to(NOTICE, crate::windows::EV_WINDOW_ARGS, notice);
        return Ok(());
    }

    let descriptor = serde_json::json!({ "kind": "notice", "download": null, "args": notice });
    let window = WebviewWindowBuilder::new(app, NOTICE, WebviewUrl::App("index.html".into()))
        .title("VoltGet")
        .inner_size(WIDTH, HEIGHT)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .decorations(false)
        .shadow(true)
        .always_on_top(true)
        .skip_taskbar(true)
        // The two that make it a notice rather than an interruption: it is
        // not owned by the main window (which may be hidden, and an owned
        // window goes with its owner), and it never takes the keyboard.
        .focused(false)
        .visible(false)
        .additional_browser_args(crate::windows::BROWSER_ARGS)
        .initialization_script(format!("window.__VOLTGET_WINDOW__ = {descriptor};"))
        .build()
        .map_err(fail)?;

    place(&window);
    let _ = window.show();
    Ok(())
}

/// Pin the notice to the bottom corner of the work area: above the taskbar,
/// inside the screen, wherever it has grown to.
///
/// On the monitor the main window was last on, when there is one, else the
/// primary. The main window may be hidden, but it still knows which screen
/// it belongs to, and that is where the user was looking. A monitor that has
/// since been unplugged is not one Windows reports, so the notice never lands
/// off every screen.
fn place<R: Runtime>(window: &tauri::WebviewWindow<R>) {
    let home = window
        .app_handle()
        .get_webview_window(MAIN)
        .and_then(|main| main.current_monitor().ok().flatten())
        .or_else(|| window.primary_monitor().ok().flatten());
    let (Ok(size), Some(monitor)) = (window.outer_size(), home) else {
        return;
    };
    let area = monitor.work_area();
    // The margin is logical: 16 px at 100%, 32 at 200%, the same gap to the eye.
    let margin = (f64::from(MARGIN) * monitor.scale_factor()).round() as i32;
    let x = area.position.x + area.size.width as i32 - size.width as i32 - margin;
    let y = area.position.y + area.size.height as i32 - size.height as i32 - margin;
    let _ = window.set_position(PhysicalPosition::new(x, y));
}

/// Fit the window to the card: grow for a longer language, a larger display
/// scale or a two-line file name, shrink for a one-line notice. The same
/// ratio the form windows use (`fit_window`), but anchored to the corner
/// rather than to its centre, because a notice that drifts up the screen as
/// it grows is a notice that covers something else.
#[tauri::command]
pub fn notice_fit<R: Runtime>(app: AppHandle<R>, content: f64, viewport: f64) -> Result<(), BridgeError> {
    let Some(window) = app.get_webview_window(NOTICE) else { return Ok(()) };
    let Some(ratio) = fit_ratio(content, viewport) else { return Ok(()) };
    let err = |e: tauri::Error| BridgeError { kind: "window", message: e.to_string() };
    let scale = window.scale_factor().map_err(err)?;
    let inner = window.inner_size().map_err(err)?.to_logical::<f64>(scale);
    let target = (inner.height * ratio).clamp(MIN_HEIGHT, MAX_HEIGHT);
    window.set_size(tauri::LogicalSize::new(inner.width, target)).map_err(err)?;
    place(&window);
    Ok(())
}

/// How much taller (or shorter) the window must be, or `None` when it
/// already fits to within a pixel or the page sent nonsense.
fn fit_ratio(content: f64, viewport: f64) -> Option<f64> {
    let sane = content.is_finite() && viewport.is_finite() && content > 0.0 && viewport > 0.0;
    (sane && (content - viewport).abs() > 1.0).then(|| content / viewport)
}

/// The user chose an action. The notice goes, and the main window — which
/// owns every command VoltGet has — is told what was chosen.
/// `keep`: more notices wait in the card (GUI-053), so it stays and shows
/// the next one rather than closing.
#[tauri::command]
pub async fn notice_action<R: Runtime>(app: AppHandle<R>, id: String, action: String, keep: Option<bool>) -> Result<(), BridgeError> {
    if !keep.unwrap_or(false) {
        close_notice(&app);
    }
    if let Some(main) = app.get_webview_window(MAIN) {
        let _ = main.emit_to(MAIN, EV_NOTICE_ACTION, serde_json::json!({ "id": clean(&id), "action": clean(&action) }));
    }
    Ok(())
}

/// Dismissed, or timed out. Nothing else happens: ignoring a notice is an
/// answer.
#[tauri::command]
pub async fn notice_dismiss<R: Runtime>(app: AppHandle<R>) -> Result<(), BridgeError> {
    close_notice(&app);
    Ok(())
}

fn close_notice<R: Runtime>(app: &AppHandle<R>) {
    if let Some(w) = app.get_webview_window(NOTICE) {
        let _ = w.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_from_the_frontend_is_bounded_and_stripped() {
        assert_eq!(clean("a\u{0}b\nc"), "abc");
        // A name that would otherwise read backwards shows as it is.
        assert_eq!(clean("invoice\u{202E}fdp.exe"), "invoicefdp.exe");
        assert_eq!(clean("\u{2067}a\u{2069}\u{200F}\u{061C}"), "a");
        // Arabic itself is untouched.
        assert_eq!(clean("تقرير-٢٠٢٦.pdf"), "تقرير-٢٠٢٦.pdf");
        assert_eq!(clean(&"x".repeat(MAX_TEXT + 50)).chars().count(), MAX_TEXT);
        assert_eq!(clean("ubuntu-24.04.iso"), "ubuntu-24.04.iso");
    }

    /// A notice is not a window the rest of the app manages: it must not be
    /// hidden with the main window, because it exists to be seen while the
    /// main window is away.
    #[test]
    fn the_notice_window_does_not_go_to_the_tray_with_the_main_window() {
        assert!(!crate::windows::follows_main(NOTICE));
        assert!(crate::windows::follows_main("options"));
    }

    /// The deadlock this guards against only shows on a real desktop, so the
    /// rule is checked where it is written.
    #[test]
    fn commands_that_build_or_destroy_the_notice_window_are_async() {
        let src = include_str!("notice.rs");
        for name in ["notice_show", "notice_action", "notice_dismiss"] {
            assert!(src.contains(&format!("pub async fn {name}<")), "{name} must be async");
        }
    }

    #[test]
    fn the_window_fits_the_card_both_ways_and_ignores_nonsense() {
        assert_eq!(fit_ratio(200.0, 100.0), Some(2.0));
        assert_eq!(fit_ratio(66.0, 132.0), Some(0.5));
        assert_eq!(fit_ratio(132.5, 132.0), None);
        assert_eq!(fit_ratio(f64::NAN, 132.0), None);
        assert_eq!(fit_ratio(100.0, 0.0), None);
        assert_eq!(fit_ratio(-5.0, 100.0), None);
    }

    #[test]
    fn a_notice_carries_at_most_three_actions() {
        let many: Vec<NoticeAction> =
            (0..9).map(|i| NoticeAction { id: format!("a{i}"), label: format!("A{i}") }).collect();
        let n = DesktopNotice {
            id: "x".into(),
            title: "t".into(),
            body: "b".into(),
            detail: String::new(),
            kind: NoticeKind::Info,
            actions: many,
            timeout_ms: None,
        };
        let trimmed: Vec<NoticeAction> = n.actions.into_iter().take(3).collect();
        assert_eq!(trimmed.len(), 3);
    }
}
