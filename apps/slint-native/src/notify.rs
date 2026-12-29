// SPDX-License-Identifier: AGPL-3.0-only
//! Notifications (notify/model.ts, notify/useNotifier.ts, the done/failed
//! coalescing of MainWindow.tsx, useClipboardPrompt.ts): a Windows toast when
//! the main window is not in front, an in-window toast when it is, nothing in
//! quiet hours or when the category is turned off.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;
use voltget_clipboard::Candidate;

use crate::app;
use crate::notice::{DesktopNotice, NoticeAction, NoticeKind};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Category {
    Completed,
    Failed,
    Clipboard,
    Extracted,
    ExtractFailed,
    Threat,
    ScanFailed,
    Update,
}

impl Category {
    fn pref(self) -> &'static str {
        match self {
            Category::Completed => "notifyOnDone",
            Category::Failed => "notifyOnFail",
            Category::Clipboard => "notifyOnClipboard",
            Category::Extracted => "notifyOnExtract",
            Category::ExtractFailed => "notifyOnExtractFail",
            Category::Threat => "notifyOnThreat",
            Category::ScanFailed => "notifyOnScanFail",
            Category::Update => "notifyOnUpdate",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Surface {
    InApp,
    Desktop,
    None,
}

/// `inQuietHours` (minutes since midnight; the range may wrap).
pub fn in_quiet_hours(from: i64, to: i64, now: i64) -> bool {
    if from == to {
        return false;
    }
    if from < to {
        now >= from && now < to
    } else {
        now >= from || now < to
    }
}

#[cfg(not(windows))]
fn local_minutes() -> i64 {
    // SAFETY: the current time into a zeroed `tm`, both ours for the call.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    tm.tm_hour as i64 * 60 + tm.tm_min as i64
}

#[cfg(windows)]
fn local_minutes() -> i64 {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: fills a SYSTEMTIME.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    t.wHour as i64 * 60 + t.wMinute as i64
}

/// `surfaceFor`: where a notification of `category` goes now.
pub fn surface_for(category: Category, showing: bool) -> Surface {
    surface_at(&app::prefs(), category, showing, local_minutes())
}

/// Round 98 (O2): the quiet hours in effect, as Options › Notifications shows them: a time never chosen (or
/// stored out of range) is the default the page shows, 22:00 to 07:00 (`DEFAULT_PREFS`, read the same way by
/// the reference's `readPrefs`), not midnight. Read as 0 and 0, the hours were "from == to", so ticking
/// "Quiet hours" silenced nothing until a time was edited, and editing one box alone gave a window from or to
/// midnight instead of the other box's time.
fn quiet_window(p: &serde_json::Map<String, Value>) -> (i64, i64) {
    let at = |k: &str| p.get(k).and_then(Value::as_i64).filter(|m| (0..24 * 60).contains(m)).unwrap_or_else(|| crate::options::default_pref(k).as_i64().unwrap_or(0));
    (at("quietFrom"), at("quietTo"))
}

/// `surface_for` with the preferences and the minute of the day given.
fn surface_at(p: &serde_json::Map<String, Value>, category: Category, showing: bool, now: i64) -> Surface {
    let b = |k: &str, d: bool| p.get(k).and_then(Value::as_bool).unwrap_or(d);
    let wanted = b(category.pref(), true);
    if showing {
        return if wanted || matches!(category, Category::Clipboard | Category::Threat) { Surface::InApp } else { Surface::None };
    }
    if b("quietHours", false) {
        let (from, to) = quiet_window(p);
        if in_quiet_hours(from, to, now) {
            return Surface::None;
        }
    }
    if wanted && b("notifications", true) {
        Surface::Desktop
    } else {
        Surface::None
    }
}

/// `safeName`: no control or direction characters, at most 80 characters
/// with the extension kept.
pub fn safe_name(name: &str) -> String {
    let plain: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(*c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .collect::<String>()
        .trim()
        .to_string();
    if plain.chars().count() <= 80 {
        return plain;
    }
    let ext = plain.rfind('.').filter(|d| *d > 0 && plain.len() - d <= 10).map(|d| plain[d..].to_string()).unwrap_or_default();
    let keep = 80 - ext.chars().count() - 1;
    format!("{}…{}", plain.chars().take(keep).collect::<String>(), ext)
}

type Run = Box<dyn Fn(&str)>;

thread_local! {
    static ROUTES: RefCell<HashMap<String, Run>> = RefCell::new(HashMap::new());
    static FINISHED: RefCell<(Vec<(u64, bool)>, Option<slint::Timer>)> = const { RefCell::new((Vec::new(), None)) };
    static FAILED: RefCell<(Vec<u64>, Option<slint::Timer>)> = const { RefCell::new((Vec::new(), None)) };
    static SOUND_SAID: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Post a notification; `run` gets the action the user picked, in the toast
/// or in the window.
pub fn post(id: String, category: Category, kind: NoticeKind, title: String, body: String, detail: String, actions: Vec<(String, String)>, in_app: Option<String>, run: Run) -> Surface {
    let showing = crate::windows::main_showing();
    let surface = surface_for(category, showing);
    match surface {
        Surface::None => {}
        Surface::InApp => {
            let text = in_app.unwrap_or_else(|| if body.is_empty() { title.clone() } else { format!("{title}: {body}") });
            crate::windows::in_app_toast(text, detail, kind, actions.first().cloned(), {
                let id = id.clone();
                move |a: &str| action(&id, a)
            });
            ROUTES.with(|r| r.borrow_mut().insert(id, run));
        }
        Surface::Desktop => {
            let notice = DesktopNotice {
                id: id.clone(),
                title,
                body,
                detail,
                kind,
                actions: actions.into_iter().map(|(id, label)| NoticeAction { id, label }).collect(),
                timeout_ms: None,
            };
            ROUTES.with(|r| {
                let mut r = r.borrow_mut();
                // Bounded, as MAX_ROUTES in useNotifier.ts.
                if r.len() >= 32 {
                    if let Some(k) = r.keys().next().cloned() {
                        r.remove(&k);
                    }
                }
                r.insert(id, run);
            });
            if crate::toast::available() {
                app::shared().rt.spawn_blocking(move || {
                    if let Err(e) = crate::toast::show(&notice) {
                        tracing::warn!(error = %e, "the toast could not be shown");
                    }
                });
            }
        }
    }
    surface
}

/// A toast's (or the in-window toast's) action.
pub fn action(id: &str, action: &str) {
    if let Some(run) = ROUTES.with(|r| r.borrow_mut().remove(id)) {
        run(action);
    }
}

/// A download finished. `notice`: whether it needs a notification of its own
/// (its completion window is its notice otherwise). Coalesced over 600 ms.
pub fn finished(id: u64, notice: bool) {
    FINISHED.with(|f| {
        let mut f = f.borrow_mut();
        f.0.push((id, notice));
        let t = f.1.get_or_insert_with(slint::Timer::default);
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(600), flush_finished);
    });
}

/// "Play a sound when a download finishes", never set (tauri/native.ts DEFAULT_PREFS; Options shows the same).
pub const SOUND_ON_DONE_DEFAULT: bool = true;

fn flush_finished() {
    let batch = FINISHED.with(|f| std::mem::take(&mut f.borrow_mut().0));
    let t = app::lang();
    // round 98 (O9): never set, it is on, as Options shows it ticked and the reference has it (DEFAULT_PREFS);
    // it read as off, so the box was ticked and no sound played until it was unticked and ticked again
    if app::pref_bool("soundOnDone", SOUND_ON_DONE_DEFAULT) && !crate::chime::play_chime() && !SOUND_SAID.with(|s| s.replace(true)) {
        crate::windows::in_app_toast(t.s("sound.blocked"), String::new(), NoticeKind::Info, None, |_| {});
    }
    let mut ids: Vec<u64> = batch.iter().filter(|(_, n)| *n).map(|(i, _)| *i).collect();
    ids.dedup();
    let main = crate::windows::main();
    if ids.len() == 1 {
        let Some(d) = main.as_ref().and_then(|m| m.download(ids[0])) else { return };
        let name = safe_name(&d.file_name);
        let path = d.destination.clone();
        let open_id = d.id.0;
        let title = t.s(if d.torrent.is_some() { "notify.torrentDone.title" } else { "notify.done.title" });
        post(
            format!("done:{}", d.id.0),
            Category::Completed,
            NoticeKind::Success,
            title,
            name.clone(),
            String::new(),
            vec![("open".into(), t.s("menu.open")), ("openFolder".into(), t.s("menu.openFolder"))],
            Some(t.t("toast.completedOne", &[("name", name.into())])),
            Box::new(move |a| match a {
                "open" => crate::shellops::open_download(open_id),
                "openFolder" => crate::shellops::show_in_folder(&path),
                _ => {}
            }),
        );
    } else if ids.len() > 1 {
        post(
            format!("done:{}", ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",")),
            Category::Completed,
            NoticeKind::Success,
            t.t("toast.completedMany", &[("count", ids.len().into())]),
            String::new(),
            String::new(),
            vec![("show".into(), t.s("toast.showCompleted"))],
            None,
            Box::new(|a| {
                if a == "show" {
                    crate::windows::show_status("completed");
                }
            }),
        );
    }
}

/// A download failed (coalesced as `failures` in MainWindow.tsx).
pub fn failed(id: u64) {
    FAILED.with(|f| {
        let mut f = f.borrow_mut();
        f.0.push(id);
        let t = f.1.get_or_insert_with(slint::Timer::default);
        t.start(slint::TimerMode::SingleShot, Duration::from_millis(600), flush_failed);
    });
}

fn flush_failed() {
    let mut ids = FAILED.with(|f| std::mem::take(&mut f.borrow_mut().0));
    ids.sort_unstable();
    ids.dedup();
    let t = app::lang();
    let Some(main) = crate::windows::main() else { return };
    let items: Vec<_> = ids.iter().filter_map(|i| main.download(*i)).filter(|d| d.state == voltget_app_api::DownloadState::Failed).collect();
    if items.len() == 1 {
        let d = &items[0];
        let name = safe_name(&d.file_name);
        let reason = d.error.as_ref().map(|e| e.message.clone()).unwrap_or_default();
        let id = d.id;
        post(
            format!("fail:{}", d.id.0),
            Category::Failed,
            NoticeKind::Warn,
            t.s("notify.failed.title"),
            name.clone(),
            reason.clone(),
            vec![("retry".into(), t.s("notify.retry")), ("show".into(), t.s("toast.showCompleted"))],
            Some(t.t("toast.failedOne", &[("name", name.into()), ("reason", reason.into())])),
            Box::new(move |a| match a {
                "retry" => {
                    let c = app::core();
                    app::run("retry", async move { c.resume(id).await });
                }
                "show" => crate::windows::show_status("failed"),
                _ => {}
            }),
        );
    } else if items.len() > 1 {
        post(
            format!("fail:{}", items.iter().map(|d| d.id.0.to_string()).collect::<Vec<_>>().join(",")),
            Category::Failed,
            NoticeKind::Warn,
            t.t("notify.failedMany.title", &[("count", items.len().into())]),
            String::new(),
            String::new(),
            vec![("show".into(), t.s("toast.showCompleted"))],
            None,
            Box::new(|a| {
                if a == "show" {
                    crate::windows::show_status("failed");
                }
            }),
        );
    }
}

/// A link (or links) was copied (useClipboardPrompt.ts).
pub fn clipboard(c: Candidate) {
    if c.links.is_empty() {
        return;
    }
    crate::clipboard::remember(&c);
    thread_local! { static N: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }
    let n = N.with(|n| {
        n.set(n.get() + 1);
        n.get()
    });
    let t = app::lang();
    let many = c.links.len() > 1;
    let one = &c.links[0];
    let magnet = crate::clipboard::kind_is_magnet(one.kind);
    let label = safe_name(&one.url);
    let urls: Vec<String> = c.links.iter().map(|l| l.url.clone()).collect();
    let title = if many {
        t.t("clipboard.toast.many", &[("count", c.links.len().into())])
    } else {
        t.s(if magnet { "clipboard.notice.magnet" } else { "clipboard.notice.link" })
    };
    let in_app = if many {
        t.t("clipboard.toast.many", &[("count", c.links.len().into())])
    } else {
        t.t(if magnet { "clipboard.toast.magnet" } else { "clipboard.toast.link" }, &[("name", label.clone().into())])
    };
    post(
        format!("clip:{n}"),
        Category::Clipboard,
        NoticeKind::Info,
        title,
        if many { String::new() } else { label },
        urls.join("\n"),
        vec![("download".into(), t.s("clipboard.download"))],
        Some(in_app),
        Box::new(move |a| {
            if a == "download" {
                if urls.len() > 1 {
                    crate::windows::open_batch_with(urls.clone());
                } else {
                    // openFor: taken here, so Ctrl+N later does not offer the same link a second time; a magnet
                    // link to Add Torrent
                    crate::clipboard::take_recent();
                    match urls.first() {
                        Some(u) if crate::torrent::is_magnet(u) => crate::windows::open_magnet(u.clone()),
                        u => crate::windows::open_add_pasted(u.cloned()),
                    }
                }
            }
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_hours_wrap_midnight() {
        assert!(in_quiet_hours(22 * 60, 7 * 60, 23 * 60));
        assert!(in_quiet_hours(22 * 60, 7 * 60, 60));
        assert!(!in_quiet_hours(22 * 60, 7 * 60, 12 * 60));
        assert!(!in_quiet_hours(300, 300, 300));
    }

    /// Round 98 (O2): Options shows 22:00 to 07:00 for quiet hours never edited; those are the hours kept.
    #[test]
    fn quiet_hours_never_edited_are_the_hours_options_shows() {
        let prefs = |v: Value| v.as_object().cloned().expect("an object");
        let only_ticked = prefs(serde_json::json!({ "quietHours": true }));
        // what the page shows for the two boxes (its `Cx::pref_i64` falls back to the same defaults)
        let shown = (crate::options::default_pref("quietFrom").as_i64().unwrap(), crate::options::default_pref("quietTo").as_i64().unwrap());
        assert_eq!(shown, (22 * 60, 7 * 60));
        assert_eq!(quiet_window(&only_ticked), shown);
        assert_eq!(surface_at(&only_ticked, Category::Completed, false, 23 * 60), Surface::None, "11 PM is inside 22:00-07:00");
        assert_eq!(surface_at(&only_ticked, Category::Completed, false, 3 * 60), Surface::None);
        assert_eq!(surface_at(&only_ticked, Category::Completed, false, 12 * 60), Surface::Desktop, "noon is outside");
        // one box edited: the other keeps the time it shows, not midnight
        let from_edited = prefs(serde_json::json!({ "quietHours": true, "quietFrom": 20 * 60 }));
        assert_eq!(quiet_window(&from_edited), (20 * 60, 7 * 60));
        assert_eq!(surface_at(&from_edited, Category::Completed, false, 8 * 60), Surface::Desktop, "8 AM is after 07:00");
        // a stored value Options would not show (read_prefs drops it) is not used either
        let bad = prefs(serde_json::json!({ "quietHours": true, "quietFrom": 1440, "quietTo": "07:00" }));
        assert_eq!(quiet_window(&bad), shown);
        // both chosen: as chosen; the box unticked: no quiet hours at all
        let chosen = prefs(serde_json::json!({ "quietHours": true, "quietFrom": 60, "quietTo": 120 }));
        assert_eq!(surface_at(&chosen, Category::Completed, false, 90), Surface::None);
        assert_eq!(surface_at(&chosen, Category::Completed, false, 23 * 60), Surface::Desktop);
        assert_eq!(surface_at(&prefs(serde_json::json!({})), Category::Completed, false, 23 * 60), Surface::Desktop);
        // the window in front: its own toast, quiet hours or not
        assert_eq!(surface_at(&only_ticked, Category::Completed, true, 23 * 60), Surface::InApp);
    }

    #[test]
    fn long_names_keep_their_extension() {
        let n = safe_name(&format!("{}.iso", "a".repeat(120)));
        assert!(n.ends_with("….iso") && n.chars().count() == 80, "{n}");
        assert_eq!(safe_name("x\u{202E}y.zip"), "xy.zip");
    }

    /// Round 98 (O9): the sound's box and the sound agree when the setting was never touched.
    #[test]
    fn the_sound_is_on_as_options_shows_it() {
        assert_eq!(crate::options::default_pref("soundOnDone").as_bool(), Some(SOUND_ON_DONE_DEFAULT));
        let src = include_str!("notify.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("app::pref_bool(\"soundOnDone\", SOUND_ON_DONE_DEFAULT)") && !code.contains("app::pref_bool(\"soundOnDone\", false)"));
    }
}
