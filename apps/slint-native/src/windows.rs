// SPDX-License-Identifier: AGPL-3.0-only
//! Every open window, and what happens between them: the event router's
//! targets, opening tool windows, the main window's close and exit
//! (`apps/desktop/src-tauri/src/windows.rs` and `lifecycle.rs`).

use std::cell::RefCell;
use std::rc::Rc;

use slint::ComponentHandle;

use crate::app::{self, UiEvent};
use crate::mainwin::MainCtl;

thread_local! {
    static MAIN: RefCell<Option<Rc<MainCtl>>> = const { RefCell::new(None) };
}

pub fn main() -> Option<Rc<MainCtl>> {
    MAIN.with(|m| m.borrow().clone())
}

/// Create the main window: shown, or in the notification area for a sign-in
/// start (`autostart::start_mode`).
pub fn start(argv: &[String]) {
    let ctl = MainCtl::new();
    // A sign-in start stays in the notification area unless the user asked
    // for the window; the browser's host never brings it forward.
    // The start after an update is as VoltGet was before it.
    let quiet = crate::updater::after_update() || crate::autostart::start_mode(argv, app::pref_bool("startMinimized", true)) != crate::autostart::Start::Shown;
    // Linux without a notification area: a quiet start is a minimized window,
    // never one with no way back.
    if quiet && !crate::tray::host_available() {
        ctl.show(false);
        let _ = ctl.win.show();
        ctl.win.window().set_minimized(true);
    } else {
        ctl.show(!quiet);
    }
    MAIN.with(|m| *m.borrow_mut() = Some(ctl));
    crate::launch::route(argv);
}

/// A batch of Core events, to every window that shows downloads.
pub fn route(batch: Vec<UiEvent>) {
    // Before the windows: a finished download gets a completion window or a
    // notice, decided here for both.
    for ev in &batch {
        if let UiEvent::Core(e) = ev {
            // a Pause under way is seen through by the download's next state (`crate::pausing`)
            if let Some(id) = crate::pausing::ended_by(e) {
                crate::pausing::forget(id);
            }
            match e {
                voltget_app_api::CoreEvent::DownloadCompleted { id, .. } => crate::notify::finished(id.0, !crate::progress::claim_completion(id.0)),
                voltget_app_api::CoreEvent::DownloadFailed { id, .. } => crate::notify::failed(id.0),
                _ => crate::automation::on_core_event(e),
            }
        }
    }
    if let Some(m) = main() {
        m.on_events(&batch);
    }
    // a login on its way: whether its download went again (before the windows show it)
    crate::login::on_events(&batch);
    crate::progress::on_events(&batch);
    crate::present::on_events(&batch);
    crate::props::on_events(&batch);
    if batch.iter().any(|e| matches!(e, UiEvent::Core(voltget_app_api::CoreEvent::ConfigurationChanged))) {
        crate::options::on_config_changed();
    }
}

pub trait Look {
    fn refresh_look(&self);
}

impl Look for Rc<MainCtl> {
    fn refresh_look(&self) {
        MainCtl::refresh_look(self)
    }
}

pub fn each(f: impl Fn(&dyn Look)) {
    if let Some(m) = main() {
        f(&m);
    }
    crate::add::each(|a| a.refresh_look());
    crate::progress::refresh_look();
    crate::batch::refresh_look();
    crate::options::refresh_look();
    crate::help::refresh_look();
    crate::torrent::refresh_look();
    crate::props::refresh_look();
    crate::browser::refresh_look();
}

/// The centre of a window, physical pixels.
pub fn centre_of(w: &slint::Window) -> Option<(i32, i32)> {
    let p = w.position();
    let s = w.size();
    (s.width > 0).then(|| (p.x + s.width as i32 / 2, p.y + s.height as i32 / 2))
}

/// Place a window of `size` (logical) centred at `c` (physical), kept on screen.
pub fn center_at(w: &slint::Window, c: (i32, i32), size: (f32, f32)) {
    let k = w.scale_factor();
    let (pw, ph) = ((size.0 * k) as i32, (size.1 * k) as i32);
    let (mut x, mut y) = (c.0 - pw / 2, c.1 - ph / 2);
    if let Some((l, t, r, b)) = work_area_at(c) {
        x = x.clamp(l, (r - pw).max(l));
        y = y.clamp(t, (b - ph).max(t));
    }
    w.set_position(slint::PhysicalPosition::new(x, y));
}

/// Centred on another window (Add and Progress over the main window).
pub fn center_on(w: &slint::Window, over: &slint::Window, size: (f32, f32)) {
    match centre_of(over) {
        Some(c) if over.is_visible() => center_at(w, c, size),
        _ => {
            if let Some((l, t, r, b)) = work_area_at((0, 0)) {
                center_at(w, ((l + r) / 2, (t + b) / 2), size);
            }
        }
    }
}

/// Linux: a monitor's whole area (winit does not know the panels'), of the
/// monitor that holds `p`, else the main window's own, else the first. On
/// Wayland a window is not told where it is, and the compositor places it.
#[cfg(not(windows))]
fn work_area_at(p: (i32, i32)) -> Option<(i32, i32, i32, i32)> {
    use slint::winit_030::WinitWindowAccessor;
    let m = main()?;
    m.win
        .window()
        .with_winit_window(|w| {
            let rect = |mon: &slint::winit_030::winit::monitor::MonitorHandle| {
                let (pos, size) = (mon.position(), mon.size());
                (pos.x, pos.y, pos.x + size.width as i32, pos.y + size.height as i32)
            };
            let all: Vec<(i32, i32, i32, i32)> = w.available_monitors().map(|mon| rect(&mon)).filter(|r| r.2 > r.0 && r.3 > r.1).collect();
            all.iter().copied().find(|(l, t, r, b)| p.0 >= *l && p.0 < *r && p.1 >= *t && p.1 < *b).or_else(|| w.current_monitor().map(|mon| rect(&mon)).filter(|r| r.2 > r.0 && r.3 > r.1)).or_else(|| all.first().copied())
        })
        .flatten()
}

#[cfg(windows)]
fn work_area_at(p: (i32, i32)) -> Option<(i32, i32, i32, i32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    // SAFETY: plain monitor queries with a sized MONITORINFO.
    unsafe {
        let m = MonitorFromPoint(POINT { x: p.0, y: p.1 }, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        (GetMonitorInfoW(m, &mut mi) != 0).then(|| (mi.rcWork.left, mi.rcWork.top, mi.rcWork.right, mi.rcWork.bottom))
    }
}

/// The monitors there are: each one's work area and display scale, the
/// primary one first. None where the desktop places the windows itself.
#[cfg(not(windows))]
pub fn monitors() -> Vec<(crate::window_state::Area, f64)> {
    Vec::new()
}

#[cfg(windows)]
pub fn monitors() -> Vec<(crate::window_state::Area, f64)> {
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
    type Found = Vec<(bool, (crate::window_state::Area, f64))>;
    unsafe extern "system" fn one(m: HMONITOR, _: HDC, _: *mut RECT, out: LPARAM) -> i32 {
        let out = &mut *(out as *mut Found);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        let (mut x, mut y) = (96u32, 96u32);
        if GetMonitorInfoW(m, &mut mi) != 0 {
            let r = mi.rcWork;
            if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y) != 0 {
                x = 96;
            }
            out.push((mi.dwFlags & MONITORINFOF_PRIMARY != 0, ((r.left, r.top, (r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32), x as f64 / 96.0)));
        }
        1
    }
    let mut found: Found = Vec::new();
    // SAFETY: the callback is called before this returns, with `found`.
    unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(one), &mut found as *mut Found as LPARAM) };
    found.sort_by_key(|(primary, _)| !primary);
    found.into_iter().map(|(_, m)| m).collect()
}

/// A window's height before More Details grew it: its outer top and its
/// client height, physical pixels (what Less Details puts back), and the
/// display scale they were measured at (thousandths), so a window moved to a
/// monitor of another scale meanwhile is given back the same logical height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Height {
    pub top: i32,
    pub client_h: u32,
    pub scale_milli: u32,
}

/// A display scale in thousandths (1.25 is 1250).
pub fn milli(scale: f32) -> u32 {
    (scale * 1000.0).round().max(1.0) as u32
}

/// What the window's frame adds to its client's height: outer minus inner, as
/// `window_state::client_for` and `track_frame` count it (`set_size` takes the
/// client, the work area holds the whole window); 0 when Windows does not say.
#[cfg(not(windows))]
fn frame_h(w: &slint::Window) -> u32 {
    use slint::winit_030::WinitWindowAccessor;
    w.with_winit_window(|ww| ww.outer_size().height.saturating_sub(ww.inner_size().height)).unwrap_or(0)
}

#[cfg(windows)]
fn frame_h(w: &slint::Window) -> u32 {
    let Some(h) = crate::frame::hwnd_of(w) else { return 0 };
    let mut r = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 };
    // SAFETY: a plain query on a live window into a sized RECT.
    let ok = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect(h, &mut r) } != 0;
    if !ok {
        return 0;
    }
    ((r.bottom - r.top).max(0) as u32).saturating_sub(w.size().height)
}

/// Grow `w` downwards by `extra` logical pixels, its top kept while its
/// monitor has room below (`window_state::grown_keep_top`). The height it had
/// before, or `None` when it could not be measured (nothing changed).
pub fn grow_keep_top(w: &slint::Window, extra: f32) -> Option<Height> {
    let p = w.position();
    let s = w.size();
    if s.height == 0 {
        return None;
    }
    let (_, top, _, bottom) = work_area_at((p.x + s.width as i32 / 2, p.y))?;
    let frame = frame_h(w);
    let extra = (extra * w.scale_factor()).round().max(0.0) as u32;
    let (y, h) = crate::window_state::grown_keep_top(p.y, s.height, frame, extra, (top, bottom));
    if h != s.height {
        w.set_size(slint::PhysicalSize::new(s.width, h));
    }
    if y != p.y {
        w.set_position(slint::PhysicalPosition::new(p.x, y));
    }
    Some(Height { top: p.y, client_h: s.height, scale_milli: milli(w.scale_factor()) })
}

/// Give `w` back the height it had (Less Details), at the top it had, kept
/// inside its monitor's work area; its width stays as the user left it.
pub fn restore_height(w: &slint::Window, before: Height) {
    let p = w.position();
    let s = w.size();
    // measured before the resize: the frame is the same at either height
    let frame = frame_h(w);
    let area = work_area_at((p.x + s.width as i32 / 2, p.y)).map(|(_, top, _, bottom)| (top, bottom));
    let (y, h) = crate::window_state::given_back(before.top, before.client_h, before.scale_milli, milli(w.scale_factor()), frame, area);
    if s.height != h {
        w.set_size(slint::PhysicalSize::new(s.width, h));
    }
    if y != p.y {
        w.set_position(slint::PhysicalPosition::new(p.x, y));
    }
}

/// The centre of the work area of the monitor the person is using: the one
/// under the foreground window (the browser that just handed a download
/// over), else the one under the pointer. Physical pixels.
#[cfg(not(windows))]
pub fn user_monitor_centre() -> Option<(i32, i32)> {
    // Linux does not tell a program which window is in front or where the
    // pointer is outside its own windows: the main window's monitor.
    use slint::winit_030::WinitWindowAccessor;
    let m = main()?;
    let centre = m.win.window().with_winit_window(|w| {
        w.current_monitor().or_else(|| w.primary_monitor()).or_else(|| w.available_monitors().next()).map(|mon| {
            let (pos, size) = (mon.position(), mon.size());
            (pos.x + size.width as i32 / 2, pos.y + size.height as i32 / 2)
        })
    });
    centre.flatten().filter(|c| *c != (0, 0))
}

#[cfg(windows)]
pub fn user_monitor_centre() -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow};
    // SAFETY: plain queries; the MONITORINFO is sized, a null window is checked.
    unsafe {
        let fg = GetForegroundWindow();
        let m = if !fg.is_null() {
            MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
        } else {
            let mut p = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut p) == 0 {
                return None;
            }
            MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST)
        };
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        (GetMonitorInfoW(m, &mut mi) != 0).then(|| ((mi.rcWork.left + mi.rcWork.right) / 2, (mi.rcWork.top + mi.rcWork.bottom) / 2))
    }
}

/// Above the other windows, and staying there, without taking the keyboard:
/// the window of a download that started (owner requirement, 2026-12-28; it
/// was put at the top once, and the next click in the browser covered it).
/// Windows does not let a background process take the foreground
/// (`SetForegroundWindow` fails and only flashes the taskbar), and the person
/// is typing elsewhere anyway, so the window is restored if minimised and
/// never activated. Minimised by the person, it is an ordinary window again
/// ([`leave_top`]); VoltGet's own windows go over it ([`front_changed`]).
#[cfg(windows)]
pub fn keep_on_top(w: &slint::Window) {
    if let Some(h) = crate::frame::hwnd_of(w) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE};
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
        // SAFETY: plain calls on a live window.
        unsafe {
            if IsIconic(h) != 0 {
                ShowWindow(h, SW_SHOWNOACTIVATE);
            }
            SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, flags);
        }
    }
}

/// An ordinary window again, where it is among the others.
#[cfg(windows)]
pub fn leave_top(w: &slint::Window) {
    if let Some(h) = crate::frame::hwnd_of(w) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowPos, HWND_NOTOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE};
        // SAFETY: a plain call on a live window.
        unsafe { SetWindowPos(h, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) };
    }
}

#[cfg(not(windows))]
pub fn leave_top(_: &slint::Window) {}

/// Another window has, or loses, the keyboard (`crate::frame`). While it is
/// one of VoltGet's own that the person works in (Options, Properties, a file
/// picker, the main window's question), the Progress windows on top go right
/// behind it, so that they never cover it; they are on top again after.
#[cfg(windows)]
pub fn front_changed() {
    // not inside the window procedure, and once the change is done
    slint::Timer::single_shot(std::time::Duration::from_millis(30), || {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE};
        let mut held = Vec::new();
        crate::progress::each_on_top(|w| held.extend(crate::frame::hwnd_of(w)));
        if held.is_empty() {
            return;
        }
        // SAFETY: plain queries and calls; a null window has no process.
        unsafe {
            let front = GetForegroundWindow();
            let mut pid = 0;
            GetWindowThreadProcessId(front, &mut pid);
            let main = main().is_some_and(|m| crate::frame::hwnd_of(m.win.window()) == Some(front) && !m.win.get_dialog().shown);
            let over = pid == std::process::id() && !main && !crate::progress::is_ours(front);
            thread_local!(static OVER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
            if OVER.replace(over) && !over {
                crate::progress::hold_raised();
            }
            for h in held {
                SetWindowPos(h, if over { front } else { HWND_TOPMOST }, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
        }
    });
}

#[cfg(not(windows))]
pub fn front_changed() {}

#[cfg(not(windows))]
pub fn keep_on_top(w: &slint::Window) {
    // Linux: a window cannot be raised without being given the keyboard, so
    // it is restored if minimised and the desktop is asked to point it out
    // (its taskbar entry), which takes nothing from the browser.
    use slint::winit_030::WinitWindowAccessor;
    w.with_winit_window(|ww| {
        if ww.is_minimized().unwrap_or(false) {
            ww.set_minimized(false);
        }
        ww.request_user_attention(Some(slint::winit_030::winit::window::UserAttentionType::Informational));
    });
}

#[cfg(not(windows))]
pub fn bring_forward(w: &slint::Window) {
    use slint::winit_030::WinitWindowAccessor;
    w.with_winit_window(|ww| {
        if ww.is_minimized().unwrap_or(false) {
            ww.set_minimized(false);
        }
        ww.focus_window();
    });
}

#[cfg(windows)]
pub fn bring_forward(w: &slint::Window) {
    if let Some(h) = crate::frame::hwnd_of(w) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SetForegroundWindow, ShowWindow, SW_RESTORE, IsIconic};
        // SAFETY: plain calls on a live window.
        unsafe {
            if IsIconic(h) != 0 {
                ShowWindow(h, SW_RESTORE);
            }
            SetForegroundWindow(h);
        }
    }
}

pub fn show_main() {
    if let Some(m) = main() {
        let _ = m.win.show();
        bring_forward(m.win.window());
    }
}

/// Whether the main window is open, in front or not (not closed to the
/// notification area).
pub fn main_visible() -> bool {
    main().is_some_and(|m| m.win.window().is_visible())
}

/// Whether the main window is on screen and in front (where a notification
/// shows in the window rather than as a Windows toast).
#[cfg(not(windows))]
pub fn main_showing() -> bool {
    use slint::winit_030::WinitWindowAccessor;
    let Some(m) = main() else { return false };
    m.win.window().is_visible() && m.win.window().with_winit_window(|w| w.is_visible().unwrap_or(true) && !w.is_minimized().unwrap_or(false) && w.has_focus()).unwrap_or(false)
}

/// Whether the main window is on screen and in front (where a notification
/// shows in the window rather than as a Windows toast).
#[cfg(windows)]
pub fn main_showing() -> bool {
    let Some(m) = main() else { return false };
    let Some(h) = crate::frame::hwnd_of(m.win.window()) else { return false };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsIconic, IsWindowVisible};
    // SAFETY: plain queries on a live window.
    unsafe { IsWindowVisible(h) != 0 && IsIconic(h) == 0 && GetForegroundWindow() == h }
}

/// To the notification area (lib.rs CloseRequested / minimizeToTray).
pub fn hide_main() {
    if let Some(m) = main() {
        let _ = m.win.hide();
    }
}

/// The title bar's close: to the notification area, or exit, as Options says.
pub fn main_close_requested() {
    // Linux without a notification area to show VoltGet's icon: closing closes
    // (a hidden window would leave no way back but a second launch).
    if app::pref_str("closeAction").as_deref() == Some("exit") || !crate::tray::host_available() {
        exit_requested();
        return;
    }
    hide_main();
    // The first time, say where it went (notice.closeToTray).
    if !app::pref_bool("closeToTrayNoticeShown", false) {
        set_pref("closeToTrayNoticeShown", true.into());
        let t = app::lang();
        let notice = crate::notice::DesktopNotice {
            id: "close-to-tray".into(),
            title: t.s("notice.closeToTray.title"),
            body: t.s("notice.closeToTray.body"),
            detail: String::new(),
            kind: crate::notice::NoticeKind::Info,
            actions: vec![],
            timeout_ms: None,
        };
        if crate::toast::available() {
            app::shared().rt.spawn_blocking(move || {
                let _ = crate::toast::show(&notice);
            });
        }
    }
}

/// What Exit does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExitStep {
    /// The downloads are being saved and VoltGet closes when that is done:
    /// nothing more to ask.
    Saving,
    /// Nothing runs: leave at once.
    Now,
    /// Downloads run: ask first (confirm.exit).
    Ask,
}

fn exit_step(saving: bool, running: usize, unsaved: bool) -> ExitStep {
    if saving {
        ExitStep::Saving
    } else if running == 0 && !unsaved {
        ExitStep::Now
    } else {
        ExitStep::Ask
    }
}

thread_local! {
    /// Exit was confirmed and the Core is saving the downloads (`leave_saving`).
    static SAVING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Exit VoltGet: asked first while downloads run (confirm.exit).
pub fn exit_requested() {
    let running = main().map(|m| m.running_count()).unwrap_or(0);
    // The list cannot be saved now (F03): leaving loses what is not in it.
    let unsaved = main().and_then(|m| m.store_failing());
    match exit_step(SAVING.with(|s| s.get()), running, unsaved.is_some()) {
        ExitStep::Saving => {
            show_main();
            return;
        }
        ExitStep::Now => {
            app::exit();
            return;
        }
        ExitStep::Ask => {}
    }
    let t = app::lang();
    show_main();
    dialog(
        crate::Dialog {
            shown: true,
            kind: 1,
            title: t.s("confirm.exit.title").into(),
            body: [
                (running > 0).then(|| t.t("confirm.exit.body", &[("count", running.into())])),
                unsaved.as_ref().map(|_| format!("{} {}", t.s("store.failing"), t.s("store.failingBody"))),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n\n")
            .into(),
            detail: unsaved.map(|w| t.ltr(&w)).unwrap_or_default().into(),
            ok: t.s("confirm.exit.confirm").into(),
            ok_kind: 1,
            cancel: t.s("common.cancel").into(),
            extra: "".into(),
        },
        |a| {
            if a == "ok" {
                leave_saving();
            }
        },
    );
}

/// What the main window shows while the downloads are saved before VoltGet
/// closes: no Cancel, and its Exit button held (`dialog-ok-ready`), so it
/// can be neither answered nor pressed twice.
fn saving_dialog(t: &crate::i18n::I18n) -> crate::Dialog {
    crate::Dialog {
        shown: true,
        kind: 0,
        title: t.s("exit.saving.title").into(),
        body: t.s("exit.saving.body").into(),
        detail: "".into(),
        ok: t.s("confirm.exit.confirm").into(),
        ok_kind: 1,
        cancel: "".into(),
        extra: "".into(),
    }
}

/// Exit with downloads running, confirmed: each shows Pausing, the main
/// window says the downloads are being saved, and VoltGet closes once the
/// Core has saved them (its shutdown, inside the event loop: the window
/// keeps drawing instead of standing frozen; up to the Core's 10 s).
fn leave_saving() {
    SAVING.with(|s| s.set(true));
    if let Some(m) = main() {
        crate::pausing::shutting_down(m.running_ids());
    }
    dialog(saving_dialog(&app::lang()), |_| {});
    if let Some(m) = main() {
        m.win.set_dialog_ok_ready(false);
    }
    app::shut_down_then_exit();
}

/// The update takes over: downloads are saved as at Exit, nothing is asked
/// (it was, or nothing runs), and `main` installs or restarts at its end.
pub fn leave_for_update() {
    if !SAVING.with(|s| s.get()) {
        leave_saving();
    }
}

type Answer = Box<dyn Fn(&str)>;

thread_local! {
    static DIALOG: RefCell<Option<Answer>> = const { RefCell::new(None) };
    /// Each dialog shown gets the next number: whoever showed one can tell whether it is still theirs.
    static DIALOG_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The check box's state when the last dialog was answered.
    static CHECKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TOAST: RefCell<(Option<Answer>, Option<slint::Timer>)> = const { RefCell::new((None, None)) };
    static TICK: slint::Timer = slint::Timer::default();
    /// Round 98 (M1): the countdown that is running (how it reads now, its generation) and the number of
    /// the dialog that shows it (0 while another question has the window).
    static COUNTDOWN: RefCell<Option<(Rc<dyn Fn() -> crate::Dialog>, u64)>> = const { RefCell::new(None) };
    static COUNTDOWN_AS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Round 98 (M8): since when a toast shows and whether it is a warning; the ones waiting for their turn.
    static TOAST_UP: std::cell::Cell<Option<(std::time::Instant, bool)>> = const { std::cell::Cell::new(None) };
    static TOASTS: RefCell<std::collections::VecDeque<(crate::ToastView, Answer)>> = const { RefCell::new(std::collections::VecDeque::new()) };
    /// Gives a held dialog its approving button back (`dialog_hold_ok`).
    static HOLD: slint::Timer = slint::Timer::default();
}

/// Show an in-window dialog on the main window; `answer` gets "ok",
/// "cancel" or "extra".
pub fn dialog(d: crate::Dialog, answer: impl Fn(&str) + 'static) {
    dialog_with(d, "", answer);
}

/// A dialog with a check box under its text (`check` its label; empty for
/// none), whose state the answer reads through [`dialog_checked`]. Returns
/// the dialog's number ([`dialog_gen`]).
pub fn dialog_with(d: crate::Dialog, check: &str, answer: impl Fn(&str) + 'static) -> u64 {
    let Some(m) = main() else { return 0 };
    DIALOG.with(|x| *x.borrow_mut() = Some(Box::new(answer)));
    m.win.set_dialog_check(check.into());
    m.win.set_dialog_checked(false);
    m.win.set_dialog_ok_ready(true);
    HOLD.with(|h| h.stop());
    // round 98 (M4): a menu that was open stayed open over the question, and closing it afterwards took the
    // keyboard from the question; it closes first, then the question takes the keyboard
    m.win.invoke_close_menus(false);
    m.win.set_dialog(d);
    front_changed();
    // its Cancel has the keyboard, also when it took the place of another in
    // the same turn and the layer was not built again (batch 3 review)
    m.win.set_dialog_focus(m.win.get_dialog_focus().wrapping_add(1).max(1));
    DIALOG_GEN.with(|g| {
        g.set(g.get() + 1);
        g.get()
    })
}

/// Dialog `gen`'s approving button stays disabled for `hold` after it shows
/// (bridge.rs `OK_HOLD`): a click aimed at what was there a moment before
/// does not land on it. Its cancel button and Escape work at once.
pub fn dialog_hold_ok(gen: u64, hold: std::time::Duration) {
    let Some(m) = main() else { return };
    if dialog_gen() != gen {
        return;
    }
    m.win.set_dialog_ok_ready(false);
    HOLD.with(|h| {
        h.start(slint::TimerMode::SingleShot, hold, move || {
            if let Some(m) = main() {
                if dialog_gen() == gen {
                    m.win.set_dialog_ok_ready(true);
                }
            }
        })
    });
}

/// The number of the dialog shown last.
pub fn dialog_gen() -> u64 {
    DIALOG_GEN.with(|g| g.get())
}

/// Whether the answered dialog's check box was ticked.
pub fn dialog_checked() -> bool {
    CHECKED.with(|c| c.get())
}

/// Take down dialog `gen`, unanswered, if it still shows (its question was
/// answered elsewhere, or expired).
pub fn dialog_withdraw(gen: u64) {
    let Some(m) = main() else { return };
    if dialog_gen() == gen && m.win.get_dialog().shown {
        DIALOG.with(|x| x.borrow_mut().take());
        m.win.set_dialog(crate::Dialog::default());
        front_changed();
        m.win.set_dialog_check("".into());
    }
}

/// An answer the dialog does not take: its approving button ("ok", "extra")
/// pressed while it is held (`dialog_hold_ok`). The button is disabled then,
/// but a key can still reach it when it had the keyboard before the dialog
/// changed (batch 3 review); this is the backstop. Cancel always goes.
pub fn held_back(a: &str, ok_ready: bool) -> bool {
    !ok_ready && matches!(a, "ok" | "extra")
}

pub fn dialog_answer(a: &str) {
    if let Some(m) = main() {
        if held_back(a, m.win.get_dialog_ok_ready()) {
            tracing::info!(answer = a, "a dialog's approving button was pressed while held; ignored");
            return;
        }
        CHECKED.with(|c| c.set(!m.win.get_dialog_check().is_empty() && m.win.get_dialog_checked()));
        m.win.set_dialog(crate::Dialog::default());
        front_changed();
        m.win.set_dialog_check("".into());
    }
    // round 98 (M1): the countdown's tick is the countdown's own (its answer stops it): answering another
    // question no longer stops the clock of a countdown that is still running
    if let Some(f) = DIALOG.with(|x| x.borrow_mut().take()) {
        f(a);
    }
}

/// What a toast that arrives does (round 98, M8: there is one place for a
/// toast, and each new one took it at once, so a warning with its button was
/// gone a second after it appeared when anything else happened). `up`: how
/// long the one showing has been there (ms) and whether it is a warning.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Arrive {
    Show,
    Wait,
}

/// A notice has had its reading time after this long; a warning keeps its place.
pub const TOAST_READ_MS: u128 = 2500;

pub fn toast_arrives(up: Option<(u128, bool)>) -> Arrive {
    match up {
        None => Arrive::Show,
        Some((age, warn)) if !warn && age >= TOAST_READ_MS => Arrive::Show,
        Some(_) => Arrive::Wait,
    }
}

/// The reason to show under a toast's text: not when the text already says it.
pub fn toast_detail(text: &str, detail: &str) -> String {
    let d = detail.trim();
    if d.is_empty() || text.contains(d) {
        String::new()
    } else {
        d.to_string()
    }
}

/// An in-window toast (ui/Toasts.tsx), gone after a few seconds. One shows at
/// a time; the next waits for its turn (at most three wait).
pub fn in_app_toast(text: String, detail: String, kind: crate::notice::NoticeKind, action: Option<(String, String)>, run: impl Fn(&str) + 'static) {
    if main().is_none() {
        return;
    }
    let t = app::lang();
    let k = match kind {
        crate::notice::NoticeKind::Success => 0,
        crate::notice::NoticeKind::Info => 1,
        crate::notice::NoticeKind::Warn => 2,
    };
    let label = action.as_ref().map(|a| a.1.clone()).unwrap_or_default();
    let detail = toast_detail(&text, &detail);
    let view = crate::ToastView { shown: true, kind: k, text: text.into(), detail: detail.into(), action: label.into(), dismiss: t.s("clipboard.dismiss").into() };
    let id = action.map(|a| a.0).unwrap_or_default();
    let answer: Answer = Box::new(move |a: &str| {
        if a == "action" {
            run(&id)
        }
    });
    let up = TOAST_UP.with(|u| u.get()).map(|(since, warn)| (since.elapsed().as_millis(), warn));
    match toast_arrives(up) {
        Arrive::Show => toast_show(view, answer),
        Arrive::Wait => TOASTS.with(|q| {
            let mut q = q.borrow_mut();
            if q.len() >= 3 {
                q.pop_front();
            }
            q.push_back((view, answer));
        }),
    }
}

fn toast_show(view: crate::ToastView, answer: Answer) {
    let Some(m) = main() else { return };
    let warn = view.kind == 2;
    m.win.set_toast(view);
    TOAST_UP.with(|u| u.set(Some((std::time::Instant::now(), warn))));
    // with others waiting, each has half the time
    let secs = if TOASTS.with(|q| q.borrow().is_empty()) { 8 } else { 4 };
    TOAST.with(|x| {
        let mut x = x.borrow_mut();
        x.0 = Some(answer);
        let timer = x.1.get_or_insert_with(slint::Timer::default);
        timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_secs(secs), || toast_answer("timeout"));
    });
}

pub fn toast_answer(a: &str) {
    if let Some(m) = main() {
        m.win.set_toast(crate::ToastView::default());
    }
    TOAST_UP.with(|u| u.set(None));
    let f = TOAST.with(|x| x.borrow_mut().0.take());
    if let Some(f) = f {
        f(a);
    }
    // the next one waiting has its turn (unless the answer itself put one up)
    if TOAST_UP.with(|u| u.get()).is_some() {
        return;
    }
    let next = TOASTS.with(|q| q.borrow_mut().pop_front());
    if let Some((view, answer)) = next {
        toast_show(view, answer);
    }
}

/// What the countdown's one-second tick does (round 98, M1). The tick painted
/// the countdown over whatever dialog was up: the text said "Shut down in
/// 0:42" while the buttons belonged to another question ("Open without a scan
/// result?"), so Cancel did not cancel the shutdown and "Do it now" opened the
/// file. The countdown repaints only its own dialog, waits while another
/// question has the window, and shows again when that one is answered.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Tick {
    Repaint,
    Show,
    Wait,
}

pub fn countdown_tick(dialog_shown: bool, dialog_gen: u64, shown_as: u64) -> Tick {
    if !dialog_shown {
        Tick::Show
    } else if shown_as != 0 && dialog_gen == shown_as {
        Tick::Repaint
    } else {
        Tick::Wait
    }
}

/// Shows the running countdown as the window's dialog. `again`: it comes back
/// after another question, whose last click must not land on "Do it now".
fn countdown_show(again: bool) {
    let Some((render, gen)) = COUNTDOWN.with(|c| c.borrow().clone()) else { return };
    let shown_as = dialog_with(render(), "", move |a| {
        countdown_done();
        if a == "ok" {
            crate::automation::now();
        } else {
            crate::automation::cancel(Some(gen));
        }
    });
    COUNTDOWN_AS.with(|c| c.set(shown_as));
    if again {
        dialog_hold_ok(shown_as, std::time::Duration::from_millis(600));
    }
}

fn countdown_done() {
    COUNTDOWN.with(|c| c.borrow_mut().take());
    COUNTDOWN_AS.with(|c| c.set(0));
    TICK.with(|t| t.stop());
}

/// The completion countdown (CompletionCountdown.tsx), as a dialog.
pub fn countdown_started(c: &crate::automation::Countdown) {
    let gen = c.generation;
    let action = c.action.clone();
    let deadline = c.at_unix_ms;
    let render: Rc<dyn Fn() -> crate::Dialog> = Rc::new(move || {
        let t = app::lang();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        let left = deadline.saturating_sub(now) / 1000;
        let v = serde_json::to_value(&action).unwrap_or_default();
        let kind = v.get("kind").and_then(|k| k.as_str()).or_else(|| v.as_str()).unwrap_or_default().to_string();
        crate::Dialog {
            shown: true,
            kind: 1,
            title: t.s("completion.countdownTitle").into(),
            body: t.t("completion.countdown", &[("action", t.s(&format!("completion.action.{kind}")).into()), ("time", crate::i18n::I18n::clock(left).into())]).into(),
            detail: "".into(),
            ok: t.s("completion.now").into(),
            ok_kind: 1,
            cancel: t.s("common.cancel").into(),
            extra: "".into(),
        }
    });
    COUNTDOWN.with(|x| *x.borrow_mut() = Some((render, gen)));
    COUNTDOWN_AS.with(|c| c.set(0));
    // a question already up is one the user is in the middle of: the countdown shows when it is answered
    // (it replaced that question, with nothing holding its approving button)
    if main().is_some_and(|m| !m.win.get_dialog().shown) {
        countdown_show(false);
    }
    // the time left, while it shows
    TICK.with(|t| {
        t.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(1), move || {
            let Some(m) = main() else { return };
            let Some((render, _)) = COUNTDOWN.with(|c| c.borrow().clone()) else { return };
            match countdown_tick(m.win.get_dialog().shown, dialog_gen(), COUNTDOWN_AS.with(|c| c.get())) {
                Tick::Repaint => m.win.set_dialog(render()),
                Tick::Show => countdown_show(true),
                Tick::Wait => {}
            }
        })
    });
}

pub fn countdown_outcome(o: &crate::automation::Outcome) {
    // only the countdown's own dialog is taken down (it took down whatever question was showing)
    let shown_as = COUNTDOWN_AS.with(|c| c.get());
    countdown_done();
    if shown_as != 0 {
        dialog_withdraw(shown_as);
    }
    if let crate::automation::Outcome::Failed { message } = o {
        in_app_toast(app::lang().t("completion.failed", &[("message", message.clone().into())]), String::new(), crate::notice::NoticeKind::Warn, None, |_| {});
    }
}

/// Main window on a status (the "Show" action of a notice).
pub fn show_status(status: &str) {
    show_main();
    if let Some(m) = main() {
        m.nav_to(status);
    }
}

/// Store one preference and let everything that follows it follow.
pub fn set_pref(key: &str, v: serde_json::Value) {
    let mut patch = serde_json::Map::new();
    patch.insert(key.to_string(), v);
    match app::shared().prefs.set(patch) {
        Ok(values) => {
            crate::clipboard::apply(&values);
            app::refresh_look();
            if key == "showCompletionWindow" {
                crate::progress::completion_pref_changed();
            }
        }
        Err(e) => tracing::warn!(error = %e, "could not store the preference"),
    }
}


pub fn before_exit() {
    if let Some(m) = main() {
        m.save_place();
    }
    crate::clipboard::shutdown();
    crate::toast::clear();
    crate::tray::remove();
}

pub fn open_add(url: Option<String>) {
    crate::add::open(url);
}

/// Add Download with a link from the clipboard or a dropped file: asked for
/// as one the text's author chose (audit run 3, F7; `add::open_pasted`).
pub fn open_add_pasted(url: Option<String>) {
    crate::add::open_pasted(url);
}

pub fn open_batch() {
    crate::batch::open(Vec::new());
}

pub fn open_batch_with(urls: Vec<String>) {
    crate::batch::open(urls);
}

/// A file dropped on the main window.
pub fn dropped(p: std::path::PathBuf) {
    let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "torrent" => open_torrent_file(p.to_string_lossy().into_owned()),
        "txt" | "lst" | "csv" => {
            let read = move || -> Vec<String> {
                let text = std::fs::read(&p).ok().and_then(|b| crate::batch::text_of(&b)).unwrap_or_default();
                text.lines().map(str::trim).filter(|l| l.contains("://") || l.starts_with("magnet:")).map(str::to_string).collect()
            };
            crate::aside::run(read, |urls| match urls.len() {
                0 => {}
                1 => open_add_pasted(urls.into_iter().next()),
                _ => open_batch_with(urls),
            });
        }
        "url" => {
            // an Internet shortcut: [InternetShortcut] URL=...
            let read = move || std::fs::read_to_string(&p).ok().and_then(|s| s.lines().find_map(|l| l.strip_prefix("URL=")).map(|u| u.trim().to_string()));
            crate::aside::run(read, |url| {
                if url.is_some() {
                    open_add_pasted(url);
                }
            });
        }
        _ => {}
    }
}

/// A `.torrent` file opened from Explorer, dropped or launched: Add Torrent reads it (E9).
pub fn open_torrent_file(path: String) {
    crate::torrent::open(Some(crate::torrent::Source::File(path)));
}

/// A magnet link: Add Torrent, as the WebView2 shell routes it.
pub fn open_magnet(link: String) {
    crate::torrent::open(Some(crate::torrent::Source::Magnet(link)));
}

pub fn show_progress(id: u64) {
    crate::progress::open(id);
}

pub fn open_tool(id: &str, selected: Option<u64>) {
    match id {
        "about" => crate::about::open(),
        "help" => crate::help::open(None),
        "torrent" => crate::torrent::open(None),
        // Properties: the selected download's, on the section asked for (Torrent Tools)
        "properties" => {
            if let Some(id) = selected {
                crate::props::open(id, None);
            }
        }
        x if x.starts_with("properties:") => {
            if let Some(id) = selected {
                crate::props::open(id, Some(&x[11..]));
            }
        }
        x if x.starts_with("help:") => crate::help::open(Some(&x[5..])),
        "options" => crate::options::open(None),
        "browser" => crate::browser::open(),
        "cloud" => crate::options::open(Some("cloud")),
        "torrentSettings" => crate::options::open(Some("torrents")),
        // round 98 (M15): the status bar's Volt Boost opens the acceleration settings (it did nothing)
        "voltBoost" => crate::options::open(Some("connections")),
        "rules" => crate::options::open(Some("rules")),
        _ => tracing::info!(id, ?selected, "tool window not built yet"),
    }
}

/// The status bar's browser segment, from the browsers' real state (browser.rs `summarize`).
pub fn browser_status_text() -> String {
    crate::browser::status_text()
}

pub fn browser_needs_attention() -> bool {
    crate::browser::status_attention()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_asks_while_downloads_run_and_waits_once_it_saves_them() {
        assert_eq!(exit_step(false, 0, false), ExitStep::Now);
        assert_eq!(exit_step(false, 0, true), ExitStep::Ask, "what is not saved is lost: asked first (F03)");
        assert_eq!(exit_step(false, 3, false), ExitStep::Ask);
        // saving: a second Exit (tray, menu, the title bar's close) asks nothing again
        assert_eq!(exit_step(true, 3, false), ExitStep::Saving);
        assert_eq!(exit_step(true, 0, true), ExitStep::Saving);
    }

    #[test]
    fn the_saving_dialog_cannot_be_answered() {
        let t = crate::i18n::I18n::new("en");
        let d = saving_dialog(&t);
        assert!(d.shown);
        assert_eq!(d.title.as_str(), "Saving downloads");
        assert!(d.body.as_str().starts_with("VoltGet is saving where each download stopped"));
        assert!(d.cancel.is_empty() && d.extra.is_empty(), "no Cancel (Escape answers nothing), no third button");
        // its Exit is held: a press is ignored, as `dialog_answer` checks
        assert!(held_back("ok", false));
        let code = include_str!("windows.rs");
        let leave = &code[code.find("fn leave_saving()").expect("leave_saving")..];
        let leave = &leave[..leave.find("
}").expect("its end")];
        assert!(leave.contains("set_dialog_ok_ready(false)") && leave.contains("app::shut_down_then_exit()"));
        assert!(!leave.contains("app::exit()"), "VoltGet closes when the Core is done, not before");
    }

    // ── round 98 ──

    /// A8 / R13 / M13: the shared check box was a mouse target only: Tab passed it and Space did nothing
    /// (Batch's "Expand patterns", the sign-in panels' "Remember", a question's "Always trust this site").
    #[test]
    fn the_check_box_works_from_the_keyboard() {
        let w = include_str!("../ui/widgets.slint").replace("\r\n", "\n");
        let c = &w[w.find("export component Checkbox").expect("Checkbox")..];
        let c = &c[..c[1..].find("\nexport component ").map(|i| i + 1).unwrap_or(c.len())];
        assert!(c.contains("cfs := FocusScope"), "it takes the keyboard");
        assert!(c.contains("if (e.text == \" \") { checked = !checked; root.toggled(checked); return accept; }"), "Space ticks it");
        assert!(c.contains("if cfs.has-focus && cfs.enabled: Rectangle"), "and shows where the keyboard is");
        assert!(c.contains("forward-focus: cfs;"));
    }

    /// A13: a dropped list file goes through the same reader as Import.
    #[test]
    fn a_dropped_list_is_read_as_import_reads_it() {
        let src = include_str!("windows.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let f = &code[code.find("pub fn dropped(").expect("dropped")..];
        assert!(f[..f.find("\n}\n").unwrap()].contains("crate::batch::text_of("));
    }

    // ── round 98, the main window's layers ──

    /// M1: the countdown's tick painted "Shut down in 0:42" over whatever dialog was up, whose buttons
    /// then answered a different question. It repaints its own dialog only.
    #[test]
    fn the_countdown_repaints_only_its_own_dialog() {
        assert_eq!(countdown_tick(true, 7, 7), Tick::Repaint, "its own dialog shows");
        assert_eq!(countdown_tick(true, 8, 7), Tick::Wait, "another question took the window: left alone");
        assert_eq!(countdown_tick(true, 8, 0), Tick::Wait, "it started while a question was up: it waits");
        assert_eq!(countdown_tick(false, 8, 7), Tick::Show, "that question was answered: the countdown is back");
        assert_eq!(countdown_tick(false, 7, 0), Tick::Show);
        let src = include_str!("windows.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let answer = &code[code.find("pub fn dialog_answer(").expect("dialog_answer")..];
        let answer = &answer[..answer.find("\n}\n").unwrap()];
        assert!(!answer.contains("TICK.with"), "answering another question does not stop the countdown's clock");
        let outcome = &code[code.find("pub fn countdown_outcome(").expect("countdown_outcome")..];
        let outcome = &outcome[..outcome.find("\n}\n").unwrap()];
        assert!(outcome.contains("dialog_withdraw(shown_as)") && !outcome.contains("set_dialog(crate::Dialog::default())"), "the outcome takes down the countdown's dialog, not any dialog");
        let show = &code[code.find("fn countdown_show(").expect("countdown_show")..];
        assert!(show[..show.find("\n}\n").unwrap()].contains("dialog_hold_ok("), "back after another question, its approving button is held a moment");
    }

    /// M4: a question closes an open menu before it takes the keyboard.
    #[test]
    fn a_question_closes_an_open_menu() {
        let src = include_str!("windows.rs").replace("\r\n", "\n");
        let f = &src[src.find("pub fn dialog_with(").expect("dialog_with")..];
        let f = &f[..f.find("\n}\n").unwrap()];
        let (close, set) = (f.find("invoke_close_menus(false)").expect("the menus are closed"), f.find("m.win.set_dialog(d)").unwrap());
        assert!(close < set, "first the menu, then the question");
    }

    /// M8: one place for a toast, and every new one took it at once: a warning with its button was gone a
    /// second after it appeared. A warning keeps its place; any notice has its reading time; the next waits.
    #[test]
    fn a_toast_waits_for_its_turn() {
        assert_eq!(toast_arrives(None), Arrive::Show);
        assert_eq!(toast_arrives(Some((100, false))), Arrive::Wait, "the one showing has not been read yet");
        assert_eq!(toast_arrives(Some((TOAST_READ_MS, false))), Arrive::Show);
        assert_eq!(toast_arrives(Some((7000, true))), Arrive::Wait, "a warning is not replaced");
        // the reason is shown under the text, unless the text already says it
        assert_eq!(toast_detail("Could not download a.zip: the server refused", "the server refused"), "");
        assert_eq!(toast_detail("Could not download a.zip", " the server refused "), "the server refused");
        assert_eq!(toast_detail("Moved", ""), "");
        let src = include_str!("windows.rs").replace("\r\n", "\n");
        assert!(!src.split("#[cfg(test)]").next().unwrap().contains("_detail: String"), "a toast's reason is not thrown away");
        let ui = include_str!("../ui/main.slint").replace("\r\n", "\n");
        let t = &ui[ui.find("    if toast.shown: Rectangle {").expect("the toast")..];
        let t = &t[..t.find("    if speed.shown: Rectangle {").unwrap()];
        assert!(t.contains("text: toast.text;") && t.contains("wrap: word-wrap") && t.contains("toast.detail"), "the text wraps and the reason shows");
        assert!(!t.contains("text: toast.text; font-size: Theme.fs-sm; vertical-alignment: center; overflow: elide"), "not one line cut at 330 px");
    }

    /// M2, M3: every layer drawn over the main window keeps the keyboard (its two ends and the direction Tab
    /// was going), and no menu opens from a press on the toolbar strip while one is open.
    #[test]
    fn every_layer_keeps_the_keyboard() {
        let ui = include_str!("../ui/main.slint").replace("\r\n", "\n");
        for (layer, tag) in [("speed", "spt"), ("info", "ift"), ("tags", "tgt"), ("tbc", "tbt"), ("refresh", "rft"), ("dialog", "dgt")] {
            let body = &ui[ui.find(&format!("    if {layer}.shown: Rectangle {{")).unwrap_or_else(|| panic!("the {layer} layer"))..];
            let body = &body[..body[1..].find("\n    }\n").map(|i| i + 1).unwrap()];
            assert!(body.contains(&format!("{tag}-s := TrapEdge")) && body.contains(&format!("{tag}-e := TrapEdge")), "{layer}: both ends");
            assert!(body.contains("if (e.text == Key.Tab) { root.trap-dir = 1; return reject; }") && body.contains("root.trap-dir = -1;"), "{layer}: the direction is noted");
            let (s, e) = (body.find(&format!("{tag}-s := TrapEdge")).unwrap(), body.find(&format!("{tag}-e := TrapEdge")).unwrap());
            assert!(s < e && !body[e..].contains("Btn {") && !body[..s].contains("Btn {"), "{layer}: every button is between the two ends");
        }
        let f = &ui[ui.find("    public function pointer-down(").expect("pointer-down")..];
        let f = &f[..f.find("    changed height =>").unwrap()];
        assert!(f.contains("right && !root.modal && show-toolbar"), "no toolbar menu over an open layer");
        let code = include_str!("mainwin.rs").replace("\r\n", "\n");
        assert!(code.contains("w.on_focus_step("), "the window's own step is connected");
        for n in 1..=6 {
            assert!(crate::app::focus_step_allowed(n));
        }
        assert!(!crate::app::focus_step_allowed(40), "a layer with nothing to stop on does not spin");
    }

    /// M15: the status bar's Volt Boost button opens the acceleration settings and reads the setting.
    #[test]
    fn volt_boost_in_the_status_bar_does_something() {
        let src = include_str!("windows.rs").replace("\r\n", "\n");
        assert!(src.contains("\"voltBoost\" => crate::options::open(Some(\"connections\")),"));
        let code = include_str!("mainwin.rs").replace("\r\n", "\n");
        assert!(code.contains("\"statusbar.boostSingle\"") && code.contains("Acceleration::SingleConnection"));
        assert!(crate::options::PAGES.iter().any(|p| p.0 == "connections"), "the page it opens exists");
    }
}
