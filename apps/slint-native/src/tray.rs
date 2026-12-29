// SPDX-License-Identifier: AGPL-3.0-only
//! The notification-area icon (tray.rs of the WebView2 shell): its menu,
//! its status dot and tooltip (MainWindow.tsx's tray effect: activity at
//! once, the tooltip's speed at most every 1.5 s), and its commands.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use crate::app;
use crate::brand::{self, Activity};
use crate::VoltTray;

/// The browser's native host starts VoltGet with this: stay in the tray.
pub const FROM_BROWSER: &str = "--from-browser";

const TIP_EVERY: Duration = Duration::from_millis(1500);

struct Tray {
    ui: VoltTray,
    activity: Activity,
    tip: String,
    sent: Instant,
    timer: slint::Timer,
}

thread_local! {
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

pub fn install() {
    let ui = match VoltTray::new() {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(error = %e, "the tray icon could not be created");
            return;
        }
    };
    ui.set_image(brand::badge(Activity::Idle));
    ui.on_command(|c| command(&c));
    TRAY.with(|t| *t.borrow_mut() = Some(Tray { ui, activity: Activity::Idle, tip: String::new(), sent: Instant::now() - TIP_EVERY, timer: slint::Timer::default() }));
    labels(true, false, false);
}

/// The menu's words and states (`set_tray_menu`).
pub fn labels(clipboard_on: bool, can_pause: bool, can_resume: bool) {
    let t = app::lang();
    TRAY.with(|tr| {
        let Some(tr) = &*tr.borrow() else { return };
        let ui = &tr.ui;
        ui.set_l_open(t.s("tray.open").into());
        ui.set_l_add(t.s("menu.addUrl").into());
        ui.set_l_torrent(t.s("menu.addTorrent").into());
        let resume = !can_pause && can_resume;
        ui.set_l_flow(t.s(if resume { "menu.resumeAll" } else { "menu.pauseAll" }).into());
        ui.set_flow_enabled(can_pause || can_resume);
        ui.set_l_clipboard(t.s("tray.clipboard").into());
        ui.set_clipboard_on(clipboard_on);
        ui.set_l_exit(t.s("menu.exit").into());
    });
}

/// The status dot and tooltip (`set_tray_status`).
pub fn status(activity: Activity, tip: String) {
    TRAY.with(|tr| {
        let mut b = tr.borrow_mut();
        let Some(tr) = b.as_mut() else { return };
        if activity != tr.activity {
            tr.activity = activity;
            tr.ui.set_image(brand::badge(activity));
        }
        if tip == tr.tip {
            return;
        }
        tr.tip = tip;
        let wait = TIP_EVERY.saturating_sub(tr.sent.elapsed());
        if wait.is_zero() {
            tr.sent = Instant::now();
            tr.ui.set_tip(tr.tip.clone().into());
        } else if !tr.timer.running() {
            tr.timer.start(slint::TimerMode::SingleShot, wait, || {
                TRAY.with(|tr| {
                    if let Some(tr) = tr.borrow_mut().as_mut() {
                        tr.sent = Instant::now();
                        tr.ui.set_tip(tr.tip.clone().into());
                    }
                })
            });
        }
    });
}

fn command(c: &str) {
    match c {
        "open" => crate::windows::show_main(),
        "add" => crate::windows::open_add(None),
        "torrent" => crate::windows::open_tool("torrent", None),
        "flow" => {
            let flow = TRAY.with(|t| t.borrow().as_ref().map(|t| t.ui.get_l_flow().to_string())).unwrap_or_default();
            let core = app::core();
            if flow == app::lang().s("menu.resumeAll") {
                app::run("resume all", async move { core.resume_all().await.map(|_| ()) });
            } else {
                crate::pausing::pause_all(crate::windows::main().map(|m| m.running_ids()).unwrap_or_default());
            }
        }
        "clipboard" => {
            let on = !app::pref_bool(crate::clipboard::KEY, crate::clipboard::DEFAULT_ENABLED);
            crate::windows::set_pref(crate::clipboard::KEY, on.into());
        }
        "exit" => crate::windows::exit_requested(),
        _ => {}
    }
}

/// The service a Linux notification area runs for StatusNotifierItem icons
/// (what Slint's tray icon is there): KDE Plasma's, and GNOME's only with
/// the AppIndicator extension.
#[cfg(not(windows))]
pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";

/// Whether VoltGet's icon can be seen in the notification area, so that
/// closing or minimizing to it leaves a way back. Windows always has one.
#[cfg(windows)]
pub fn host_available() -> bool {
    true
}

/// Linux: whether the session bus has an owner for [`WATCHER`] right now
/// (asked each time: the extension may be turned on or off while VoltGet
/// runs). Called from the UI thread.
#[cfg(not(windows))]
pub fn host_available() -> bool {
    crate::app::shared().rt.block_on(host_available_async())
}

/// [`host_available`] from a task of the app's runtime.
#[cfg(not(windows))]
pub async fn host_available_async() -> bool {
    let ask = async {
        let conn = zbus::Connection::session().await?;
        let reply = conn.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "NameHasOwner", &(WATCHER,)).await?;
        reply.body().deserialize::<bool>()
    };
    matches!(tokio::time::timeout(Duration::from_millis(800), ask).await, Ok(Ok(true)))
}

pub fn remove() {
    TRAY.with(|t| {
        if let Some(t) = t.borrow_mut().take() {
            let _ = t.ui.hide();
        }
    });
}
