// SPDX-License-Identifier: AGPL-3.0-only
//! The main window's title bar, as Windows sees it.
//!
//! The main window draws its own title bar (`main/TitleBar.tsx`), as the
//! Progress window does: the page is the caption and Tauri gives it what a
//! caption does (drag by it, double-click to maximize or restore, Aero Snap
//! and Snap Assist by dragging), and the frame stays the system's (its resize
//! borders, Win+arrows, Win+Z, the taskbar's minimize and restore). Two things
//! a page cannot do by itself, and this module does:
//!
//! - **Snap Layouts.** Windows 11 offers its layouts when the pointer rests on
//!   a window's maximize button, which it knows by `WM_NCHITTEST` answering
//!   `HTMAXBUTTON` (the documented contract for custom title bars). The page
//!   lives inside WebView2's own windows, which answer for every point of it,
//!   so VoltGet keeps one small window of its own over the page's maximize
//!   button, as Windows Terminal does over its own: it draws nothing (the
//!   page's button shows through), answers `HTMAXBUTTON`, tells the page when
//!   the pointer is over it or pressing it (so the page's button shows its
//!   hover and pressed states), and maximizes or restores on a click. The
//!   keyboard reaches the page's button as before.
//! - **The system menu** — Restore, Move, Size, Minimize, Maximize, Close — on
//!   a right-click on the title bar, or Alt+Space, at the place Windows puts it.

use serde::{Deserialize, Serialize};
use tauri::{Runtime, WebviewWindow};

/// The page's maximize button is hovered or pressed (sent to that window only).
pub const EV_CAPTION: &str = "voltget://caption_max";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CaptionState {
    pub hover: bool,
    pub pressed: bool,
}

/// A rectangle in the page's CSS pixels, from the window's client origin.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct CssRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// A CSS rectangle in the window's physical pixels (left, top, width, height):
/// each edge rounded on its own, so the button and its neighbours still meet
/// exactly at every scale. Nothing for an empty or nonsensical rectangle.
pub fn physical(r: CssRect, scale: f64) -> Option<(i32, i32, i32, i32)> {
    let finite = [r.x, r.y, r.width, r.height, scale].iter().all(|v| v.is_finite());
    if !finite || scale <= 0.0 || r.width <= 0.0 || r.height <= 0.0 {
        return None;
    }
    let left = (r.x * scale).round() as i32;
    let top = (r.y * scale).round() as i32;
    let right = ((r.x + r.width) * scale).round() as i32;
    let bottom = ((r.y + r.height) * scale).round() as i32;
    (right > left && bottom > top).then_some((left, top, right - left, bottom - top))
}

/// Which system-menu commands apply now, as a native title bar would have
/// them: Restore when maximized or minimized; Move unless maximized; Size
/// and Maximize only for a resizable window that is not maximized.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuState {
    pub restore: bool,
    pub moves: bool,
    pub size: bool,
    pub minimize: bool,
    pub maximize: bool,
}

pub fn menu_state(maximized: bool, minimized: bool, resizable: bool) -> MenuState {
    MenuState {
        restore: maximized || minimized,
        moves: !maximized,
        size: resizable && !maximized && !minimized,
        minimize: !minimized,
        maximize: resizable && !maximized,
    }
}

/// Puts the hit window over the page's maximize button, or takes it away
/// (`rect: null`: the page shows no maximize button, or is in a state where
/// it should not act).
#[tauri::command]
pub fn caption_max_rect<R: Runtime>(window: WebviewWindow<R>, rect: Option<CssRect>) -> Result<(), String> {
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let place = rect.and_then(|r| physical(r, scale));
    let label = window.label().to_string();
    window.run_on_main_thread(move || imp::place(&label, place)).map_err(|e| e.to_string())
}

/// The system menu, at the pointer (`at_pointer`, a right-click on the title
/// bar) or where Alt+Space puts it (under the title bar's start).
#[tauri::command]
pub fn caption_system_menu<R: Runtime>(window: WebviewWindow<R>, at_pointer: bool) -> Result<(), String> {
    let scale = window.scale_factor().map_err(|e| e.to_string())?;
    let w = window.clone();
    window.run_on_main_thread(move || imp::system_menu(&w, at_pointer, scale)).map_err(|e| e.to_string())
}

/// Gives a window its Snap Layouts hit window (Windows 11); elsewhere nothing.
pub fn install<R: Runtime>(window: &WebviewWindow<R>) {
    if let Err(e) = imp::install(window) {
        tracing::warn!(target: "voltget::caption", "no Snap Layouts hit window: {e}");
    }
}

#[cfg(windows)]
mod imp {
    use super::{menu_state, CaptionState, EV_CAPTION};
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use tauri::{Emitter, Runtime, WebviewWindow};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, EnableMenuItem, GetCursorPos, GetSystemMenu, GetWindowLongPtrW, GetWindowLongW, IsIconic, IsZoomed, LoadCursorW, PostMessageW,
        RegisterClassW, SetCursor, SetMenuDefaultItem, SetWindowLongPtrW, SetWindowPos, ShowWindow, TrackPopupMenu, GWLP_USERDATA, GWL_STYLE, HTMAXBUTTON, HWND_TOP, IDC_ARROW, MF_BYCOMMAND,
        MF_ENABLED, MF_GRAYED, SC_CLOSE, SC_MAXIMIZE, SC_MINIMIZE, SC_MOVE, SC_RESTORE, SC_SIZE, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_MAXIMIZE,
        SW_RESTORE, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TPM_TOPALIGN, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE,
        WM_NCMOUSEMOVE, WM_SETCURSOR, WM_SYSCOMMAND, WNDCLASSW, WS_CHILD, WS_CLIPSIBLINGS, WS_THICKFRAME,
    };

    /// One hit window per VoltGet window that has one (label → HWND).
    fn registry() -> &'static Mutex<HashMap<String, usize>> {
        static R: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
        R.get_or_init(Default::default)
    }

    /// What a hit window knows: its owner, how to tell the page, and the
    /// state it last told it.
    struct Hit {
        owner: HWND,
        tell: Box<dyn Fn(CaptionState)>,
        state: CaptionState,
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    const CLASS: &str = "VoltGetCaptionHit";

    unsafe extern "system" fn hit_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let hit = GetWindowLongPtrW(h, GWLP_USERDATA) as *mut Hit;
        let tell = |hit: &mut Hit, next: CaptionState| {
            if hit.state != next {
                hit.state = next;
                (hit.tell)(next);
            }
        };
        match msg {
            // The maximize button, to Windows: Snap Layouts on hover (Windows 11).
            WM_NCHITTEST => return HTMAXBUTTON as LRESULT,
            WM_SETCURSOR => {
                SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_ARROW));
                return 1;
            }
            WM_NCMOUSEMOVE => {
                if let Some(hit) = hit.as_mut() {
                    if !hit.state.hover {
                        let mut track = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE | TME_NONCLIENT, hwndTrack: h, dwHoverTime: 0 };
                        TrackMouseEvent(&mut track);
                    }
                    tell(hit, CaptionState { hover: true, ..hit.state });
                }
            }
            WM_NCMOUSELEAVE => {
                if let Some(hit) = hit.as_mut() {
                    tell(hit, CaptionState::default());
                }
            }
            // A click is the page's button's: pressed while down, acted on
            // when released over it. Never the system's own caption-button
            // tracking, which would draw a classic button over the page.
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK => {
                if let Some(hit) = hit.as_mut() {
                    tell(hit, CaptionState { hover: true, pressed: true });
                }
                return 0;
            }
            WM_NCLBUTTONUP => {
                if let Some(hit) = hit.as_mut() {
                    let was = hit.state.pressed;
                    tell(hit, CaptionState { hover: true, pressed: false });
                    if was {
                        let owner = hit.owner;
                        ShowWindow(owner, if IsZoomed(owner) != 0 { SW_RESTORE } else { SW_MAXIMIZE });
                    }
                }
                return 0;
            }
            WM_NCDESTROY if !hit.is_null() => {
                SetWindowLongPtrW(h, GWLP_USERDATA, 0);
                drop(Box::from_raw(hit));
            }
            _ => {}
        }
        DefWindowProcW(h, msg, wp, lp)
    }

    pub fn install<R: Runtime>(window: &WebviewWindow<R>) -> Result<(), String> {
        let owner = window.hwnd().map_err(|e| e.to_string())?.0 as HWND;
        let class = wide(CLASS);
        // SAFETY: plain Win32 window creation on the UI thread (Tauri's setup);
        // the class names a procedure with the documented signature, and the
        // `Hit` handed to the window is owned by it until WM_NCDESTROY frees it.
        unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            static REGISTERED: OnceLock<bool> = OnceLock::new();
            let ok = *REGISTERED.get_or_init(|| {
                let wc = WNDCLASSW {
                    style: 0,
                    lpfnWndProc: Some(hit_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: module,
                    hIcon: std::ptr::null_mut(),
                    hCursor: std::ptr::null_mut(),
                    // No background: the window paints nothing, the page shows through.
                    hbrBackground: std::ptr::null_mut(),
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: class.as_ptr(),
                };
                RegisterClassW(&wc) != 0
            });
            if !ok {
                return Err("RegisterClassW failed".into());
            }
            let h = CreateWindowExW(0, class.as_ptr(), std::ptr::null(), WS_CHILD | WS_CLIPSIBLINGS, 0, 0, 0, 0, owner, std::ptr::null_mut(), module, std::ptr::null());
            if h.is_null() {
                return Err("CreateWindowExW failed".into());
            }
            let page = window.clone();
            let label = window.label().to_string();
            let hit = Box::new(Hit {
                owner,
                tell: Box::new(move |s: CaptionState| {
                    let _ = page.emit_to(page.label(), EV_CAPTION, s);
                }),
                state: CaptionState::default(),
            });
            SetWindowLongPtrW(h, GWLP_USERDATA, Box::into_raw(hit) as isize);
            registry().lock().map_err(|e| e.to_string())?.insert(label, h as usize);
        }
        Ok(())
    }

    /// Over the page's maximize button, above the page; or hidden.
    pub fn place(label: &str, at: Option<(i32, i32, i32, i32)>) {
        let Some(h) = registry().lock().ok().and_then(|m| m.get(label).copied()) else { return };
        let h = h as HWND;
        // SAFETY: a window this module created and still owns (child windows
        // live as long as their owner, and the registry is only read here).
        unsafe {
            match at {
                Some((x, y, w, ht)) => SetWindowPos(h, HWND_TOP, x, y, w, ht, SWP_NOACTIVATE | SWP_SHOWWINDOW),
                None => SetWindowPos(h, HWND_TOP, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_HIDEWINDOW),
            };
        }
    }

    pub fn system_menu<R: Runtime>(window: &WebviewWindow<R>, at_pointer: bool, scale: f64) {
        let Ok(h) = window.hwnd() else { return };
        let h = h.0 as HWND;
        // SAFETY: the window's own system menu, shown modally on its UI thread
        // and its choice sent back to it as WM_SYSCOMMAND, exactly as a native
        // caption does.
        unsafe {
            let menu = GetSystemMenu(h, 0);
            if menu.is_null() {
                return;
            }
            let resizable = (GetWindowLongW(h, GWL_STYLE) as u32 & WS_THICKFRAME) != 0;
            let s = menu_state(IsZoomed(h) != 0, IsIconic(h) != 0, resizable);
            let set = |cmd: u32, on: bool| {
                EnableMenuItem(menu, cmd, MF_BYCOMMAND | if on { MF_ENABLED } else { MF_GRAYED });
            };
            set(SC_RESTORE, s.restore);
            set(SC_MOVE, s.moves);
            set(SC_SIZE, s.size);
            set(SC_MINIMIZE, s.minimize);
            set(SC_MAXIMIZE, s.maximize);
            SetMenuDefaultItem(menu, SC_CLOSE, 0);
            let mut p = POINT { x: 0, y: 0 };
            if at_pointer {
                GetCursorPos(&mut p);
            } else {
                // Under the title bar's start (its height in the page, 34 px).
                p = POINT { x: 0, y: (34.0 * scale).round() as i32 };
                ClientToScreen(h, &mut p);
            }
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RIGHTBUTTON, p.x, p.y, 0, h, std::ptr::null());
            if cmd != 0 {
                PostMessageW(h, WM_SYSCOMMAND, cmd as WPARAM, 0);
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use tauri::{Runtime, WebviewWindow};
    pub fn install<R: Runtime>(_: &WebviewWindow<R>) -> Result<(), String> {
        Ok(())
    }
    pub fn place(_: &str, _: Option<(i32, i32, i32, i32)>) {}
    pub fn system_menu<R: Runtime>(_: &WebviewWindow<R>, _: bool, _: f64) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hit_window_covers_the_button_exactly_at_every_scale() {
        let max = CssRect { x: 1088.0, y: 0.0, width: 46.0, height: 34.0 };
        assert_eq!(physical(max, 1.0), Some((1088, 0, 46, 34)));
        assert_eq!(physical(max, 1.25), Some((1360, 0, 58, 43)), "125 %: 1360…1417.5 rounds to 1418");
        assert_eq!(physical(max, 1.5), Some((1632, 0, 69, 51)));
        assert_eq!(physical(max, 2.0), Some((2176, 0, 92, 68)));
        // Neighbours meet: the minimize button's right edge is the maximize
        // button's left, whatever the rounding.
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
            let min = CssRect { x: 1042.0, ..max };
            let (l1, _, w1, _) = physical(min, scale).unwrap();
            let (l2, _, _, _) = physical(max, scale).unwrap();
            assert_eq!(l1 + w1, l2, "at {scale}");
        }
    }

    #[test]
    fn no_hit_window_for_a_rectangle_that_is_not_one() {
        let r = CssRect { x: 10.0, y: 0.0, width: 46.0, height: 34.0 };
        assert_eq!(physical(CssRect { width: 0.0, ..r }, 1.0), None);
        assert_eq!(physical(CssRect { height: -1.0, ..r }, 1.0), None);
        assert_eq!(physical(r, 0.0), None);
        assert_eq!(physical(CssRect { x: f64::NAN, ..r }, 1.0), None);
        assert_eq!(physical(r, f64::INFINITY), None);
    }

    #[test]
    fn the_system_menu_offers_what_the_window_can_do_now() {
        let normal = menu_state(false, false, true);
        assert_eq!(normal, MenuState { restore: false, moves: true, size: true, minimize: true, maximize: true });
        let max = menu_state(true, false, true);
        assert_eq!(max, MenuState { restore: true, moves: false, size: false, minimize: true, maximize: false });
        let min = menu_state(false, true, true);
        assert!(min.restore && !min.minimize && !min.size);
        let fixed = menu_state(false, false, false);
        assert!(!fixed.size && !fixed.maximize && fixed.moves);
    }
}
