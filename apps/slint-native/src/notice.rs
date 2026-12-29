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
