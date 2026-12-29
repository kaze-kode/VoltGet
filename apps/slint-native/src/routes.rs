// SPDX-License-Identifier: AGPL-3.0-only
//! Where every id that a menu, the toolbar or a key can send goes, and the
//! tests that keep the v1.0.0 rule true: **no
//! visible action may do nothing.** Each id is answered by the main window,
//! opens a window that exists, opens a submenu, or is one of the essential
//! actions still being built (`PENDING`, empty before the release). The
//! advanced windows that v1.0.0 does not have (`HIDDEN`) are offered nowhere.
//! The table is the release gate's data, read by its test (`cfg(test)`); the
//! app itself uses only `HIDDEN`.

/// Ids the main window's `command` (mainwin.rs) answers itself.
#[cfg(test)]
pub const MAIN_IDS: &[&str] = &[
    "add", "batch", "resume", "pause", "stopKeep", "cancel", "pauseAll", "resumeAll", "removeCompleted", "remove", "open", "openFolder",
    "openDownloadFolder", "copyUrl", "copyPath", "showProgress", "selectAll", "find", "refresh", "exit", "toggleToolbar",
    "toggleInspector", "toggleStatusbar", "densityCompact", "themeSystem", "themeLight", "themeDark", "retryNow", "redownload",
    "rescan", "cancelScan", "extract", "stopExtract", "seed", "stopSeeding", "recheck", "moveTop", "moveBottom", "useMetered",
    "removeDelete", "cancelAll", "importUrls", "exportUrls", "supportInfo", "hideToolbar", "sidebar", "toolbar", "inspector",
    "statusbar", "d-normal", "d-compact", "g-custom", "l-custom", "shortcuts", "checkUpdates", "exportDiagnostics", "preview",
    "tags", "refreshAddress", "autosize", "resetColumns", "customize",
];

/// Id families the main window answers by prefix: global and per-download
/// limits, priority, theme, when-done.
#[cfg(test)]
pub const MAIN_PREFIXES: &[&str] = &["g-", "l-", "p-", "theme-", "done-", "col-", "tt-"];

/// Ids `windows::open_tool` opens a window for.
#[cfg(test)]
pub const WINDOWS: &[&str] = &["about", "options", "browser", "cloud", "torrentSettings", "rules", "help", "torrent", "properties"];

/// Id families `windows::open_tool` opens a window for: the Guide at an article.
#[cfg(test)]
pub const WINDOW_PREFIXES: &[&str] = &["help:", "properties:"];

/// Commands answered outside the main window's `command`: the tray's own
/// menu (tray.rs) and Space on the list (mainwin.rs `key`).
#[cfg(test)]
pub const ELSEWHERE: &[&str] = &["showMain", "togglePause"];

/// Commands that only name a submenu; its entries are the actions.
#[cfg(test)]
pub const SUBMENUS: &[&str] = &["setPriority", "setSpeedLimit", "moveToQueue", "setCategory", "exportTo", "setGlobalLimit"];

/// The essential actions not built yet (V1-NATIVE-GUI-PLAN §1, E2–E10, and
/// the main-window gaps this test found: column options, toolbar
/// customizing, export to a cloud destination). Each leaves this list in the
/// commit that builds it; v1.0.0 ships with it empty.
#[cfg(test)]
pub const PENDING: &[&str] = &[];
#[cfg(test)]
pub const PENDING_PREFIXES: &[&str] = &[];

/// The advanced windows v1.0.0 does not have (§2, A1–A8): no menu, toolbar
/// button or key offers them.
pub const HIDDEN: &[&str] = &["queues", "scheduler", "insights", "network", "watches", "rssFeeds", "createTorrent", "securityCenter"];

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Route {
    Main,
    Window,
    Elsewhere,
    Submenu,
    Pending,
    Hidden,
    Nowhere,
}

#[cfg(test)]
fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Where `id` goes. `categories` are the category ids the main window knows
/// (`c<id>` is a category only for those, as `is_category` decides).
#[cfg(test)]
pub fn route(id: &str, categories: &[&str]) -> Route {
    if MAIN_IDS.contains(&id)
        || MAIN_PREFIXES.iter().any(|p| id.starts_with(p))
        || id.strip_prefix('q').is_some_and(digits)
        || id.strip_prefix('x').is_some_and(digits)
        || id.strip_prefix('c').is_some_and(|c| categories.contains(&c))
    {
        Route::Main
    } else if WINDOWS.contains(&id) || WINDOW_PREFIXES.iter().any(|p| id.starts_with(p)) {
        Route::Window
    } else if ELSEWHERE.contains(&id) {
        Route::Elsewhere
    } else if SUBMENUS.contains(&id) {
        Route::Submenu
    } else if PENDING.contains(&id) || PENDING_PREFIXES.iter().any(|p| id.starts_with(p)) {
        Route::Pending
    } else if HIDDEN.contains(&id) {
        Route::Hidden
    } else {
        Route::Nowhere
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::COMMANDS;
    use crate::i18n::I18n;
    use crate::menus::Ctx;
    use crate::MenuEntry;

    const CATEGORIES: &[&str] = &["video", "music"];

    fn ctx(t: &I18n) -> Ctx<'_> {
        Ctx {
            sel: Vec::new(),
            all: Vec::new(),
            queues: vec![("1".into(), "Main".into()), ("2".into(), "Night".into())],
            categories: CATEGORIES.iter().map(|c| (c.to_string(), c.to_string())).collect(),
            destinations: vec![(1, "Drive".into(), "connected".into()), (2, "Box".into(), "auth_required".into()), (3, "S3".into(), "offline".into())],
            global_limit: Some(3 * 1024 * 1024),
            scoped_done: "none".into(),
            columns_hidden: Vec::new(),
            columns_order: crate::columns::default_layout().order,
            columns_no_room: Vec::new(),
            t,
        }
    }

    /// Every menu the main window builds, with every submenu opened.
    fn every_entry(c: &Ctx) -> Vec<(String, MenuEntry)> {
        let mut out = Vec::new();
        let mut todo: Vec<(String, Vec<MenuEntry>)> = (0..6).map(|i| (format!("bar {i}"), c.bar(i))).collect();
        todo.extend([("row".into(), c.row()), ("empty".into(), c.empty()), ("add".into(), c.add_more()), ("toolbar".into(), c.toolbar()), ("speed".into(), c.speed())]);
        let mut opened = std::collections::HashSet::new();
        while let Some((at, entries)) = todo.pop() {
            for e in entries {
                if e.separator {
                    continue;
                }
                if e.submenu {
                    if opened.insert(e.id.to_string()) {
                        todo.push((format!("{at} › {}", e.id), c.sub(&e.id)));
                    }
                    continue;
                }
                out.push((at.clone(), e));
            }
        }
        out
    }

    #[test]
    fn every_command_goes_somewhere() {
        for c in COMMANDS {
            assert_ne!(route(c.id, CATEGORIES), Route::Nowhere, "command {} reaches no handler", c.id);
        }
    }

    #[test]
    fn every_menu_entry_goes_somewhere_and_none_offers_a_hidden_window() {
        let t = I18n::new("en");
        let c = ctx(&t);
        let entries = every_entry(&c);
        assert!(entries.len() > 60, "the walk found only {} entries", entries.len());
        for (at, e) in &entries {
            // A note among the entries: greyed, with nothing to choose.
            if !e.enabled && e.id.is_empty() {
                continue;
            }
            let r = route(&e.id, CATEGORIES);
            assert_ne!(r, Route::Nowhere, "{at}: \"{}\" ({}) reaches no handler", e.text, e.id);
            assert_ne!(r, Route::Hidden, "{at}: \"{}\" offers a window v1.0.0 does not have", e.id);
            assert_ne!(r, Route::Submenu, "{at}: \"{}\" is a submenu's name, not an action", e.id);
        }
    }

    /// Linux: Help offers no update check (the package manager updates VoltGet), and "when done" offers
    /// sleep, hibernate and shut down only once logind said it does them unattended (none asked here).
    #[test]
    fn linux_menus_offer_only_what_the_system_does() {
        let t = I18n::new("en");
        let c = ctx(&t);
        assert_eq!(c.bar(5).iter().any(|e| e.id.as_str() == "checkUpdates"), crate::updater::offered());
        assert!(c.bar(5).iter().any(|e| e.id.as_str() == "about"));
        let done: Vec<String> = c.sub("downloadWhenDone").iter().map(|e| e.id.to_string()).collect();
        if cfg!(target_os = "linux") {
            assert_eq!(done, ["done-none", "done-exit"]);
        } else {
            assert_eq!(done, ["done-none", "done-exit", "done-sleep", "done-hibernate", "done-shutdown"]);
        }
    }

    /// E13: each destination as its connection stands: an export, the way to sign in again, or what is wrong.
    #[test]
    fn export_to_says_how_each_destination_stands() {
        let t = I18n::new("en");
        let c = ctx(&t);
        let e = c.sub("exportTo");
        let got: Vec<(String, String, bool)> = e.iter().map(|x| (x.id.to_string(), x.text.to_string(), x.enabled)).collect();
        assert_eq!(
            got,
            [
                ("x1".to_string(), "Drive".to_string(), true),
                ("cloud".to_string(), "Box — sign in again".to_string(), true),
                ("x3".to_string(), "S3 — Offline".to_string(), true),
            ]
        );
        for (id, ..) in &got {
            assert!(matches!(route(id, CATEGORIES), Route::Main | Route::Window), "{id}");
        }
    }

    /// A-03: a live recording is ended and kept with Stop and Keep, in the Downloads menu and the list's own, next
    /// to Pause; only while the Core records it (`VoltGetCore::stop_capture` refuses anything else), and Pause and
    /// Cancel stay what they are. The list could only pause a recording or throw it away.
    #[test]
    fn stop_and_keep_is_offered_for_a_live_recording_that_runs_and_nothing_else() {
        use voltget_app_api::DownloadSummary;
        let t = I18n::new("en");
        let download = |id: u64, state: &str, retrying: bool, capture: serde_json::Value| -> DownloadSummary {
            serde_json::from_value(serde_json::json!({
                "id": id, "url": "https://example.com/live.m3u8", "file_name": "live.mp4", "destination": "C:\\d\\live.mp4",
                "state": state, "total_bytes": null, "downloaded_bytes": 10, "speed_bps": 0, "eta_seconds": null,
                "created_at_unix": 0, "error": null, "retrying": retrying, "capture": capture,
            }))
            .expect("a download summary")
        };
        let recording = serde_json::json!({ "captured_secs": 12.5, "segments": 3 });
        let ended = serde_json::json!({ "captured_secs": 12.5, "segments": 3, "end": "stopped" });
        // whether the Downloads menu's entry, and the list's, can be chosen; none: not there
        let offered = |cmd: &str, sel: &[&DownloadSummary]| -> (Option<bool>, Option<bool>) {
            let c = Ctx { sel: sel.to_vec(), all: sel.to_vec(), ..ctx(&t) };
            let find = |v: Vec<MenuEntry>| v.iter().find(|e| e.id.as_str() == cmd).map(|e| e.enabled);
            (find(c.bar(2)), find(c.row()))
        };
        for retrying in [false, true] {
            let live = download(4103, "downloading", retrying, recording.clone());
            for cmd in ["stopKeep", "pause", "cancel"] {
                assert_eq!(offered(cmd, &[&live]), (Some(true), Some(true)), "{cmd} on a live recording (retrying {retrying})");
            }
        }
        let live = download(4103, "downloading", false, recording.clone());
        for (what, d) in [
            ("an ordinary download", download(4104, "downloading", false, serde_json::Value::Null)),
            ("a recording only starting again", download(4104, "probing", false, recording.clone())),
            ("a paused recording", download(4104, "paused", false, recording.clone())),
            ("a recording just stopped", download(4104, "downloading", false, ended.clone())),
            ("a recording being finished", download(4104, "verifying", false, ended.clone())),
            ("a finished recording", download(4104, "completed", false, ended.clone())),
        ] {
            assert_eq!(offered("stopKeep", &[&d]), (Some(false), None), "{what}");
        }
        // a Pause under way: the Core is stopping it already
        crate::pausing::ask(4103);
        let pausing = offered("stopKeep", &[&live]);
        crate::pausing::forget(4103);
        assert_eq!(pausing, (Some(false), None), "a recording being paused");
        // next to Pause, in words; of a mixed selection, how many it acts on
        let other = download(4104, "downloading", false, serde_json::Value::Null);
        let one = Ctx { sel: vec![&live], all: vec![&live], ..ctx(&t) };
        let two = Ctx { sel: vec![&live, &other], all: vec![&live, &other], ..ctx(&t) };
        for (menu, counted) in [(one.bar(2), two.bar(2)), (one.row(), two.row())] {
            let at = menu.iter().position(|e| e.id.as_str() == "pause").expect("Pause");
            assert_eq!((menu[at + 1].id.as_str(), menu[at + 1].text.as_str()), ("stopKeep", t.s("progress.stopKeep").as_str()));
            assert!(!menu[at + 1].danger, "it keeps the recording");
            let e = counted.iter().find(|e| e.id.as_str() == "stopKeep").expect("Stop and Keep");
            assert_eq!(e.text.as_str(), t.t("selection.menuPartial", &[("label", t.s("progress.stopKeep").into()), ("count", 1usize.into()), ("total", 2usize.into())]).as_str());
        }
    }

    #[test]
    fn the_toolbar_offers_no_hidden_window() {
        for id in crate::toolbar::offered().map(|i| i.id) {
            let r = route(id, &[]);
            assert!(matches!(r, Route::Main | Route::Window), "toolbar button {id}: {r:?}");
        }
    }

    /// RC2 issue 02: an id that opens an Options page (an alias) is never
    /// what a button on an Options page opens, so no Options button reopens
    /// the page it sits on; Browser Integration is a window of its own.
    #[test]
    fn no_options_button_loops_back_to_options() {
        let win = include_str!("windows.rs").replace("\r\n", "\n");
        let start = win.find("pub fn open_tool(").expect("open_tool");
        let body = &win[start..start + win[start..].find("\n}\n").expect("its end")];
        assert!(body.contains("\"browser\" => crate::browser::open(),"), "the Browser button opens Browser Integration");
        let aliases: Vec<&str> = WINDOWS.iter().copied().filter(|id| body.contains(&format!("\"{id}\" => crate::options::open("))).collect();
        assert!(!aliases.contains(&"browser"));
        let pages = [
            include_str!("options/mod.rs"),
            include_str!("options/pages_auto.rs"),
            include_str!("options/pages_files.rs"),
            include_str!("options/pages_general.rs"),
            include_str!("options/pages_network.rs"),
            include_str!("options/pages_privacy.rs"),
            include_str!("options/pages_services.rs"),
            include_str!("options/pages_sources.rs"),
        ];
        for id in &aliases {
            for src in pages {
                assert!(!src.contains(&format!("open_tool(\"{id}\"")), "an Options button opens \"{id}\", which is Options itself");
            }
        }
        // Options' "Open Browser Integration" goes to that window
        assert!(include_str!("options/pages_sources.rs").contains("\"browser.center\" => crate::windows::open_tool(\"browser\", None)"));
    }

    /// The lists above are what mainwin.rs and windows.rs really match: an id
    /// listed here but gone from the code would pass the walk and do nothing.
    #[test]
    fn the_lists_are_what_the_code_matches() {
        let src = include_str!("mainwin.rs").replace("\r\n", "\n");
        let start = src.find("pub fn command(self: &Rc<Self>, id: &str)").expect("mainwin's command");
        let body = &src[start..start + src[start..].find("\n    }\n").expect("its end")];
        for id in MAIN_IDS {
            assert!(body.contains(&format!("\"{id}\"")), "mainwin's command has no arm for \"{id}\"");
        }
        for p in MAIN_PREFIXES {
            assert!(body.contains(&format!("starts_with(\"{p}\")")), "mainwin's command has no family \"{p}\"");
        }
        let win = include_str!("windows.rs").replace("\r\n", "\n");
        let start = win.find("pub fn open_tool(").expect("open_tool");
        let body = &win[start..start + win[start..].find("\n}\n").expect("its end")];
        for id in WINDOWS {
            assert!(body.contains(&format!("\"{id}\" =>")), "open_tool has no window for \"{id}\"");
        }
        for p in WINDOW_PREFIXES {
            assert!(body.contains(&format!("starts_with(\"{p}\")")), "open_tool has no family \"{p}\"");
        }
        for id in PENDING.iter().chain(HIDDEN) {
            assert!(!body.contains(&format!("\"{id}\" =>")), "\"{id}\" is built: take it off its list");
        }
    }
}
