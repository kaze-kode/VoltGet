// SPDX-License-Identifier: AGPL-3.0-only
//! Desktop notifications on Linux (`toast.rs` is Windows'): the native form
//! of a desktop notice, through the desktop's own notification service
//! (`org.freedesktop.Notifications` on the session bus), which GNOME, KDE and
//! the others all provide. "Do not disturb" applies to it, it stays in the
//! desktop's notification list, and a screen reader reads it.
//!
//! # Who VoltGet is, to the desktop
//!
//! The notification names VoltGet's desktop entry (`com.voltget.desktop`),
//! which the package installs, so the desktop shows VoltGet's name and icon
//! and files the notice under it. VoltGet shows one whenever there is a
//! session bus to ask; when the service does not answer, it says so once in
//! the log and draws its own notice window (`notice.rs`) from then on, as a
//! Windows machine without the toast registration does.
//!
//! # What a click does
//!
//! While VoltGet runs the service tells it which notification was clicked
//! and which of its buttons (`ActionInvoked`), and the action goes to the
//! main window exactly as the notice window's buttons do. A click on the
//! notification itself brings VoltGet forward. A notification left after
//! VoltGet has exited could not reach it, so VoltGet closes its own when it
//! exits ([`clear`]).
//!
//! # One per event
//!
//! A second notice for the same event replaces the first (`replaces_id`)
//! rather than stacking: the same rule the notice window follows.
//!
//! The text is text: where the service draws markup in a body, the body's
//! `&`, `<` and `>` are escaped, so a file name is never markup.
//!
//! # Whose signals are believed
//!
//! Only the notification service's (I3). A signal sent straight to VoltGet
//! arrives whatever the bus's rules say, and zbus does not check a
//! well-known name in a rule, so each signal's sender is compared with the
//! unique name that answered VoltGet's last call to the service; that name
//! is taken again from every answer, so a service that restarted is
//! followed.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use futures_util::StreamExt;
use zbus::zvariant::Value;

use crate::notice::DesktopNotice;

/// VoltGet's desktop entry, and its identity on Windows (`toast.rs`).
pub const AUMID: &str = "com.voltget.desktop";

/// Windows' registration key for [`AUMID`]; `hkcu.rs` names it on every
/// system (there is no registry to read it from here).
pub const AUMID_KEY: &str = r"Software\Classes\AppUserModelId\com.voltget.desktop";

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// The service did not answer: VoltGet's own notice window from now on.
static BROKEN: AtomicBool = AtomicBool::new(false);

/// The bus connection, what the service can do, and the notifications shown
/// in this run: the service's id for each, by the notice's id.
struct Session {
    conn: zbus::Connection,
    markup: bool,
    actions: bool,
}

static SESSION: tokio::sync::OnceCell<Option<Session>> = tokio::sync::OnceCell::const_new();
static SHOWN: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());
const KEEP: usize = 32;

fn shown() -> std::sync::MutexGuard<'static, Vec<(String, u32)>> {
    SHOWN.lock().unwrap_or_else(|e| e.into_inner())
}

/// The unique name of the connection that last answered VoltGet's call to
/// the service (I3).
static OWNER: Mutex<Option<String>> = Mutex::new(None);

/// Remember who answered a call to the service.
fn answered_by(reply: &zbus::Message) {
    let header = reply.header();
    if let Some(sender) = header.sender() {
        *OWNER.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender.as_str().to_owned());
    }
}

/// Whether a signal from `sender` is the service's: it comes from the unique
/// name that answered VoltGet's last call to it.
fn from_owner(owner: Option<&str>, sender: Option<&str>) -> bool {
    matches!((owner, sender), (Some(o), Some(s)) if !o.is_empty() && o == s)
}

/// Whether there is a notification service to ask.
pub fn available() -> bool {
    // Development only, as on Windows: `VOLTGET_DEV_NO_TOAST=1` takes
    // VoltGet's own notice window. Release builds ignore it.
    if cfg!(debug_assertions) && std::env::var_os("VOLTGET_DEV_NO_TOAST").is_some() {
        return false;
    }
    if BROKEN.load(Ordering::Relaxed) {
        return false;
    }
    std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|a| !a.is_empty())
        || std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|d| std::path::Path::new(&d).join("bus").exists())
}

/// A body the service may draw as markup: the three characters that start
/// markup, escaped.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The body under the title: the notice's body and its detail, a line each.
fn body_of(notice: &DesktopNotice, markup: bool) -> String {
    let lines: Vec<&str> = [notice.body.as_str(), notice.detail.as_str()].into_iter().filter(|l| !l.is_empty()).collect();
    let body = lines.join("\n");
    if markup { escape(&body) } else { body }
}

/// The service's action list: a key, then its label, for the notification
/// itself ("default") and each button (at most three, as on Windows).
fn actions_of(notice: &DesktopNotice) -> Vec<String> {
    let mut out = vec!["default".to_string(), String::new()];
    for a in notice.actions.iter().take(3) {
        out.push(a.id.clone());
        out.push(a.label.clone());
    }
    out
}

async fn connect() -> Option<Session> {
    let conn = match zbus::Connection::session().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "no session bus: notices are shown in VoltGet's own window");
            return None;
        }
    };
    let caps: Vec<String> = match conn.call_method(Some(SERVICE), PATH, Some(SERVICE), "GetCapabilities", &()).await {
        Ok(reply) => {
            answered_by(&reply);
            reply.body().deserialize().unwrap_or_default()
        }
        Err(e) => {
            tracing::warn!(error = %e, "no notification service: notices are shown in VoltGet's own window");
            return None;
        }
    };
    let session = Session { markup: caps.iter().any(|c| c == "body-markup"), actions: caps.iter().any(|c| c == "actions"), conn };
    // What was clicked, and what went away, for as long as VoltGet runs.
    let listen = session.conn.clone();
    tokio::spawn(async move {
        let rule = match zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).interface(SERVICE).and_then(|b| b.path(PATH)) {
            Ok(b) => b.build(),
            Err(_) => return,
        };
        let Ok(mut signals) = zbus::MessageStream::for_match_rule(rule, &listen, Some(64)).await else { return };
        while let Some(Ok(msg)) = signals.next().await {
            let header = msg.header();
            let owner = OWNER.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if !from_owner(owner.as_deref(), header.sender().map(|s| s.as_str())) {
                // Not the notification service: another program of this
                // user cannot click VoltGet's notifications (I3).
                tracing::debug!("a notification signal from another sender than the service; ignored");
                continue;
            }
            match header.member().map(|m| m.as_str()) {
                Some("ActionInvoked") => {
                    let Ok((nid, key)) = msg.body().deserialize::<(u32, String)>() else { continue };
                    let Some(id) = shown().iter().find(|(_, n)| *n == nid).map(|(id, _)| id.clone()) else { continue };
                    let _ = slint::invoke_from_event_loop(move || route(&id, &key));
                }
                Some("NotificationClosed") => {
                    if let Ok((nid, _reason)) = msg.body().deserialize::<(u32, u32)>() {
                        shown().retain(|(_, n)| *n != nid);
                    }
                }
                _ => {}
            }
        }
    });
    Some(session)
}

/// Where a click goes: an action to the main window, which knows what it
/// means; a click on the notification itself, VoltGet brought forward.
fn route(id: &str, key: &str) {
    if key.is_empty() || key == "default" {
        crate::windows::show_main();
        return;
    }
    crate::notify::action(id, key);
}

/// Show `notice` as a desktop notification; a click is routed by [`route`].
/// Blocks until the service has answered: called off the UI thread.
pub fn show(notice: &DesktopNotice) -> Result<(), String> {
    let rt = crate::app::shared().rt.clone();
    let notice = notice.clone();
    let done = rt.block_on(async move {
        let Some(session) = SESSION.get_or_init(connect).await else { return Err("no notification service".to_string()) };
        let replaces = shown().iter().find(|(id, _)| *id == notice.id).map(|(_, n)| *n).unwrap_or(0);
        let actions = if session.actions { actions_of(&notice) } else { Vec::new() };
        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
        hints.insert("desktop-entry", Value::from(AUMID));
        // The in-app notices make no sound, so neither does this.
        hints.insert("suppress-sound", Value::from(true));
        let timeout: i32 = notice.timeout_ms.map(|ms| ms.min(i32::MAX as u64) as i32).unwrap_or(-1);
        let args = ("VoltGet", replaces, AUMID, notice.title.as_str(), body_of(&notice, session.markup), actions, hints, timeout);
        let reply = session.conn.call_method(Some(SERVICE), PATH, Some(SERVICE), "Notify", &args).await.map_err(|e| e.to_string())?;
        // A service that restarted has a new unique name: follow it.
        answered_by(&reply);
        let nid: u32 = reply.body().deserialize().map_err(|e| e.to_string())?;
        let mut shown = shown();
        shown.retain(|(id, n)| *id != notice.id && *n != nid);
        shown.push((notice.id.clone(), nid));
        let over = shown.len().saturating_sub(KEEP);
        shown.drain(..over);
        Ok(())
    });
    if done.is_err() {
        // Asked once, said once: the notice window takes over (`available`).
        BROKEN.store(true, Ordering::Relaxed);
    }
    done
}

/// Close VoltGet's notifications. At exit: one left on the desktop would do
/// nothing when clicked.
pub fn clear() {
    let ids: Vec<u32> = shown().drain(..).map(|(_, n)| n).collect();
    if ids.is_empty() {
        return;
    }
    let rt = crate::app::shared().rt.clone();
    let _ = rt.block_on(async move {
        let Some(Some(session)) = SESSION.get() else { return };
        for nid in ids {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), session.conn.call_method(Some(SERVICE), PATH, Some(SERVICE), "CloseNotification", &(nid,))).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notice::{NoticeAction, NoticeKind};

    fn notice() -> DesktopNotice {
        DesktopNotice {
            id: "done:7".into(),
            title: "Download finished".into(),
            body: "a<b>&c.zip".into(),
            detail: "2.1 GB".into(),
            kind: NoticeKind::Success,
            actions: vec![NoticeAction { id: "open".into(), label: "Open".into() }, NoticeAction { id: "show".into(), label: "Show in folder".into() }],
            timeout_ms: None,
        }
    }

    #[test]
    fn a_file_name_is_text_where_the_service_draws_markup() {
        assert_eq!(body_of(&notice(), true), "a&lt;b&gt;&amp;c.zip\n2.1 GB");
        assert_eq!(body_of(&notice(), false), "a<b>&c.zip\n2.1 GB");
        let mut bare = notice();
        bare.detail.clear();
        assert_eq!(body_of(&bare, false), "a<b>&c.zip");
    }

    #[test]
    fn the_actions_are_the_notification_itself_and_at_most_three_buttons() {
        assert_eq!(actions_of(&notice()), vec!["default", "", "open", "Open", "show", "Show in folder"]);
        let mut many = notice();
        many.actions = (0..5).map(|i| NoticeAction { id: format!("a{i}"), label: format!("A{i}") }).collect();
        assert_eq!(actions_of(&many).len(), 2 + 3 * 2);
    }

    /// I3: a click is believed only from the unique name that answered
    /// VoltGet's last call to the service.
    #[test]
    fn only_the_service_can_click_a_notification() {
        assert!(from_owner(Some(":1.20"), Some(":1.20")));
        assert!(!from_owner(Some(":1.20"), Some(":1.99")), "another program of this user");
        assert!(!from_owner(Some(":1.20"), None));
        assert!(!from_owner(None, Some(":1.20")), "before the service answered anything");
        assert!(!from_owner(Some(":1.20"), Some("org.freedesktop.Notifications")));
        assert!(!from_owner(Some(""), Some("")));
    }
}
