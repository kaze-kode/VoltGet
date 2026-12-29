// SPDX-License-Identifier: AGPL-3.0-only
//! The notification-area icon and the app's life beyond its main window.
//!
//! * **Close (X)** hides the main window — and the tool windows it owns — to
//!   the notification area. Progress and completion windows are not the main
//!   window's: they stay as they are, and restoring the main window neither
//!   shows nor raises them ([`crate::windows::follows_main`]). The Core, queues, schedules and browser
//!   integration keep running. `closeAction: "exit"` in the preferences makes
//!   X exit instead.
//! * **Minimise** is a normal taskbar minimise unless `minimizeToTray` is on.
//! * **Exit** is one path wherever it starts (tray, File › Exit, X when set to
//!   exit): the frontend asks first when downloads are running, then calls
//!   `app_exit`, which stops the Core cleanly and ends the process.
//! * **One instance.** A second launch shows the running one's window; a
//!   launch from the browser's native host stays in the tray.
//!
//! The tray owns no download logic and no strings. Its labels come from the
//! frontend in the user's language (`set_tray_menu`), and its commands go back
//! to the main window's command model as `voltget://tray_command`, so Pause
//! All in the tray is exactly Pause All in the toolbar.
//!
//! The menu is deliberately short: open, add, pause or resume, the clipboard
//! switch, exit. Queues, the scheduler, speed limits and settings live in the
//! window "Open VoltGet" brings back; a tray menu that repeats the whole
//! application is one nobody reads.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::image::Image;
use tauri::menu::{CheckMenuItemBuilder, Menu, MenuBuilder, MenuItemBuilder, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Runtime};

use crate::bridge::BridgeError;
use crate::windows::MAIN;

/// Event the main window receives for a tray menu choice.
pub const EV_TRAY: &str = "voltget://tray_command";

/// Command-line flag the native messaging host passes when it starts VoltGet
/// for a browser download: start in the tray, do not interrupt the user.
pub const FROM_BROWSER: &str = "--from-browser";

/// What the icon says, without animation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Idle,
    Active,
    Paused,
    Attention,
}

/// Menu text in the user's language, from the frontend's locale files.
#[derive(Debug, Clone, Deserialize)]
pub struct TrayLabels {
    pub open: String,
    pub add: String,
    pub torrent: String,
    pub clipboard: String,
    pub resume_all: String,
    pub pause_all: String,
    pub exit: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TrayMenuSpec {
    pub labels: TrayLabels,
    /// Whether the clipboard monitor is on. The tray shows the setting; it
    /// does not keep one of its own.
    #[serde(default)]
    pub clipboard_on: bool,
    /// Whether there is anything to pause or to resume. The frontend decides
    /// this with the same predicates the toolbar uses, so the tray cannot
    /// offer an action the toolbar would refuse.
    #[serde(default)]
    pub can_pause: bool,
    #[serde(default)]
    pub can_resume: bool,
}

/// The tray icon's id; the icon itself is looked up by it.
const TRAY_ID: &str = "voltget";

pub struct TrayState {
    base: Option<Image<'static>>,
    activity: Mutex<Activity>,
    /// Tool windows that were visible when the main window was hidden, shown
    /// again with it.
    hidden_tools: Mutex<Vec<String>>,
    pub exiting: AtomicBool,
}

impl TrayState {
    pub fn exiting(&self) -> bool {
        self.exiting.load(Ordering::SeqCst)
    }
}

/// The official icon with a small status dot in its corner. The symbol
/// itself is never recoloured or redrawn; only the dot differs.
pub fn badge(base: &Image<'_>, activity: Activity) -> Image<'static> {
    let (w, h) = (base.width(), base.height());
    let mut rgba = base.rgba().to_vec();
    let colour: Option<[u8; 3]> = match activity {
        Activity::Idle => None,
        Activity::Active => Some([0x22, 0xC5, 0x5E]),
        Activity::Paused => Some([0x9C, 0xA3, 0xAF]),
        Activity::Attention => Some([0xF5, 0x9E, 0x0B]),
    };
    if let Some([r, g, b]) = colour {
        let d = (w.min(h) as f32 * 0.42).max(4.0);
        let (cx, cy) = (w as f32 - d / 2.0, h as f32 - d / 2.0);
        let (outer, inner) = (d / 2.0, d / 2.0 - (d * 0.14).max(1.0));
        for y in 0..h {
            for x in 0..w {
                let dist = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                if dist > outer {
                    continue;
                }
                let i = ((y * w + x) * 4) as usize;
                // A dark ring keeps the dot legible on light and dark taskbars.
                let px = if dist > inner { [0x11, 0x12, 0x14] } else { [r, g, b] };
                rgba[i..i + 4].copy_from_slice(&[px[0], px[1], px[2], 0xFF]);
            }
        }
    }
    Image::new_owned(rgba, w, h)
}

fn fallback_labels() -> TrayLabels {
    let s = |v: &str| v.to_string();
    TrayLabels {
        open: s("Open VoltGet"),
        add: s("Add Download…"),
        torrent: s("Add Torrent…"),
        clipboard: s("Clipboard Monitor"),
        resume_all: s("Resume All"),
        pause_all: s("Pause All"),
        exit: s("Exit VoltGet"),
    }
}

/// Pause All or Resume All — one item, whichever would do something now.
/// With something running, pausing is what the user can want; with nothing
/// running but something paused, resuming is. With neither, Pause All stays
/// in its place, greyed, so the menu keeps its shape.
pub fn pause_or_resume(can_pause: bool, can_resume: bool) -> (&'static str, bool) {
    if can_pause {
        ("pause_all", true)
    } else if can_resume {
        ("resume_all", true)
    } else {
        ("pause_all", false)
    }
}

fn build_menu<R: Runtime>(app: &AppHandle<R>, spec: &TrayMenuSpec) -> tauri::Result<Menu<R>> {
    let l = &spec.labels;
    let item = |id: &str, text: &str| MenuItemBuilder::with_id(id, text).build(app);
    let (flow, live) = pause_or_resume(spec.can_pause, spec.can_resume);
    let flow_label = if flow == "resume_all" { &l.resume_all } else { &l.pause_all };

    MenuBuilder::new(app)
        .item(&item("open", &l.open)?)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&item("add", &l.add)?)
        .item(&item("torrent", &l.torrent)?)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&MenuItemBuilder::with_id(flow, flow_label).enabled(live).build(app)?)
        .item(&CheckMenuItemBuilder::with_id("clipboard", &l.clipboard).checked(spec.clipboard_on).build(app)?)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&item("exit", &l.exit)?)
        .build()
}

/// Create the icon. Called once, at startup.
pub fn install<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    // The render for this scaling's tray slot, not the 16px default stretched.
    let base = crate::brand::small_icon().or_else(|| app.default_window_icon().map(|i| i.clone().to_owned()));
    // Until the frontend sends the real one: nothing to pause or resume yet,
    // and the clipboard check mark follows the stored setting once it does.
    let spec = TrayMenuSpec {
        labels: fallback_labels(),
        clipboard_on: crate::clipboard::DEFAULT_ENABLED,
        can_pause: false,
        can_resume: false,
    };
    let menu = build_menu(app, &spec)?;
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("VoltGet")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
            | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = &base {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    app.manage(TrayState {
        base,
        activity: Mutex::new(Activity::Idle),
        hidden_tools: Mutex::new(Vec::new()),
        exiting: AtomicBool::new(false),
    });
    Ok(())
}

fn on_menu<R: Runtime>(app: &AppHandle<R>, id: &str) {
    if id == "open" {
        show_main(app);
        return;
    }
    // Everything else is a command the main window's command model runs,
    // the same one the toolbar and menus use.
    if let Some(main) = app.get_webview_window(MAIN) {
        let asked = TRAY.ask();
        let _ = main.emit_to(MAIN, EV_TRAY, id);
        // Exit must work even when the main page failed to load or hangs
        // (GUI-049): the page answers every tray command at once
        // (`tray_ack`); without an answer, the shell exits by itself — after
        // asking, natively, when downloads are running.
        if id == "exit" {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                if TRAY.unanswered(asked, EXIT_ANSWER).await && stop_without_page(&app, native_confirm_exit).await {
                    app.exit(0);
                }
            });
        }
    }
}

/// Tray commands sent to the main page, and the last one it answered.
pub struct TrayAnswers {
    asked: AtomicU64,
    answered: AtomicU64,
}

impl TrayAnswers {
    pub const fn new() -> Self {
        Self { asked: AtomicU64::new(0), answered: AtomicU64::new(0) }
    }

    /// A command sent to the page; the number its answer must reach.
    pub fn ask(&self) -> u64 {
        self.asked.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// The page answered everything sent to it so far.
    pub fn ack(&self) {
        self.answered.store(self.asked.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    /// After `wait`, whether command `asked` is still unanswered.
    pub async fn unanswered(&self, asked: u64, wait: std::time::Duration) -> bool {
        tokio::time::sleep(wait).await;
        self.answered.load(Ordering::SeqCst) < asked
    }
}

impl Default for TrayAnswers {
    fn default() -> Self {
        Self::new()
    }
}

static TRAY: TrayAnswers = TrayAnswers::new();

/// A tray Exit the main page does not answer ends the process within this
/// (GUI-049, decision D9). Waiting for the page takes `EXIT_ANSWER` of it;
/// the rest is the shell's own orderly exit.
pub const EXIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// How long the main page has to answer the tray's Exit before the shell
/// exits without it. A live page answers at once, before anything else it
/// does; one silent this long has failed or hangs.
pub const EXIT_ANSWER: std::time::Duration = std::time::Duration::from_millis(1500);

/// The main page heard the tray (GUI-049): it is alive and runs the command
/// itself, asking first when downloads are running.
#[tauri::command]
pub fn tray_ack() {
    TRAY.ack();
}

/// An Exit with no page to ask through, up to the process ending: a question
/// (`confirm`, told how many) when downloads are running, which stop and
/// resume next time; then the Core stops cleanly, its state saved, as in
/// [`app_exit`]. False when the user chose to stay, and nothing changed.
pub async fn stop_without_page<R: Runtime>(app: &AppHandle<R>, confirm: fn(usize) -> bool) -> bool {
    tracing::warn!("the main window did not answer the tray's Exit; exiting from the shell");
    let running = match app.try_state::<crate::AppCore>() {
        Some(core) => core.0.list_downloads().await.iter().filter(|d| d.state.is_active()).count(),
        None => 0,
    };
    if running > 0 {
        let go = tauri::async_runtime::spawn_blocking(move || confirm(running)).await.unwrap_or(false);
        if !go {
            return false;
        }
    }
    mark_exiting(app);
    crate::shutdown_core(app).await;
    true
}

/// "Exit VoltGet?", from Windows itself. English: the page that knows the
/// user's language is the one that did not answer.
fn native_confirm_exit(running: usize) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO};
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let text = wide(&format!(
            "VoltGet is not responding, and {running} download(s) are running.\n\nExit anyway? They stop now and can be resumed the next time VoltGet starts."
        ));
        let title = wide("Exit VoltGet");
        // SAFETY: two NUL-terminated UTF-16 strings that outlive the call, and
        // no owner window (null), as MessageBoxW allows.
        let answer = unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_YESNO | MB_ICONWARNING | MB_TOPMOST | MB_SETFOREGROUND) };
        answer == IDYES
    }
    #[cfg(not(windows))]
    {
        let _ = running;
        true
    }
}

/// Tool windows hidden while the main window asks the user something
/// (GUI-064): a window it owns always stays above it, and would cover the
/// question.
fn prompt_hidden() -> &'static Mutex<Vec<String>> {
    static HIDDEN: std::sync::OnceLock<Mutex<Vec<String>>> = std::sync::OnceLock::new();
    HIDDEN.get_or_init(Default::default)
}

/// The main window opened (`open`) or closed one of its questions. While one
/// is open the main window is shown and in front, and the tool windows it
/// owns step aside; they come back when it is answered. Progress and
/// completion windows are not owned and stay as they are.
#[tauri::command]
pub fn main_prompt<R: Runtime>(app: AppHandle<R>, open: bool) {
    if open {
        let windows = app.webview_windows();
        let visible = windows.iter().filter(|(_, w)| w.is_visible().unwrap_or(false)).map(|(l, _)| l.as_str());
        let aside = hidden_with_main(visible);
        let mut list = prompt_hidden().lock().unwrap();
        for label in aside {
            if let Some(w) = windows.get(&label) {
                let _ = w.hide();
            }
            if !list.contains(&label) {
                list.push(label);
            }
        }
        drop(list);
        if let Some(main) = app.get_webview_window(MAIN) {
            let _ = main.unminimize();
            let _ = main.show();
            crate::windows::bring_forward(&main);
        }
    } else {
        for label in std::mem::take(&mut *prompt_hidden().lock().unwrap()) {
            if let Some(w) = app.get_webview_window(&label) {
                let _ = w.show();
                crate::windows::taskbar_button(&w);
            }
        }
    }
}

/// Show the main window and the tool windows that were hidden with it — only
/// those: a window closed meanwhile is gone, and a Progress or completion
/// window was never hidden, so it is not shown, raised or recreated.
/// Told to a window's page when the shell hides it to the tray (`true`) and
/// when it shows it again (`false`). WebView2 keeps the page's
/// `document.visibilityState` at "visible" for a window hidden that way (W2,
/// measured in the real app), so polling gated on it never stopped (GUI-070);
/// the page's `pollWhileShown` listens to this as well.
pub const EV_SHELL_HIDDEN: &str = "voltget://shell_hidden";

pub fn show_main<R: Runtime>(app: &AppHandle<R>) {
    let Some(main) = app.get_webview_window(MAIN) else { return };
    let _ = main.unminimize();
    let _ = main.show();
    crate::windows::bring_forward(&main);
    let _ = main.emit_to(MAIN, EV_SHELL_HIDDEN, false);
    if let Some(state) = app.try_state::<TrayState>() {
        for label in std::mem::take(&mut *state.hidden_tools.lock().unwrap()) {
            if let Some(w) = app.get_webview_window(&label) {
                let _ = w.show();
                crate::windows::taskbar_button(&w);
                let _ = w.emit_to(label.as_str(), EV_SHELL_HIDDEN, false);
            }
        }
    }
}

/// Of the visible windows, the ones hiding the main window hides with it.
pub fn hidden_with_main<'a>(visible: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    visible.into_iter().filter(|l| crate::windows::follows_main(l)).map(String::from).collect()
}

/// Hide the main window, and the visible tool windows it owns, to the tray.
/// Progress and completion windows keep their own state.
pub fn hide_main<R: Runtime>(app: &AppHandle<R>) {
    let windows = app.webview_windows();
    let visible = windows.iter().filter(|(_, w)| w.is_visible().unwrap_or(false)).map(|(l, _)| l.as_str());
    let hidden = hidden_with_main(visible);
    for label in &hidden {
        if let Some(w) = windows.get(label) {
            let _ = w.hide();
            let _ = w.emit_to(label.as_str(), EV_SHELL_HIDDEN, true);
        }
    }
    if let Some(state) = app.try_state::<TrayState>() {
        let mut list = state.hidden_tools.lock().unwrap();
        for label in hidden {
            if !list.contains(&label) {
                list.push(label);
            }
        }
    }
    if let Some(main) = app.get_webview_window(MAIN) {
        let _ = main.hide();
        let _ = main.emit_to(MAIN, EV_SHELL_HIDDEN, true);
    }
}

/// Rebuild the tray menu in the user's language, with the current state.
#[tauri::command]
pub fn set_tray_menu<R: Runtime>(app: AppHandle<R>, spec: TrayMenuSpec) -> Result<(), BridgeError> {
    let menu = build_menu(&app, &spec).map_err(|e| BridgeError { kind: "tray", message: e.to_string() })?;
    if let Some(icon) = app.tray_by_id(TRAY_ID) {
        icon.set_menu(Some(menu)).map_err(|e| BridgeError { kind: "tray", message: e.to_string() })?;
    }
    Ok(())
}

/// Tooltip and status dot. The tooltip is localised by the frontend.
#[tauri::command]
pub fn set_tray_status<R: Runtime>(app: AppHandle<R>, tooltip: String, activity: Activity) -> Result<(), BridgeError> {
    let (Some(state), Some(icon)) = (app.try_state::<TrayState>(), app.tray_by_id(TRAY_ID)) else {
        return Ok(());
    };
    let tooltip: String = tooltip.chars().filter(|c| *c == '\n' || !c.is_control()).take(120).collect();
    let _ = icon.set_tooltip(Some(tooltip));
    let mut current = state.activity.lock().unwrap();
    if *current != activity {
        *current = activity;
        if let Some(base) = &state.base {
            let _ = icon.set_icon(Some(badge(base, activity)));
        }
    }
    Ok(())
}

/// Bring the main window forward, e.g. when the browser needs an answer.
#[tauri::command]
pub fn show_main_window<R: Runtime>(app: AppHandle<R>) {
    show_main(&app);
}

/// VoltGet is on its way out: closing the main window must not hide it to
/// the tray any more.
pub fn mark_exiting<R: Runtime>(app: &AppHandle<R>) {
    if let Some(state) = app.try_state::<TrayState>() {
        state.exiting.store(true, Ordering::SeqCst);
    }
}

/// The one way VoltGet exits: stop the Core cleanly — running downloads are
/// paused with their progress saved — then end the process. Confirming with
/// the user first is the caller's job.
#[tauri::command]
pub async fn app_exit<R: Runtime>(app: AppHandle<R>) {
    mark_exiting(&app);
    crate::shutdown_core(&app).await;
    app.exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32) -> Image<'static> {
        Image::new_owned([0x11, 0x12, 0x14, 0xFF].repeat((w * h) as usize), w, h)
    }

    #[test]
    fn idle_is_the_plain_icon_and_states_only_add_a_corner_dot() {
        let base = solid(32, 32);
        assert_eq!(badge(&base, Activity::Idle).rgba(), base.rgba());
        let active = badge(&base, Activity::Active);
        let px = |img: &Image<'_>, x: u32, y: u32| img.rgba()[((y * 32 + x) * 4) as usize..][..4].to_vec();
        // The top-left, where the symbol is, is untouched.
        assert_eq!(px(&active, 4, 4), px(&base, 4, 4));
        // The corner carries the state colour, and the states differ.
        let paused = badge(&base, Activity::Paused);
        assert_ne!(px(&active, 26, 26), px(&paused, 26, 26));
        assert_eq!(px(&active, 26, 26), vec![0x22, 0xC5, 0x5E, 0xFF]);
    }

    /// Scenarios A and B: X on the main window with completion windows open
    /// hides the main window and the tool windows it owns — never a Progress
    /// or completion window, so restoring the main window has none of them to
    /// show again, and one closed meanwhile cannot come back.
    #[test]
    fn going_to_the_tray_leaves_progress_and_completion_windows_alone() {
        let visible = ["main", "progress-1", "progress-2", "options", "props-3"];
        assert_eq!(hidden_with_main(visible), vec!["options".to_string(), "props-3".to_string()]);
        assert!(hidden_with_main(["main", "progress-9"]).is_empty());
    }

    #[test]
    fn the_tray_offers_pause_or_resume_whichever_would_do_something() {
        assert_eq!(pause_or_resume(true, false), ("pause_all", true));
        // Running and paused downloads together: pausing is the live choice.
        assert_eq!(pause_or_resume(true, true), ("pause_all", true));
        assert_eq!(pause_or_resume(false, true), ("resume_all", true));
        assert_eq!(pause_or_resume(false, false), ("pause_all", false));
    }

    /// GUI-049, D9: the page's turn is about 1–1.5 s, so at least half of
    /// the 3 s budget is left for the shell's own exit.
    #[test]
    fn a_silent_page_leaves_most_of_the_exit_budget_to_the_shell() {
        assert_eq!(EXIT_BUDGET, std::time::Duration::from_secs(3));
        assert!(EXIT_ANSWER >= std::time::Duration::from_secs(1), "{EXIT_ANSWER:?}");
        assert!(EXIT_ANSWER <= std::time::Duration::from_millis(1500), "{EXIT_ANSWER:?}");
        assert!(EXIT_BUDGET - EXIT_ANSWER >= std::time::Duration::from_millis(1500));
    }

    /// The watchdog's own wait, as the tray runs it: an Exit nobody answers
    /// is known to be unanswered once `EXIT_ANSWER` has passed, not later.
    #[tokio::test]
    async fn an_unanswered_exit_is_known_after_exit_answer() {
        let answers = TrayAnswers::new();
        let asked = answers.ask();
        let started = std::time::Instant::now();
        assert!(answers.unanswered(asked, EXIT_ANSWER).await);
        let took = started.elapsed();
        assert!(took >= EXIT_ANSWER, "{took:?}");
        assert!(took < EXIT_ANSWER + std::time::Duration::from_millis(500), "{took:?}");
    }

    #[tokio::test]
    async fn an_answered_exit_is_left_to_the_page() {
        let answers = TrayAnswers::new();
        let asked = answers.ask();
        answers.ack();
        assert!(!answers.unanswered(asked, std::time::Duration::from_millis(10)).await);
    }

    /// An answer to an earlier command is not an answer to the Exit sent
    /// after it.
    #[tokio::test]
    async fn an_answer_to_an_earlier_command_does_not_count_for_exit() {
        let answers = TrayAnswers::new();
        answers.ask();
        answers.ack();
        let exit = answers.ask();
        assert!(answers.unanswered(exit, std::time::Duration::from_millis(10)).await);
        answers.ack();
        assert!(!answers.unanswered(exit, std::time::Duration::from_millis(10)).await);
    }

    #[test]
    fn a_tiny_icon_still_gets_a_visible_dot() {
        let img = badge(&solid(16, 16), Activity::Attention);
        let changed = img.rgba().chunks(4).filter(|p| p[..3] == [0xF5, 0x9E, 0x0B]).count();
        assert!(changed >= 4, "{changed} pixels");
    }
}
