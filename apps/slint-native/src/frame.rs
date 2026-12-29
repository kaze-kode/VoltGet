// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's own title bar, as Windows sees it (`caption.rs` and
//! `windows::own_frame` of the WebView2 shell, for a native window).
//!
//! The window keeps the system's frame styles (so Aero Snap, Snap Assist,
//! Win+arrows, the taskbar's minimize/restore, the shadow and the resize
//! borders stay Windows'), and a subclass gives the whole window to the
//! client area (`WM_NCCALCSIZE`) and answers `WM_NCHITTEST` the way a native
//! title bar does: `HTCAPTION` over the bar (drag, double-click to maximize,
//! the system menu on a right-click), the resize edges, and `HTMAXBUTTON`
//! over the maximize button, which is Windows 11's documented contract for
//! Snap Layouts. Over that button the pointer is Windows': its hover and
//! pressed states are reported to the window, which draws them.

use std::cell::Cell;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy, Debug)]
pub struct FrameSpec {
    /// The title bar's height, logical pixels.
    pub caption: f32,
    /// Caption buttons at the end, 46 logical pixels each.
    pub buttons: u32,
    /// Which of them (counted from the end, close = 0) is maximize.
    pub max_index: Option<u32>,
    pub resizable: bool,
    /// Logical pixels at the start of the bar that are controls, not caption
    /// (none for most windows).
    pub start_hole: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameState {
    pub max_hot: bool,
    pub max_down: bool,
    pub active: bool,
    pub maximized: bool,
    pub minimized: bool,
}

struct Data {
    spec: Cell<FrameSpec>,
    state: Cell<FrameState>,
    report: Box<dyn Fn(FrameState)>,
}

const ID: usize = 0x564F_4C54; // "VOLT"

/// What a point of the title bar is: the caption buttons sit at its end (the
/// left under dir=rtl, as the page mirrors the bar), so is any control at
/// its start.
fn caption_hit(x: f32, w: f32, k: f32, spec: &FrameSpec, rtl: bool) -> u32 {
    let bw = 46.0 * k;
    let from_end = if rtl { x } else { w - x } / bw;
    if from_end >= 0.0 && from_end < spec.buttons as f32 {
        let i = from_end as u32;
        return if Some(i) == spec.max_index { HTMAXBUTTON } else { HTCLIENT };
    }
    let from_start = if rtl { w - x } else { x };
    if from_start < spec.start_hole * k {
        return HTCLIENT;
    }
    HTCAPTION
}

pub fn hwnd_of(w: &slint::Window) -> Option<HWND> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;
    w.with_winit_window(|ww| match ww.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
        _ => None,
    })
    .flatten()
}

/// Rounded corners, no system edge line (the window draws its own), and the
/// system menu/shadow in the app's theme.
pub fn style(hwnd: HWND, dark: bool) {
    const COLOR_NONE: u32 = 0xFFFF_FFFE;
    let round: i32 = DWMWCP_ROUND;
    let dark: i32 = dark as i32;
    // SAFETY: a live window handle and values of the size DWM documents.
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE as u32, (&round as *const i32).cast(), 4);
        DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR as u32, (&COLOR_NONE as *const u32).cast(), 4);
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, (&dark as *const i32).cast(), 4);
    }
}

/// Give `hwnd` VoltGet's title bar. `report` gets every change of the
/// maximize button's hover/press, activation and maximized state, on the UI
/// thread (deferred: never inside the window procedure).
/// The theme changed: the title bar's dark mode follows it.
pub fn restyle(w: &slint::Window, dark: bool) {
    if let Some(hwnd) = hwnd_of(w) {
        style(hwnd, dark);
    }
}

/// Listen to a window's events beside its frame (`frame_linux.rs`, where the
/// frame is the window's one event filter, hands them on; here the frame is
/// a window subclass and the filter is free).
pub fn also(w: &slint::Window, f: impl FnMut(&slint::Window, &slint::winit_030::winit::event::WindowEvent) -> slint::winit_030::EventResult + 'static) {
    use slint::winit_030::WinitWindowAccessor;
    w.on_winit_window_event(f);
}

pub fn install(hwnd: HWND, spec: FrameSpec, report: impl Fn(FrameState) + 'static) {
    let data = Box::new(Data { spec: Cell::new(spec), state: Cell::new(FrameState { active: true, ..Default::default() }), report: Box::new(report) });
    // SAFETY: the box lives until WM_NCDESTROY, where the subclass is removed
    // and the box dropped. SWP_FRAMECHANGED makes WM_NCCALCSIZE apply now.
    unsafe {
        SetWindowSubclass(hwnd, Some(subclass), ID, Box::into_raw(data) as usize);
        SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn scale(hwnd: HWND) -> f32 {
    // SAFETY: plain query on a live window.
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd) };
    if dpi == 0 {
        1.0
    } else {
        dpi as f32 / 96.0
    }
}

#[allow(dead_code)]
fn frame_thickness(hwnd: HWND) -> (i32, i32) {
    // SAFETY: plain metric queries.
    unsafe {
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
        let pad = windows_sys::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
        (
            windows_sys::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + pad,
            windows_sys::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + pad,
        )
    }
}

fn is_maximized(hwnd: HWND) -> bool {
    // SAFETY: plain query.
    unsafe { IsZoomed(hwnd) != 0 }
}

fn set(data: &Data, f: impl FnOnce(&mut FrameState)) {
    let mut s = data.state.get();
    let before = s;
    f(&mut s);
    if s != before {
        data.state.set(s);
        (data.report)(s);
    }
}

unsafe extern "system" fn subclass(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, ref_data: usize) -> LRESULT {
    let data = &*(ref_data as *const Data);
    match msg {
        WM_NCACTIVATE => {
            set(data, |s| s.active = wparam != 0);
            crate::windows::front_changed();
            // No caption of Windows' own is repainted over the window's.
            return DefSubclassProc(hwnd, msg, wparam, -1);
        }
        WM_SIZE => {
            let maximized = wparam as u32 == SIZE_MAXIMIZED;
            let minimized = wparam as u32 == SIZE_MINIMIZED;
            set(data, |s| {
                s.maximized = maximized;
                s.minimized = minimized;
            });
        }
        WM_NCHITTEST => {
            // winit's undecorated window is all client (no invisible frame), so
            // the resize edges, the caption and the maximize button are
            // answered here, as a native title bar would answer them.
            let spec = data.spec.get();
            let mut pt = POINT { x: (lparam & 0xFFFF) as i16 as i32, y: ((lparam >> 16) & 0xFFFF) as i16 as i32 };
            ScreenToClient(hwnd, &mut pt);
            let mut rc = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            GetClientRect(hwnd, &mut rc);
            let (w, h) = (rc.right, rc.bottom);
            let k = scale(hwnd);
            if spec.resizable && !is_maximized(hwnd) {
                let e = (6.0 * k).round() as i32;
                let corner = (16.0 * k) as i32;
                let (l, r, t, b) = (pt.x < e, pt.x >= w - e, pt.y < e.min((4.0 * k) as i32 + 1), pt.y >= h - e);
                let hit = if (t && pt.x < corner) || (l && pt.y < corner) {
                    HTTOPLEFT
                } else if (t && pt.x >= w - corner) || (r && pt.y < corner) {
                    HTTOPRIGHT
                } else if (b && pt.x < corner) || (l && pt.y >= h - corner) {
                    HTBOTTOMLEFT
                } else if (b && pt.x >= w - corner) || (r && pt.y >= h - corner) {
                    HTBOTTOMRIGHT
                } else if t {
                    HTTOP
                } else if b {
                    HTBOTTOM
                } else if l {
                    HTLEFT
                } else if r {
                    HTRIGHT
                } else {
                    HTNOWHERE
                };
                if hit != HTNOWHERE {
                    return hit as LRESULT;
                }
            }
            if (pt.y as f32) < spec.caption * k {
                return caption_hit(pt.x as f32, w as f32, k, &spec, crate::app::lang().rtl()) as LRESULT;
            }
            return HTCLIENT as LRESULT;
        }
        WM_NCMOUSEMOVE => {
            let over = wparam as u32 == HTMAXBUTTON;
            if over {
                let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE | TME_NONCLIENT, hwndTrack: hwnd, dwHoverTime: 0 };
                TrackMouseEvent(&mut t);
            }
            set(data, |s| {
                s.max_hot = over;
                if !over {
                    s.max_down = false;
                }
            });
            if over {
                return 0;
            }
        }
        WM_NCMOUSELEAVE | WM_MOUSEMOVE => {
            set(data, |s| {
                s.max_hot = false;
                s.max_down = false;
            });
        }
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if wparam as u32 == HTMAXBUTTON => {
            set(data, |s| s.max_down = true);
            return 0;
        }
        WM_NCLBUTTONUP if wparam as u32 == HTMAXBUTTON => {
            if data.state.get().max_down {
                set(data, |s| s.max_down = false);
                ShowWindow(hwnd, if is_maximized(hwnd) { SW_RESTORE } else { SW_MAXIMIZE });
            }
            return 0;
        }
        WM_NCDESTROY => {
            RemoveWindowSubclass(hwnd, Some(subclass), ID);
            drop(Box::from_raw(ref_data as *mut Data));
        }
        _ => {}
    }
    DefSubclassProc(hwnd, msg, wparam, lparam)
}

/// Install VoltGet's frame on a Slint window once it has its native window
/// (winit creates it when the event loop runs), then report state changes
/// through `report` on the event loop.
pub fn attach<C: slint::ComponentHandle + 'static>(c: &C, spec: FrameSpec, dark: bool, report: impl Fn(FrameState) + Clone + 'static) {
    if let Some(hwnd) = hwnd_of(c.window()) {
        style(hwnd, dark);
        crate::brand::apply(hwnd);
        let r = report.clone();
        install(hwnd, spec, move |s| {
            let r = r.clone();
            // Never re-enter Slint from inside the window procedure.
            slint::Timer::single_shot(std::time::Duration::ZERO, move || r(s));
        });
        return;
    }
    // Not created yet: try again on the next turn of the event loop.
    let weak = c.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(1), move || {
        if let Some(c) = weak.upgrade() {
            attach(&c, spec, dark, report);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_buttons_follow_the_reading_direction() {
        // the main window: 1180 px, close / maximize / minimize, maximize second from the end
        let spec = FrameSpec { caption: 34.0, buttons: 3, max_index: Some(1), resizable: true, start_hole: 0.0 };
        assert_eq!(caption_hit(1170.0, 1180.0, 1.0, &spec, false), HTCLIENT); // close
        assert_eq!(caption_hit(1110.0, 1180.0, 1.0, &spec, false), HTMAXBUTTON);
        assert_eq!(caption_hit(60.0, 1180.0, 1.0, &spec, false), HTCAPTION);
        // dir=rtl: close at the left, maximize next to it, the brand at the right is caption
        assert_eq!(caption_hit(10.0, 1180.0, 1.0, &spec, true), HTCLIENT);
        assert_eq!(caption_hit(70.0, 1180.0, 1.0, &spec, true), HTMAXBUTTON);
        assert_eq!(caption_hit(1110.0, 1180.0, 1.0, &spec, true), HTCAPTION);
        // 150 %: the buttons are 69 px
        assert_eq!(caption_hit(100.0, 1770.0, 1.5, &spec, true), HTMAXBUTTON);
        // a control at the start of the bar
        let hole = FrameSpec { start_hole: 40.0, ..spec };
        assert_eq!(caption_hit(20.0, 1180.0, 1.0, &hole, false), HTCLIENT);
        assert_eq!(caption_hit(1160.0, 1180.0, 1.0, &hole, true), HTCLIENT);
        assert_eq!(caption_hit(600.0, 1180.0, 1.0, &hole, true), HTCAPTION);
    }
}
