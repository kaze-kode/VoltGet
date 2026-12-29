// SPDX-License-Identifier: AGPL-3.0-only
//! General, Notifications and Downloads (OptionsPanels.tsx: GeneralPanel,
//! StartupSection, UpdatesSection, InterfaceSection, NotificationsPanel,
//! DownloadsPanel, RestorePrefs).

use std::rc::Rc;

use serde_json::Value;

use super::build::*;
use super::{after, default_pref, on, Ask, Ctl, Cx, Put, J};
use crate::app;

pub fn load(_c: &Rc<Ctl>, put: &Put) {
    // asked of Windows each time the page opens: an entry turned off in
    // Task Manager shows as off here
    app::spawn(async { serde_json::to_value(crate::autostart::autostart_get().await).unwrap_or_default() }, put("autostart"));
    // Linux: whether a notification area shows VoltGet's icon (the Window section says when it does not)
    #[cfg(not(windows))]
    app::spawn(async { Value::Bool(crate::tray::host_available_async().await) }, put("trayHost"));
    // the updater's own record: whether it looks by itself, when it last did
    let file = app::shared().data_dir.join("state").join("updater.json");
    let v = std::fs::read(file).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).unwrap_or(Value::Null);
    put("updater")(v);
}

/// `RestorePrefs`: the page's own preferences, by key and the name the list says.
const RESTORE_GENERAL: &[(&str, &str)] = &[
    ("theme", "menu.theme"),
    ("density", "menu.density"),
    ("detailLevel", "options.general.detail"),
    ("closeAction", "options.general.closeAction"),
    ("minimizeToTray", "options.general.minimizeToTray"),
];
const RESTORE_NOTIFICATIONS: &[(&str, &str)] = &[
    ("notifications", "options.notifications.enabled"),
    ("quietHours", "options.notifications.quiet"),
    ("quietFrom", "options.notifications.quietFrom"),
    ("quietTo", "options.notifications.quietTo"),
    ("notifyOnDone", "options.notifications.done"),
    ("notifyOnFail", "options.notifications.fail"),
    ("notifyOnClipboard", "options.notifications.clipboard"),
    ("notifyOnExtract", "options.notifications.extract"),
    ("notifyOnExtractFail", "options.notifications.extractFail"),
    ("notifyOnThreat", "options.notifications.threat"),
    ("notifyOnScanFail", "options.notifications.scanFailed"),
    ("notifyOnUpdate", "options.notifications.update"),
];
const RESTORE_DOWNLOADS: &[(&str, &str)] = &[
    ("keepAwake", "options.downloads.keepAwake"),
    ("wakeForSchedule", "options.downloads.wakeForSchedule"),
    ("showProgressWindow", "options.downloads.showProgress"),
    ("showCompletionWindow", "options.downloads.showCompletion"),
    ("completionClose", "options.downloads.completionClose"),
    ("completionCloseSeconds", "options.downloads.completionSeconds"),
    ("soundOnDone", "options.general.sound"),
];

fn restore_keys(page: &str) -> &'static [(&'static str, &'static str)] {
    match page {
        "general" => RESTORE_GENERAL,
        "notifications" => RESTORE_NOTIFICATIONS,
        _ => RESTORE_DOWNLOADS,
    }
}

/// The keys that differ from their default: nothing changes that is already at it.
fn changed_prefs(page: &str) -> Vec<(&'static str, &'static str)> {
    let prefs = super::read_prefs(app::prefs());
    restore_keys(page).iter().copied().filter(|(k, _)| prefs.get(*k).is_some_and(|v| *v != default_pref(k))).collect()
}

/// `.restore-defaults`: 8 px more than the page's gap, a small ghost button.
fn restore_prefs(p: &mut Page, cx: &Cx) {
    let none = changed_prefs(cx.page).is_empty();
    p.block(8.0).line(vec![button(&format!("restore:{}", cx.page), &cx.s("options.restore")).ghost().small().on(!none).help(&if none { cx.s("options.atDefaults") } else { String::new() })], 0);
}

pub fn general(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    p.section(&t.s("options.general.language"), &t.s("options.general.languageHelp"));
    let mut langs = vec![t.s("options.general.systemLanguage")];
    langs.extend(crate::i18n::SUPPORTED.iter().map(|l| crate::i18n::native_name(l).to_string()));
    let lang = cx.pref_str("language");
    let cur = crate::i18n::SUPPORTED.iter().position(|l| *l == lang).map(|i| i + 1).unwrap_or(0);
    p.field(&t.s("options.general.language"), vec![select("language", &t.s("options.general.language"), langs, cur)], "", "");

    p.section(&t.s("options.general.detail"), &t.s("options.general.detailHelp"));
    let lv = cx.pref_str("detailLevel");
    for (i, l) in ["simple", "advanced", "expert"].iter().enumerate() {
        if i > 0 {
            p.g(2.0);
        }
        p.radio_bold(&format!("level:{l}"), &t.s(&format!("level.{l}")), &t.s(&format!("level.{l}.help")), lv == *l);
    }

    p.section(&t.s("options.general.appearance"), &t.s("options.general.appearanceAlso"));
    let theme = match cx.pref_str("theme").as_str() {
        "light" => 1,
        "dark" | "green" => 2,
        _ => 0,
    };
    p.field(&t.s("menu.theme"), vec![select("theme", &t.s("menu.theme"), vec![t.s("theme.system"), t.s("theme.light"), t.s("theme.dark")], theme)], "", "");
    let compact = cx.pref_str("density") == "compact";
    p.field(&t.s("menu.density"), vec![select("density", &t.s("menu.density"), vec![t.s("menu.densityComfortable"), t.s("menu.densityCompact")], compact as usize)], "", "");

    p.section(&t.s("options.general.window"), &t.s("options.general.windowHelp"));
    let exit = cx.pref_str("closeAction") == "exit";
    p.legend(&t.s("options.general.closeAction"));
    p.g(0.0).radio("close:tray", &t.s("options.general.closeToTray"), !exit, true);
    p.g(2.0).radio("close:exit", &t.s("options.general.closeExits"), exit, true);
    p.check("pref:minimizeToTray", &t.s("options.general.minimizeToTray"), &t.s("options.general.minimizeToTrayHelp"), cx.pref_bool("minimizeToTray"), true);
    // Linux: with no notification area to show VoltGet's icon, both act as an ordinary close and minimize
    if cx.data("trayHost").and_then(Value::as_bool) == Some(false) {
        p.help(&t.s("options.general.trayUnavailable"));
    }

    // StartupSection: Windows says whether it is on; a copy that may not register itself says why
    p.section(&t.s("options.general.startup"), "");
    let st = cx.data("autostart");
    let on_ = st.is_some_and(|s| s.bo("enabled") && !s.bo("blocked"));
    let available = st.is_some_and(|s| s.bo("available"));
    let can = st.is_some() && !cx.busy && (available || st.is_some_and(|s| s.bo("enabled")));
    let mut lines = Vec::new();
    if st.is_some() && !available {
        lines.push(t.s("options.general.autostartUnavailable"));
    }
    if st.is_some_and(|s| s.bo("blocked")) {
        lines.push(t.s("options.general.autostartBlocked"));
    }
    p.check2("autostart", &t.s("options.general.autostart"), &t.s("options.general.autostartHelp"), (&lines.join("\n"), 2), on_, can);
    p.check("pref:startMinimized", &t.s("options.general.autostartMinimized"), &t.s("options.general.autostartMinimizedHelp"), cx.pref_bool("startMinimized"), on_).indent(26.0);

    // UpdatesSection: the four choices, the version, when it last looked. Not where something else
    // updates this copy (updater.rs `offered`).
    if crate::updater::offered() {
        updates_section(p, cx);
    }

    // InterfaceSection
    p.section(&t.s("options.advanced.layout"), &t.s("options.advanced.layoutHelp"));
    p.actions_start(vec![button("resetColumns", &t.s("menu.resetColumns")), button("resetToolbar", &t.s("options.interface.resetToolbar"))]);

    restore_prefs(p, cx);
}

/// The four choices, as the updater stores them, in the order shown.
const UPDATE_MODES: [(&str, &str); 4] = [
    ("automatic", "options.updates.mode.automatic"),
    ("download", "options.updates.mode.download"),
    ("notify", "options.updates.mode.notify"),
    ("manual", "options.updates.mode.manual"),
];

/// The stored choice; from before there were four, the old box.
fn update_mode(rec: Option<&Value>) -> String {
    match rec.and_then(|u| u.at("mode").as_str()) {
        Some(m) => m.to_string(),
        None if rec.and_then(|u| u.at("auto_check").as_bool()) == Some(false) => "manual".into(),
        None => "notify".into(),
    }
}

fn updates_section(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    p.section(&t.s("options.updates.title"), "");
    let configured = crate::updater::config(&app::shared().version).source.is_some();
    let up = cx.data("updater");
    let mode = update_mode(up);
    p.p_field_help(&t.s("options.updates.modeHelp"));
    for (id, name) in UPDATE_MODES {
        p.radio(&format!("updateMode:{id}"), &t.s(name), id == mode, configured && !cx.busy);
    }
    p.field(&t.s("options.updates.current"), vec![text(product_version(&app::shared().version)).ltr()], "", "");
    let last = up.and_then(|u| u.at("last_check_unix").as_i64()).filter(|s| *s > 0);
    let last = match last {
        Some(s) => crate::dates::date_time(s * 1000, cx.t.locale),
        None => t.s("options.updates.never"),
    };
    p.field(&t.s("options.updates.lastChecked"), vec![text(last)], "", "");
    // UpdateCheck: the button, and the line saying where it stands (8 px above)
    let mut row = vec![button("updateCheck", &t.s("update.check")).on(configured && !cx.busy)];
    if !configured {
        row.push(text(t.s("update.notConfigured")).tone(1).gap(8.0));
    }
    p.g(STACK + 8.0).line(row, 0);
}

/// `productVersion` (app/version.ts): "1.0.0" reads "1.0".
fn product_version(v: &str) -> String {
    let parts: Vec<&str> = v.trim().splitn(3, '.').collect();
    if parts.len() == 3 && parts[2] == "0" { format!("{}.{}", parts[0], parts[1]) } else { v.trim().to_string() }
}

pub fn notifications(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    p.section(&t.s("options.notifications.desktop"), "");
    let shown = cx.pref_bool("notifications");
    let quiet = cx.pref_bool("quietHours");
    p.check("pref:notifications", &t.s("options.notifications.enabled"), &t.s("options.notifications.enabledHelp"), shown, true);
    p.check("pref:quietHours", &t.s("options.notifications.quiet"), &t.s("options.notifications.quietHelp"), quiet, shown);
    // .field-inline: label, box, label, box; each box a full line (8 px apart)
    let times = shown && quiet;
    for (i, (k, label)) in [("quietFrom", "options.notifications.quietFrom"), ("quietTo", "options.notifications.quietTo")].iter().enumerate() {
        // in the Windows locale, as Chromium's time box, not the page's language
        let saved = crate::dates::time_of_day(cx.pref_i64(k), &crate::dates::os_locale());
        p.g(if i == 0 { STACK } else { 8.0 } + 4.9).para(&t.s(label), 1, false);
        p.g(8.0 + 4.9 - 4.9).line(vec![input(k, &t.s(label), &cx.draft(k, &saved)).ltr().on(times)], 2);
    }
    p.p_field_help(&t.s("options.notifications.quietTimesHelp"));

    p.section(&t.s("options.notifications.events"), &t.s("options.notifications.eventsHelp"));
    for (k, label, help) in [
        ("notifyOnDone", "options.notifications.done", "options.notifications.doneHelp"),
        ("notifyOnFail", "options.notifications.fail", ""),
        ("notifyOnClipboard", "options.notifications.clipboard", ""),
        ("notifyOnExtract", "options.notifications.extract", ""),
        ("notifyOnExtractFail", "options.notifications.extractFail", ""),
        ("notifyOnThreat", "options.notifications.threat", ""),
        ("notifyOnScanFail", "options.notifications.scanFailed", ""),
        ("notifyOnUpdate", "options.notifications.update", ""),
    ]
    .into_iter()
    // no updates to announce where VoltGet does not update itself (Linux: the package manager does)
    .filter(|(k, _, _)| *k != "notifyOnUpdate" || crate::updater::offered())
    {
        p.check(&format!("pref:{k}"), &t.s(label), &if help.is_empty() { String::new() } else { t.s(help) }, cx.pref_bool(k), true);
    }
    restore_prefs(p, cx);
}

/// Seconds a completion window may stay (COMPLETION_CLOSE_CHOICES).
const CLOSE_CHOICES: [i64; 6] = [3, 5, 10, 15, 30, 60];

pub fn downloads(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    p.section(&t.s("options.downloads.folder"), &t.s("options.downloads.folderHelp"));
    let saved = cx.s.st("download_dir");
    let default_dir = cx.snap.st("default_download_dir");
    p.field(
        &t.s("options.downloads.folder"),
        vec![
            input("g:dir", &t.s("options.downloads.folder"), &cx.draft("g:dir", saved)).ltr().placeholder(default_dir),
            button("browseDir", &t.s("common.browse")).icon("folder-open").on(!cx.busy).gap(8.0),
        ],
        &t.s("options.downloads.folderChange"),
        &cx.err("g:dir"),
    );
    let organised = cx.s.bo("category_folders");
    p.check("categoryFolders", &t.s("options.downloads.categoryFolders"), &t.s(if organised { "options.downloads.categoryFoldersOn" } else { "options.downloads.categoryFoldersOff" }), organised, !cx.busy);
    p.help(&t.s("options.downloads.duplicatesHelp"));

    p.section(&t.s("options.downloads.power"), "");
    p.check("pref:keepAwake", &t.s("options.downloads.keepAwake"), &t.s("options.downloads.keepAwakeHelp"), cx.pref_bool("keepAwake"), true);
    // Linux: no wake timer (automation.rs `WAKE_TIMER`)
    if crate::automation::WAKE_TIMER {
        p.check("pref:wakeForSchedule", &t.s("options.downloads.wakeForSchedule"), &t.s("options.downloads.wakeHelp"), cx.pref_bool("wakeForSchedule"), true);
    }

    p.section(&t.s("options.downloads.windows"), "");
    let completion = cx.pref_bool("showCompletionWindow");
    p.check("pref:showProgressWindow", &t.s("options.downloads.showProgress"), &t.s("options.downloads.showProgressHelp"), cx.pref_bool("showProgressWindow"), true);
    p.check("pref:showCompletionWindow", &t.s("options.downloads.showCompletion"), &t.s("options.downloads.showCompletionHelp"), completion, true);
    // fieldset.radio-group.indent, disabled with the completion window
    let auto = cx.pref_str("completionClose") == "auto";
    p.legend(&t.s("options.downloads.completionClose")).indent(26.0);
    p.g(0.0).help(&t.s("options.downloads.completionCloseHelp")).indent(26.0);
    p.g(2.0).radio("completionClose:stay", &t.s("options.downloads.completionStay"), !auto, completion).indent(26.0);
    let secs = cx.pref_i64("completionCloseSeconds");
    let cur = CLOSE_CHOICES.iter().position(|n| *n == secs).unwrap_or(1);
    p.g(2.0)
        .check_inline(
            "completionClose:auto",
            true,
            auto,
            completion,
            spaced(
                vec![
                    text(t.s("options.downloads.completionAutoBefore")),
                    select("completionCloseSeconds", &t.s("options.downloads.completionSeconds"), CLOSE_CHOICES.iter().map(|n| n.to_string()).collect(), cur).narrow().on(completion && auto),
                    text(t.s("options.downloads.completionAutoAfter")),
                ],
                8.0,
            ),
        )
        .named(&format!("{} {} {}", t.s("options.downloads.completionAutoBefore"), t.num(CLOSE_CHOICES[cur] as f64, 0), t.s("options.downloads.completionAutoAfter")))
        .indent(26.0);
    p.check("pref:soundOnDone", &t.s("options.general.sound"), &t.s("options.general.soundHelp"), cx.pref_bool("soundOnDone"), true);
    restore_prefs(p, cx);
}

/// The seconds to store when automatic closing is chosen: those the list shows, when the stored
/// preferences hold none the list would show (none at all, or one out of its range).
pub(super) fn seconds_to_store(raw: &serde_json::Map<String, Value>) -> Option<Value> {
    if super::read_prefs(raw.clone()).contains_key("completionCloseSeconds") {
        return None;
    }
    Some(default_pref("completionCloseSeconds"))
}

/// The download folder holds a typed draft (GUI-073, GUI-074).
pub fn dirty(cx: &Cx) -> bool {
    cx.st.drafts.get("g:dir").is_some_and(|d| d != cx.s.st("download_dir"))
}

/// Store the folder; a refusal is said at the field, which shows the stored one again (GUI-080).
fn commit_dir(c: &Rc<Ctl>, v: String) {
    let core = app::core();
    let dir = Some(v.trim().to_string()).filter(|s| !s.is_empty());
    c.field_run("g:dir", async move { core.set_download_dir(dir).await.map_err(Into::into) }, |c, r| {
        // saved: the snapshot shows it; refused: the stored folder again
        let _ = r;
        c.st.borrow_mut().drafts.remove("g:dir");
    });
}

pub fn act(c: &Rc<Ctl>, id: &str, v: &str) -> bool {
    let core = app::core();
    if let Some(k) = id.strip_prefix("pref:") {
        c.set_pref(k, on(v).into());
        return true;
    }
    if let Some(l) = id.strip_prefix("level:") {
        c.set_pref("detailLevel", l.into());
        return true;
    }
    if let Some(a) = id.strip_prefix("close:") {
        c.set_pref("closeAction", a.into());
        return true;
    }
    if let Some(a) = id.strip_prefix("completionClose:") {
        // round 98 (O13): "Close automatically after [5] seconds" chosen with no number ever picked: the
        // number the list shows is stored with the choice, so the 5 shown is the 5 used (the completion
        // window reads the stored number, and took 10 when there was none)
        if a == "auto" {
            if let Some(secs) = seconds_to_store(&app::prefs()) {
                crate::windows::set_pref("completionCloseSeconds", secs);
            }
        }
        c.set_pref("completionClose", a.into());
        return true;
    }
    if let Some(page) = id.strip_prefix("restore:") {
        if !matches!(page, "general" | "notifications" | "downloads") {
            return false;
        }
        let t = app::lang();
        let changed = changed_prefs(page);
        if changed.is_empty() {
            return true;
        }
        let list = changed.iter().map(|(_, n)| t.s(n)).collect::<Vec<_>>().join(", ");
        let me = Rc::downgrade(c);
        c.ask(
            Ask { title: t.s("options.restoreTitle"), body: t.t("options.restoreBody", &[("list", list.into())]), tone: 1, buttons: vec![(t.s("common.cancel"), 0), (t.s("options.restore"), 1)], cancel: 0, ..Default::default() },
            Box::new(move |i| {
                let Some(c) = me.upgrade() else { return };
                if i != 1 {
                    return;
                }
                for (k, _) in &changed {
                    crate::windows::set_pref(k, default_pref(k));
                }
                c.toast(app::lang().s("options.restored"), 0);
                c.refresh();
            }),
        );
        return true;
    }
    match id {
        "language" => {
            let i: usize = v.parse().unwrap_or(0);
            c.set_pref("language", (if i == 0 { "system" } else { crate::i18n::SUPPORTED[i - 1] }).into());
        }
        "theme" => c.set_pref("theme", (["system", "light", "dark"][v.parse::<usize>().unwrap_or(0).min(2)]).into()),
        "density" => c.set_pref("density", (if v == "1" { "compact" } else { "normal" }).into()),
        "completionCloseSeconds" => {
            let i: usize = v.parse().unwrap_or(1);
            c.set_pref("completionCloseSeconds", CLOSE_CHOICES[i.min(CLOSE_CHOICES.len() - 1)].into());
        }
        "autostart" => {
            let want = on(v);
            c.run(async move { crate::autostart::autostart_set(want).await }, |c, s| {
                c.data.borrow_mut().insert("autostart", serde_json::to_value(s).unwrap_or_default());
            });
        }
        // round 97 (G11): where the updater is set up (both are disabled where it is not), Check asks it
        // as Help › Check for Updates does and the box turns its own checks on or off; they only logged
        "updateCheck" => crate::tools::check_updates(),
        _ if id.starts_with("updateMode:") => {
            let want = &id["updateMode:".len()..];
            let Ok(mode) = serde_json::from_value(Value::String(want.into())) else { return false };
            crate::updater::set_mode(mode);
            {
                let mut data = c.data.borrow_mut();
                let rec = data.entry("updater").or_insert(Value::Null);
                if !rec.is_object() {
                    *rec = serde_json::json!({});
                }
                rec["mode"] = want.into();
            }
            // round 98 (O12): the page shows what was just chosen
            c.refresh();
        }
        // round 97 (G3): the main window resets its list's columns and its toolbar, then this says so;
        // before, it only said so
        "resetColumns" | "resetToolbar" => {
            if let Some(m) = crate::windows::main() {
                m.command(id);
            }
            c.toast(app::lang().s(if id == "resetColumns" { "options.interface.columnsReset" } else { "options.interface.toolbarReset" }), 0);
        }
        "quietFrom" | "quietTo" => {
            if let Some(text) = after(v, "blur:").or_else(|| after(v, "accept:")) {
                // round 98 (O7): read as the box writes it, in the Windows regional format it is shown in
                if let Some(m) = super::read_time(text, &crate::dates::os_locale()) {
                    c.st.borrow_mut().drafts.remove(id);
                    c.set_pref(id, m.into());
                } else {
                    // what is not a time is dropped, as a time box keeps its last good value
                    c.st.borrow_mut().drafts.remove(id);
                    c.refresh();
                }
            } else if after(v, "edit:").is_none() {
                return false;
            }
        }
        "g:dir" => {
            // committed when the field loses focus, as the reference (onBlur): Enter does nothing there
            if let Some(text) = after(v, "blur:") {
                let saved = c.snap.borrow().at("settings/download_dir").as_str().unwrap_or("").to_string();
                if text != saved && c.st.borrow().drafts.contains_key("g:dir") {
                    commit_dir(c, text.to_string());
                }
            } else if after(v, "edit:").is_none() {
                return false;
            }
        }
        "browseDir" => {
            let start = {
                let st = c.st.borrow();
                let snap = c.snap.borrow();
                st.drafts.get("g:dir").cloned().filter(|s| !s.is_empty()).unwrap_or_else(|| {
                    let d = snap.at("settings/download_dir").as_str().unwrap_or("");
                    if d.is_empty() { snap.st("default_download_dir").to_string() } else { d.to_string() }
                })
            };
            c.pick(rfd::FileDialog::new().set_directory(&start), crate::aside::Ask::Folder, |c, f| {
                let f = f.to_string_lossy().to_string();
                c.st.borrow_mut().drafts.insert("g:dir".into(), f.clone());
                commit_dir(c, f);
            });
        }
        "categoryFolders" => {
            let want = on(v);
            c.run(async move { core.set_category_folders(want).await.map_err(Into::into) }, |_, _| {});
        }
        _ => return false,
    }
    true
}
