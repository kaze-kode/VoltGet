// SPDX-License-Identifier: AGPL-3.0-only
//! The Windows title bar follows VoltGet's theme, not only the system's.
//!
//! Windows draws the title bar, frame and system menu of every VoltGet window
//! (they keep their native chrome: Snap Layouts, the system menu, keyboard
//! and accessibility behaviour all stay Windows'). Left alone, tao paints
//! them dark only when *Windows* is in dark mode, so VoltGet in Dark on a
//! light Windows had a white title bar over a dark window.
//!
//! The rule, [`native_theme`]:
//!
//! * High Contrast on: `None`. Windows' own High Contrast colours draw the
//!   frame; VoltGet never forces dark over them. (tao honours High Contrast
//!   only when no theme is forced, which is why this check is here.)
//! * "system": `None`, and tao follows Windows' setting and its changes.
//! * "dark" (and the retired "green", which was dark): `Dark`.
//! * "light": `Light`.
//!
//! It is applied when a window is built, while still hidden, so a new window
//! never flashes a white title bar ([`crate::windows`], [`crate::notice`] and
//! the main window at setup); to every open window when the preference
//! changes ([`crate::prefs::ui_prefs_set`]); and again when the renderer sees
//! High Contrast turn on or off ([`refresh_native_theme`]). Windows builds
//! without the dark title-bar attribute (before 1809) are left as they are:
//! tao checks the build, and nothing here fails.

use serde_json::{Map, Value};
use tauri::{AppHandle, Manager, Runtime, Theme};

/// The native theme for a stored `theme` preference.
pub fn native_theme(pref: Option<&str>, high_contrast: bool) -> Option<Theme> {
    if high_contrast {
        return None;
    }
    match pref {
        Some("dark") | Some("green") => Some(Theme::Dark),
        Some("light") => Some(Theme::Light),
        _ => None,
    }
}

/// The native theme for the preferences as stored now.
pub fn from_prefs(prefs: &Map<String, Value>) -> Option<Theme> {
    native_theme(prefs.get("theme").and_then(Value::as_str), high_contrast())
}

/// The native theme for this app's stored preferences.
pub fn current<R: Runtime>(app: &AppHandle<R>) -> Option<Theme> {
    match app.try_state::<crate::prefs::AppPrefs>() {
        Some(p) => from_prefs(&p.0.get()),
        None => None,
    }
}

/// Every open VoltGet window, to the theme the preferences now say.
pub fn apply_all<R: Runtime>(app: &AppHandle<R>, theme: Option<Theme>) {
    for window in app.webview_windows().values() {
        if let Err(e) = window.set_theme(theme) {
            tracing::debug!(label = window.label(), error = %e, "could not set the window theme");
        }
    }
}

/// The renderer saw High Contrast change (`forced-colors`): apply the rule
/// again, since a forced theme would otherwise stay over it.
#[tauri::command]
pub fn refresh_native_theme<R: Runtime>(app: AppHandle<R>) {
    apply_all(&app, current(&app));
}

/// Whether Windows High Contrast is on.
#[cfg(windows)]
pub fn high_contrast() -> bool {
    use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETHIGHCONTRAST};
    let mut hc = HIGHCONTRASTW { cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32, dwFlags: 0, lpszDefaultScheme: std::ptr::null_mut() };
    // SAFETY: `hc` is a correctly sized HIGHCONTRASTW, as SPI_GETHIGHCONTRAST
    // requires; the call only writes into it.
    let ok = unsafe { SystemParametersInfoW(SPI_GETHIGHCONTRAST, hc.cbSize, &mut hc as *mut _ as *mut _, 0) };
    ok != 0 && hc.dwFlags & HCF_HIGHCONTRASTON != 0
}

#[cfg(not(windows))]
pub fn high_contrast() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_app_theme_decides_the_title_bar() {
        assert_eq!(native_theme(Some("dark"), false), Some(Theme::Dark));
        assert_eq!(native_theme(Some("light"), false), Some(Theme::Light));
        // The retired green theme was dark.
        assert_eq!(native_theme(Some("green"), false), Some(Theme::Dark));
        // System, unset or unknown: Windows' own setting, followed live.
        assert_eq!(native_theme(Some("system"), false), None);
        assert_eq!(native_theme(None, false), None);
        assert_eq!(native_theme(Some("neon"), false), None);
    }

    #[test]
    fn high_contrast_is_never_overridden() {
        for pref in [Some("dark"), Some("light"), Some("system"), None] {
            assert_eq!(native_theme(pref, true), None, "{pref:?}");
        }
    }

    #[test]
    fn read_from_the_stored_preferences() {
        let prefs = json!({ "theme": "dark", "language": "en" }).as_object().unwrap().clone();
        let want = if high_contrast() { None } else { Some(Theme::Dark) };
        assert_eq!(from_prefs(&prefs), want);
        assert_eq!(from_prefs(&Map::new()), None);
    }
}
