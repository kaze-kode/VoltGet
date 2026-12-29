// SPDX-License-Identifier: AGPL-3.0-only
//! Windows toast notifications: the native form of a desktop notice.
//!
//! A toast is Windows' own notification. Focus assist, "do not disturb" and
//! quiet hours apply to it, it stays in the notification centre, it appears
//! on the right monitor at the right scale, and Windows reads it aloud to a
//! screen reader. VoltGet shows one whenever Windows knows who VoltGet is,
//! and draws its own notice window (`notice.rs`) only when it does not.
//!
//! # Who VoltGet is, to Windows
//!
//! A toast belongs to an AppUserModelID. For an app that is not packaged,
//! Windows accepts the id only once it has been registered, and the
//! installer registers it: `HKCU\Software\Classes\AppUserModelId\` +
//! [`AUMID`], with the display name and icon Windows shows on the toast
//! (`installer/hooks.nsh`, removed again on uninstall). VoltGet never writes
//! that key itself. A development build, a portable copy or a machine where
//! it was removed has no registration, and uses the notice window instead.
//! It never shows a toast that Windows would drop, or attribute to another
//! app.
//!
//! # What a click does
//!
//! Every toast is `activationType="foreground"`, with the notice's id and the
//! chosen action in its arguments. While VoltGet runs (always, while a toast
//! from it is on screen: it lives in the tray), Windows raises `Activated` on
//! the toast, and the action goes to the main window exactly as the notice
//! window's buttons do (`EV_NOTICE_ACTION`). A click on the toast's body
//! brings VoltGet forward.
//!
//! A toast left in the notification centre after VoltGet has exited could not
//! reach it. That needs a COM activator registered with the installer, which
//! is signing-era packaging work. So VoltGet clears its toasts from the
//! notification centre when it exits, and a toast never outlives a restart
//! of Windows (`ExpiresOnReboot`). History holds only toasts that still work.
//!
//! # One per event
//!
//! A toast's tag is derived from the notice's id, so a second notice for the
//! same event replaces the first rather than stacking. That is the same rule
//! the notice window follows.

use std::sync::Mutex;

use tauri::{AppHandle, Emitter, Runtime};

use crate::notice::{DesktopNotice, EV_NOTICE_ACTION};
use crate::windows::MAIN;

/// VoltGet's AppUserModelID: the bundle identifier, as the installer
/// registers it.
pub const AUMID: &str = "com.voltget.desktop";

/// The registry key the installer writes for [`AUMID`].
pub const AUMID_KEY: &str = r"Software\Classes\AppUserModelId\com.voltget.desktop";

/// The group every VoltGet toast is in, so the history can be addressed.
const GROUP: &str = "voltget";

/// Whether Windows knows VoltGet well enough to show its toasts.
pub fn available() -> bool {
    // Development only: `VOLTGET_DEV_NO_TOAST=1` takes VoltGet's own notice
    // window, as a machine without the registration does, so that path can be
    // checked where an installed VoltGet registered it. Release builds ignore it.
    if cfg!(debug_assertions) && std::env::var_os("VOLTGET_DEV_NO_TOAST").is_some() {
        return false;
    }
    // The installer registers it per machine (HKLM); an earlier per-user
    // install registered it in HKCU. Windows reads either.
    [crate::hkcu::get_string(AUMID_KEY, "DisplayName"), crate::hkcu::get_machine_string(AUMID_KEY, "DisplayName")]
        .into_iter()
        .flatten()
        .any(|name| !name.trim().is_empty())
}

/// The toast XML for a notice. Every text is escaped: a file name is text,
/// never markup.
pub fn xml(notice: &DesktopNotice) -> String {
    let mut out = String::with_capacity(512);
    out.push_str(&format!(
        r#"<toast activationType="foreground" launch="{}">"#,
        escape(&arguments(&notice.id, ""))
    ));
    out.push_str(r#"<visual><binding template="ToastGeneric">"#);
    out.push_str(&format!(r#"<text hint-maxLines="2">{}</text>"#, escape(&notice.title)));
    if !notice.body.is_empty() {
        out.push_str(&format!("<text>{}</text>", escape(&notice.body)));
    }
    if !notice.detail.is_empty() {
        out.push_str(&format!("<text>{}</text>", escape(&notice.detail)));
    }
    out.push_str("</binding></visual>");
    if !notice.actions.is_empty() {
        out.push_str("<actions>");
        // Windows shows at most five buttons; a notice has at most three.
        for a in notice.actions.iter().take(3) {
            out.push_str(&format!(
                r#"<action content="{}" arguments="{}" activationType="foreground"/>"#,
                escape(&a.label),
                escape(&arguments(&notice.id, &a.id))
            ));
        }
        out.push_str("</actions>");
    }
    // Windows' own sound would be the only sound VoltGet makes; the in-app
    // notices make none, so neither does this.
    out.push_str(r#"<audio silent="true"/>"#);
    out.push_str("</toast>");
    out
}

/// A toast's arguments: which notice, and which of its actions (empty for a
/// click on the toast itself).
fn arguments(id: &str, action: &str) -> String {
    format!("id={}&action={}", urlencoding::encode(id), urlencoding::encode(action))
}

/// The notice and action a toast's arguments name.
pub fn parse_arguments(args: &str) -> Option<(String, String)> {
    let mut id = None;
    let mut action = String::new();
    for pair in args.split('&') {
        let (k, v) = pair.split_once('=')?;
        let v = urlencoding::decode(v).ok()?.into_owned();
        match k {
            "id" => id = Some(v),
            "action" => action = v,
            _ => {}
        }
    }
    Some((id?, action))
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// A toast's tag: the same for the same notice id, short enough for Windows
/// (64 characters at most), and not the id itself, which may be long.
pub fn tag_of(id: &str) -> String {
    // FNV-1a: stable across runs and builds, which is all a tag needs.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in id.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("v{h:016x}")
}

/// Where a toast's click goes: an action to the main window, which knows what
/// it means; a click on the body, VoltGet brought forward.
pub fn route<R: Runtime>(app: &AppHandle<R>, args: &str) {
    let Some((id, action)) = parse_arguments(args) else { return };
    if action.is_empty() {
        crate::tray::show_main(app);
        return;
    }
    let _ = app.emit_to(MAIN, EV_NOTICE_ACTION, serde_json::json!({ "id": id, "action": action }));
}

/// The toasts shown in this run, newest last. Windows raises `Activated` on
/// the toast object, so each one is kept alive until it is replaced or
/// VoltGet exits; a notice is a sentence, and a few dozen are nothing.
static SHOWN: Mutex<Vec<(String, SendToast)>> = Mutex::new(Vec::new());
const KEEP: usize = 32;

/// A toast held for its activation handler, and the handler's registration.
///
/// The registration must be removed when VoltGet lets go of the toast:
/// Windows keeps a handler that was never removed registered for good, and
/// each one holds two kernel semaphores and an event in this process
/// (measured, MP3: +2.1 semaphores per toast without `RemoveActivated`, flat
/// with it). One "finished" notice per batch made a long session's handle
/// count climb without end.
struct SendToast(windows::UI::Notifications::ToastNotification, i64);
// SAFETY: ToastNotification is an agile WinRT object (it may be used from any
// thread); here it is only held, and unregistered when dropped.
unsafe impl Send for SendToast {}

impl Drop for SendToast {
    fn drop(&mut self) {
        let _ = self.0.RemoveActivated(self.1);
    }
}

/// Show `notice` as a toast; a click is routed by [`route`].
pub fn show<R: Runtime>(app: &AppHandle<R>, notice: &DesktopNotice) -> windows::core::Result<()> {
    let handle = app.clone();
    post(notice, move |args| route(&handle, &args))
}

/// Show `notice` as a toast, handing a click's arguments to `on_activate`.
pub fn post(notice: &DesktopNotice, on_activate: impl Fn(String) + Send + 'static) -> windows::core::Result<()> {
    use windows::core::{Interface, HSTRING};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastActivatedEventArgs, ToastNotification, ToastNotificationManager};

    init();
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml(notice)))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    let tag = tag_of(&notice.id);
    toast.SetTag(&HSTRING::from(tag.as_str()))?;
    toast.SetGroup(&HSTRING::from(GROUP))?;
    toast.SetExpiresOnReboot(true)?;
    let token = toast.Activated(&TypedEventHandler::<ToastNotification, windows::core::IInspectable>::new(move |_, args| {
        if let Some(args) = args.as_ref() {
            if let Ok(activated) = args.cast::<ToastActivatedEventArgs>() {
                if let Ok(text) = activated.Arguments() {
                    on_activate(text.to_string_lossy());
                }
            }
        }
        Ok(())
    }))?;
    // Held from here, so a toast Windows refuses still gives its handler back.
    let held = SendToast(toast, token);
    ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?.Show(&held.0)?;

    let mut shown = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
    shown.retain(|(t, _)| *t != tag);
    shown.push((tag, held));
    let over = shown.len().saturating_sub(KEEP);
    shown.drain(..over);
    Ok(())
}

/// Take VoltGet's toasts out of the notification centre. At exit: a toast
/// left there would do nothing when clicked.
pub fn clear() {
    use windows::core::HSTRING;
    use windows::UI::Notifications::ToastNotificationManager;
    if !available() {
        return;
    }
    init();
    if let Ok(history) = ToastNotificationManager::History() {
        let _ = history.ClearWithId(&HSTRING::from(AUMID));
    }
    SHOWN.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// WinRT on this thread. Idempotent; a thread already in another apartment
/// keeps it, and the calls here work from either.
fn init() {
    // SAFETY: no arguments beyond the apartment type; the result is ignored
    // because "already initialised" is the common case.
    let _ = unsafe { windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notice::{NoticeAction, NoticeKind};

    fn notice() -> DesktopNotice {
        DesktopNotice {
            id: "done:12".into(),
            title: "Downloaded".into(),
            body: "a <b>&\"quoted\"</b> name.exe".into(),
            detail: String::new(),
            kind: NoticeKind::Success,
            actions: vec![
                NoticeAction { id: "open".into(), label: "Open".into() },
                NoticeAction { id: "openFolder".into(), label: "Open folder".into() },
            ],
            timeout_ms: None,
        }
    }

    #[test]
    fn the_xml_escapes_every_text_and_carries_each_action() {
        let x = xml(&notice());
        assert!(x.contains("a &lt;b&gt;&amp;&quot;quoted&quot;&lt;/b&gt; name.exe"), "{x}");
        assert!(!x.contains("<b>"), "a name is text, never markup: {x}");
        assert!(x.contains(r#"arguments="id=done%3A12&amp;action=open""#), "{x}");
        assert!(x.contains(r#"arguments="id=done%3A12&amp;action=openFolder""#), "{x}");
        assert!(x.contains(r#"launch="id=done%3A12&amp;action=""#), "{x}");
        assert!(x.contains(r#"<audio silent="true"/>"#));
        // And it is XML a parser accepts.
        assert_eq!(x.matches("<toast").count(), 1);
        assert!(x.ends_with("</toast>"));
    }

    #[test]
    fn a_click_names_its_notice_and_action_and_nothing_else() {
        assert_eq!(parse_arguments("id=done%3A12&action=open"), Some(("done:12".into(), "open".into())));
        assert_eq!(parse_arguments("id=clip%3A3&action="), Some(("clip:3".into(), String::new())));
        assert_eq!(parse_arguments("action=open"), None, "no notice, no route");
        assert_eq!(parse_arguments("garbage"), None);
    }

    /// The real thing: a toast shown through Windows, found in the
    /// notification centre under VoltGet's id, and gone after `clear`.
    /// VoltGet's own AppUserModelID is registered for the test if it is not
    /// (and removed again); nothing else is touched. It puts a real toast on
    /// the desktop, so it runs only when asked for.
    #[test]
    #[ignore = "shows a real Windows toast on this desktop; run by hand with --ignored"]
    fn a_real_toast_is_shown_kept_in_history_and_cleared() {
        use windows::core::HSTRING;
        use windows::UI::Notifications::ToastNotificationManager;

        let registered_before = available();
        if !registered_before {
            crate::hkcu::set_string(AUMID_KEY, "DisplayName", "VoltGet").unwrap();
        }
        assert!(available());
        let shown = post(&notice(), |_| {});

        init();
        let tags = || -> Vec<String> {
            let Ok(list) = ToastNotificationManager::History().and_then(|h| h.GetHistoryWithId(&HSTRING::from(AUMID))) else {
                return Vec::new();
            };
            (0..list.Size().unwrap_or(0)).filter_map(|i| list.GetAt(i).ok()).filter_map(|t| t.Tag().ok()).map(|t| t.to_string_lossy()).collect()
        };
        let before_clear = tags();
        clear();
        let after_clear = tags();
        if !registered_before {
            crate::hkcu::delete_tree(AUMID_KEY).unwrap();
        }

        shown.expect("Windows accepted the toast");
        assert!(before_clear.contains(&tag_of("done:12")), "in the notification centre: {before_clear:?}");
        assert!(after_clear.is_empty(), "cleared at exit: {after_clear:?}");
    }

    /// Toasts leave nothing behind: each one's activation handler is removed
    /// when VoltGet lets go of it (replaced, or past [`KEEP`]). Without that,
    /// every toast left two semaphores and an event registered for good:
    /// forty toasts held about 130 more handles. Real toasts, so by hand.
    #[test]
    #[ignore = "shows real Windows toasts on this desktop; run by hand with --ignored"]
    fn many_toasts_hold_a_bounded_number_of_handles() {
        let registered_before = available();
        if !registered_before {
            crate::hkcu::set_string(AUMID_KEY, "DisplayName", "VoltGet").unwrap();
        }
        let handles = || {
            let mut n = 0u32;
            // SAFETY: the current-process pseudo-handle and an out-pointer.
            unsafe { windows_sys::Win32::System::Threading::GetProcessHandleCount(windows_sys::Win32::System::Threading::GetCurrentProcess(), &mut n) };
            n as i64
        };
        let shown = |range: std::ops::Range<usize>, same: bool| {
            for i in range {
                let mut n = notice();
                n.id = if same { "done:same".into() } else { format!("done:{i}") };
                post(&n, |_| {}).expect("Windows accepted the toast");
            }
        };
        // Warm: WinRT's and the notification platform's own setup, a fixed
        // cost (about 75 handles, the same after 20 toasts as after 40), and
        // the list of toasts kept filled. What is measured after it is what
        // each further toast costs.
        shown(0..40, false);
        std::thread::sleep(std::time::Duration::from_secs(3));
        let before = handles();
        shown(40..60, true);
        shown(60..80, false);
        std::thread::sleep(std::time::Duration::from_secs(3));
        let grown = handles() - before;
        clear();
        if !registered_before {
            crate::hkcu::delete_tree(AUMID_KEY).unwrap();
        }
        assert!(grown < 40, "forty toasts held {grown} more handles");
    }

    /// The installer registers the identity toasts need, and the uninstaller
    /// takes it away again, and only it.
    #[test]
    fn the_installer_registers_the_identity_and_the_uninstaller_removes_it() {
        let hooks = include_str!("../installer/hooks.nsh");
        // Per machine (SHCTX is HKLM in a perMachine installer); removed
        // there, and where an earlier per-user build put it.
        let key = format!("SHCTX \"{AUMID_KEY}\"");
        assert!(hooks.contains(&format!("WriteRegStr {key} \"DisplayName\" \"VoltGet\"")), "not registered");
        assert!(hooks.contains(&format!("WriteRegStr {key} \"IconUri\"")), "no icon");
        assert!(hooks.contains(&format!("DeleteRegKey {key}")), "not removed on uninstall");
        assert!(hooks.contains(&format!("DeleteRegKey HKCU \"{AUMID_KEY}\"")), "the per-user one is not removed");
        assert!(!hooks.contains("DeleteRegKey SHCTX \"Software\\Classes\\AppUserModelId\"\n"), "never the parent");
        assert!(!hooks.contains("DeleteRegKey HKCU \"Software\\Classes\\AppUserModelId\"\n"), "never the parent");
        let conf = include_str!("../tauri.conf.json");
        assert!(conf.contains("\"notification-icon.png\""), "the icon it names is installed");
    }

    /// A real uninstall leaves no VoltGet key behind, the install folder
    /// Tauri remembers included (it forgets it only with the app data).
    #[test]
    fn the_uninstaller_forgets_the_install_folder() {
        let hooks = include_str!("../installer/hooks.nsh");
        let post = &hooks[hooks.find("NSIS_HOOK_POSTUNINSTALL").expect("an uninstall hook")..];
        assert!(post.contains(r#"DeleteRegKey SHCTX "Software\VoltGet\VoltGet""#), "the remembered install folder stays behind");
        assert!(post.contains(r#"DeleteRegKey HKCU "Software\VoltGet\VoltGet""#), "an earlier per-user install's folder stays behind");
        // Only after the update-mode exit: an update keeps it.
        let update_exit = post.find("voltget_hooks_done").expect("the update-mode exit");
        assert!(post.find(r#"Software\VoltGet\VoltGet"#).unwrap() > update_exit.min(post.find("UpdateMode").unwrap()));
    }

    #[test]
    fn the_same_event_gets_the_same_short_tag() {
        assert_eq!(tag_of("done:12"), tag_of("done:12"));
        assert_ne!(tag_of("done:12"), tag_of("done:13"));
        assert!(tag_of(&"x".repeat(5000)).len() <= 64);
    }
}
