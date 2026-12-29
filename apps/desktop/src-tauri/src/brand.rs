// SPDX-License-Identifier: AGPL-3.0-only
//! The VoltGet icon at the size Windows actually draws it.
//!
//! Tauri's default window icon is the first image in `icons/icon.ico`, the
//! 16px one, and Windows stretches it to whatever the tray or a title bar
//! needs: 20px at 125% scaling, 24px at 150%, 32px at 200%. A stretched 16px
//! icon is soft, and the lightning cut is the first thing it loses. Each size
//! here is its own render from `assets/brand/voltget-app-icon.svg`
//! (`scripts/render-icons.js`), hinted for that size, so the small icon is
//! picked rather than scaled.
//!
//! The taskbar and Alt+Tab draw a window's *big* icon, and without one they
//! stretch the small one: the running app showed a 16px icon blown up to
//! 24px on the taskbar. [`apply`] gives every window both, each at the size
//! it is drawn. Explorer and shortcuts read the executable's multi-size icon
//! resource instead, which the ICO already covers.

use tauri::image::Image;
use tauri::{Runtime, WebviewWindow};

/// Every hinted small render the brand pack has, smallest first.
const RENDERS: [(u32, &[u8]); 9] = [
    (16, include_bytes!("../../../../assets/brand/icon-16.png")),
    (20, include_bytes!("../../../../assets/brand/icon-20.png")),
    (24, include_bytes!("../../../../assets/brand/icon-24.png")),
    (30, include_bytes!("../../../../assets/brand/icon-30.png")),
    (32, include_bytes!("../../../../assets/brand/icon-32.png")),
    (36, include_bytes!("../../../../assets/brand/icon-36.png")),
    (40, include_bytes!("../../../../assets/brand/icon-40.png")),
    (48, include_bytes!("../../../../assets/brand/icon-48.png")),
    (64, include_bytes!("../../../../assets/brand/icon-64.png")),
];

/// The render for a slot `px` square: that size if there is one, otherwise
/// the next larger (scaling down loses less than scaling up), otherwise the
/// largest.
fn render_for(px: u32) -> &'static [u8] {
    RENDERS.iter().find(|(size, _)| *size >= px).unwrap_or(&RENDERS[RENDERS.len() - 1]).1
}

/// The small-icon slot at the system's scaling: what the tray and a title bar
/// draw. It is read once; a later change of scaling keeps the size chosen at
/// start-up until VoltGet restarts.
fn small_icon_px() -> u32 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
        // SAFETY: GetSystemMetrics has no preconditions.
        let px = unsafe { GetSystemMetrics(SM_CXSMICON) };
        if px > 0 {
            return px as u32;
        }
    }
    16
}

/// The taskbar's icon slot: half as large again as the small icon, so 24px at
/// 100%, 30 at 125%, 36 at 150%, 48 at 200%.
fn taskbar_icon_px() -> u32 {
    small_icon_px() * 3 / 2
}

/// The icon for the tray and for windows' title bars.
pub fn small_icon() -> Option<Image<'static>> {
    Image::from_bytes(render_for(small_icon_px())).ok().map(|i| i.to_owned())
}

/// Give a window its big icon, the one the taskbar and Alt+Tab draw. The
/// small one is set through Tauri ([`small_icon`]); Tauri has no big one.
pub fn apply<R: Runtime>(window: &WebviewWindow<R>) {
    #[cfg(windows)]
    {
        use std::sync::OnceLock;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateIconFromResourceEx, SendMessageW, ICON_BIG, LR_DEFAULTCOLOR, WM_SETICON,
        };
        // One icon for every window, made once and kept for the life of the
        // process: Windows does not copy an icon handed to WM_SETICON.
        static BIG: OnceLock<usize> = OnceLock::new();
        let icon = *BIG.get_or_init(|| {
            let px = taskbar_icon_px();
            let png = render_for(px);
            // SAFETY: `png` is a complete PNG icon image, which
            // CreateIconFromResourceEx accepts as resource data since Vista;
            // 0x0003_0000 is the icon format version it requires.
            unsafe {
                CreateIconFromResourceEx(png.as_ptr(), png.len() as u32, 1, 0x0003_0000, px as i32, px as i32, LR_DEFAULTCOLOR)
                    as usize
            }
        });
        if icon == 0 {
            return;
        }
        if let Ok(hwnd) = window.hwnd() {
            // SAFETY: a live window handle and an icon handle that outlives it.
            unsafe { SendMessageW(hwnd.0 as _, WM_SETICON, ICON_BIG as usize, icon as isize) };
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_scaling_gets_its_own_render() {
        // The small slot at 100% to 300% scaling (16, 20, 24, 28, 32, 40, 48)
        // and the taskbar's (24, 30, 36, 42, 48); a slot with no render of its
        // own gets the next larger.
        for (slot, want) in [(16, 16), (20, 20), (24, 24), (28, 30), (30, 30), (32, 32), (36, 36), (40, 40), (42, 48), (48, 48), (96, 64)] {
            let img = Image::from_bytes(render_for(slot)).unwrap();
            assert_eq!((img.width(), img.height()), (want, want), "slot {slot}");
        }
    }

    #[test]
    fn every_render_is_the_approved_icon_at_its_size() {
        for (size, bytes) in RENDERS {
            let img = Image::from_bytes(bytes).unwrap();
            assert_eq!((img.width(), img.height()), (size, size));
            let px = img.rgba();
            // The dark field and the yellow symbol, nothing else opaque.
            let opaque = |c: &[u8]| c[3] == 0xFF;
            assert!(px.chunks(4).any(|c| opaque(c) && c[..3] == [0x11, 0x12, 0x14]), "{size}: no dark field");
            assert!(px.chunks(4).any(|c| opaque(c) && c[..3] == [0xFF, 0xD6, 0x0A]), "{size}: no yellow symbol");
        }
    }
}
