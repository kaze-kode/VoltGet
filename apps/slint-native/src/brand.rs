// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's icon at each display scale (brand.rs of the WebView2 shell): the
//! rendered PNGs in assets/brand, for the tray and the windows' title bar and
//! taskbar icons, and the tray's status badge (tray.rs `badge`).

const RENDERS: [(u32, &[u8]); 9] = [
    (16, include_bytes!("../../../assets/brand/icon-16.png")),
    (20, include_bytes!("../../../assets/brand/icon-20.png")),
    (24, include_bytes!("../../../assets/brand/icon-24.png")),
    (30, include_bytes!("../../../assets/brand/icon-30.png")),
    (32, include_bytes!("../../../assets/brand/icon-32.png")),
    (36, include_bytes!("../../../assets/brand/icon-36.png")),
    (40, include_bytes!("../../../assets/brand/icon-40.png")),
    (48, include_bytes!("../../../assets/brand/icon-48.png")),
    (64, include_bytes!("../../../assets/brand/icon-64.png")),
];

fn render_for(px: u32) -> &'static [u8] {
    RENDERS.iter().find(|(size, _)| *size >= px).unwrap_or(&RENDERS[RENDERS.len() - 1]).1
}

/// Linux: the tray's icon size. A StatusNotifierItem host scales what it is
/// given, so one crisp render serves every panel height.
#[cfg(not(windows))]
pub fn small_icon_px() -> u32 {
    32
}

/// Linux: the window's icon, for the taskbar and the window switcher. X11
/// takes it from the window; a Wayland compositor takes it from the desktop
/// entry named by the app id (`app.rs`), and ignores this.
#[cfg(not(windows))]
pub fn apply(window: &slint::winit_030::winit::window::Window) {
    let mut d = png::Decoder::new(std::io::Cursor::new(render_for(64)));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let Ok(mut r) = d.read_info() else { return };
    let Some(size) = r.output_buffer_size() else { return };
    let mut buf = vec![0; size];
    let Ok(info) = r.next_frame(&mut buf) else { return };
    buf.truncate(info.buffer_size());
    if info.color_type != png::ColorType::Rgba {
        return;
    }
    if let Ok(icon) = slint::winit_030::winit::window::Icon::from_rgba(buf, info.width, info.height) {
        window.set_window_icon(Some(icon));
    }
}

/// Windows' small-icon size at this scaling (16 at 100 %, 20 at 125 %…).
#[cfg(windows)]
pub fn small_icon_px() -> u32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
    // SAFETY: no preconditions.
    let px = unsafe { GetSystemMetrics(SM_CXSMICON) };
    if px > 0 {
        px as u32
    } else {
        16
    }
}

/// The small icon, decoded: (rgba, width, height).
pub fn small_rgba() -> Option<(Vec<u8>, u32, u32)> {
    let mut d = png::Decoder::new(std::io::Cursor::new(render_for(small_icon_px())));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut r = d.read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()?];
    let info = r.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    if info.color_type != png::ColorType::Rgba {
        return None;
    }
    Some((buf, info.width, info.height))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Activity {
    Idle,
    Active,
    Paused,
    Attention,
}

/// The tray icon with its status dot (tray.rs `badge`).
pub fn badge(activity: Activity) -> slint::Image {
    let Some((mut rgba, w, h)) = small_rgba() else { return slint::Image::default() };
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
                let px = if dist > inner { [0x11, 0x12, 0x14] } else { [r, g, b] };
                rgba[i..i + 4].copy_from_slice(&[px[0], px[1], px[2], 0xFF]);
            }
        }
    }
    let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&rgba, w, h);
    slint::Image::from_rgba8(buf)
}

/// The taskbar (big) and title-bar (small) icons of a window, at this scaling.
#[cfg(windows)]
pub fn apply(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconFromResourceEx, SendMessageW, ICON_BIG, ICON_SMALL, LR_DEFAULTCOLOR, WM_SETICON};
    let small = small_icon_px();
    for (kind, px) in [(ICON_SMALL, small), (ICON_BIG, small * 3 / 2)] {
        let png = render_for(px);
        // SAFETY: a PNG icon resource from our own bytes; the handle is kept
        // for the process's life (windows share it).
        unsafe {
            let icon = CreateIconFromResourceEx(png.as_ptr(), png.len() as u32, 1, 0x0003_0000, px as i32, px as i32, LR_DEFAULTCOLOR);
            if !icon.is_null() {
                SendMessageW(hwnd, WM_SETICON, kind as usize, icon as isize);
            }
        }
    }
}
