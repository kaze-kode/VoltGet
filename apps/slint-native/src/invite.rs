// SPDX-License-Identifier: AGPL-3.0-only
//! Tell a Friend (About; Owner Override 04): a new message in the user's
//! own email app, the invitation written and the recipient left empty, for
//! the user to read, change and send — or not. VoltGet sends nothing, reads
//! no contacts and contacts no server.
//!
//! The message opens through the `mailto:` handler Windows has registered
//! (Outlook, classic or new, when it is the user's mail app; whichever app
//! they chose otherwise): no program path, no app-specific link. Without one
//! the window offers the invitation's text to copy instead
//! ([`NO_MAIL_APP`]).

use crate::error::UiError as BridgeError;

/// The invitation, in English wherever a translated one is not written (the
/// owner's copy, word for word).
pub const SUBJECT: &str = "Check out VoltGet \u{2014} a smarter way to download!";
macro_rules! body {
    ($system:literal) => {
        concat!(
            "Hey!\n\n\
I came across VoltGet, a sleek download manager for ",
            $system,
            " that makes it easy to keep downloads organized and under control.\n\n\
Thought you might like it too!\n\n\
Check it out and download it here:\n\
https://voltget.kazekode.com\n\n\
Enjoy!"
        )
    };
}
#[cfg(not(target_os = "linux"))]
pub const BODY: &str = body!("Windows");
/// The same words on Linux, with the name of the system it runs on.
#[cfg(target_os = "linux")]
pub const BODY: &str = body!("Linux");

/// The error kind when no app answers `mailto:`: the window offers to copy.
pub const NO_MAIL_APP: &str = "no_mail_app";

/// A `mailto:` link with no recipient (RFC 6068): every byte that is not
/// unreserved percent-encoded in UTF-8, spaces as `%20` (never `+`, which a
/// mail app would show), and each line break as `%0D%0A`.
pub fn mailto(subject: &str, body: &str) -> String {
    format!("mailto:?subject={}&body={}", encode(subject), encode(&body.replace("\r\n", "\n").replace('\n', "\r\n")))
}

fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The invitation as one text, for the clipboard when there is no mail app.
pub fn text() -> String {
    format!("{SUBJECT}\n\n{BODY}")
}

pub fn invite_text() -> String {
    text()
}

/// Open a new message with the invitation in the user's mail app. Fails with
/// [`NO_MAIL_APP`] when Windows has none for `mailto:`, and never sends.
pub fn invite_compose() -> Result<(), BridgeError> {
    imp::compose(&mailto(SUBJECT, BODY))
}

#[cfg(windows)]
mod imp {
    use super::NO_MAIL_APP;
    use crate::error::UiError as BridgeError;
    use windows_sys::Win32::UI::Shell::{AssocQueryStringW, ShellExecuteW, ASSOCF_NONE, ASSOCSTR_APPID, ASSOCSTR_COMMAND};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Whether Windows has an app for `mailto:`: a desktop one (a command,
    /// classic Outlook's) or a packaged one (an app ID, new Outlook's).
    fn has_mail_app() -> bool {
        let scheme = wide("mailto");
        let verb = wide("open");
        [ASSOCSTR_COMMAND, ASSOCSTR_APPID].into_iter().any(|what| {
            let mut len: u32 = 0;
            // SAFETY: a size query (no output buffer), with NUL-terminated
            // strings that outlive the call.
            let hr = unsafe { AssocQueryStringW(ASSOCF_NONE, what, scheme.as_ptr(), verb.as_ptr(), std::ptr::null_mut(), &mut len) };
            (hr == 0 || hr == 1) && len > 1
        })
    }

    pub fn compose(link: &str) -> Result<(), BridgeError> {
        let none = || BridgeError { kind: NO_MAIL_APP, message: "no app is set up for email".into() };
        if !has_mail_app() {
            return Err(none());
        }
        let op = wide("open");
        let file = wide(link);
        // SAFETY: NUL-terminated strings that outlive the call; no owner window.
        let r = unsafe { ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
        // Above 32 is success; anything else is the handler not answering.
        if r as isize > 32 {
            Ok(())
        } else {
            Err(none())
        }
    }
}

/// Linux: the desktop's own `mailto:` handler, through `xdg-open` from the
/// system's folders (shellops `open_url`, which takes `mailto:` links). What
/// opens it is the desktop's choice; without `xdg-open` there is none.
#[cfg(not(windows))]
mod imp {
    use crate::error::UiError as BridgeError;
    pub fn compose(link: &str) -> Result<(), BridgeError> {
        let none = || BridgeError { kind: super::NO_MAIL_APP, message: "no app is set up for email".into() };
        if crate::shellops::system_program("xdg-open").is_none() || !crate::shellops::shell_safe_address(link) {
            return Err(none());
        }
        crate::shellops::open_url(link);
        Ok(())
    }
}

