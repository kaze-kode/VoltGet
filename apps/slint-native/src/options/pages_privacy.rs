// SPDX-License-Identifier: AGPL-3.0-only
//! Privacy & security, Data and backup, and the Local API (OptionsPanels.tsx:
//! PrivacyPanel, SecuritySection, CustomScannerForm, SiteLoginsSection,
//! WindowsSignInSection; PlatformPanels.tsx: DataPanel, IdmImport, LocalApiPanel).

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::{json, Value};

use super::build::*;
use super::{after, from_json, io_error, on, Ask, Ctl, Cx, Put, J};
use crate::app;
use crate::error::UiError;

const MB: u64 = 1024 * 1024;
/// `MAX_DOCUMENT`: an export, a list or a backup read for a plan.
const MAX_DOCUMENT: u64 = 256 * MB;

thread_local! {
    /// The file picked for an import or a restore, kept until it is applied (the shell's `Picked`).
    static PICKED_IMPORT: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
    static PICKED_RESTORE: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

fn read_bounded(path: &std::path::Path) -> Result<Vec<u8>, UiError> {
    let len = std::fs::metadata(path).map_err(io_error)?.len();
    if len > MAX_DOCUMENT {
        return Err(UiError { kind: "too_large", message: "the file is larger than 256 MB".into() });
    }
    std::fs::read(path).map_err(io_error)
}

pub fn load_local_api(_c: &Rc<Ctl>, put: &Put) {
    let core = app::core();
    app::spawn(
        async move {
            json!({
                "enabled": !core.settings().await.local_api_disabled,
                "listening": core.local_api_listening(),
                "pipe": voltget_browser::pipe::pipe_name_for("api").unwrap_or_default(),
            })
        },
        put("localApi"),
    );
}

/// "Exit codes typed as a list": "0" or "1, 2, 50"; None when one is not a number.
fn codes(text: &str) -> Option<Vec<i64>> {
    text.split([' ', ',', ';', '\t', '\n']).filter(|p| !p.is_empty()).map(|p| p.parse::<i64>().ok()).collect()
}

pub fn privacy(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    let advanced = cx.shows(1);
    let scan = cx.s.at("scan");

    // SecuritySection
    p.section(&t.s("options.scan.title"), "");
    let enabled = scan.bo("enabled");
    p.check("scan.enabled", &t.s("options.scan.enabled"), &t.s("options.scan.enabledHelp"), enabled, !busy);
    p.check("scan.extracted", &t.s("options.scan.extracted"), &t.s("options.scan.extractedHelp"), scan.at("scan_extracted").as_bool().unwrap_or(true), !busy && enabled).indent(26.0);
    // p.small.scan-scanner: 4 px above it, --text-2, or the warning colour without a scanner
    let available = scan.bo("scanner_available");
    let line = if available && !scan.st("scanner_name").is_empty() { t.t("options.scan.scanner", &[("name", scan.st("scanner_name").into())]) } else { t.s("options.scan.none") };
    p.g(STACK + 4.0).para(&line, if available { 1 } else { 4 }, true);
    // CustomScannerForm: details.cloud-details, 8 px above and below
    let current = scan.at("custom_scanner");
    let open = cx.st.open.get("scanner").copied().unwrap_or(!current.is_null());
    p.g(STACK + 8.0).summary("scanner", &t.s("options.scan.custom.title"), open, false, 0);
    if open {
        let f = cx.form("scanner").cloned().unwrap_or_else(|| scanner_form(current));
        p.g(0.0).help(&t.s("options.scan.custom.help"));
        // Linux: no Defender there; ClamAV's scanner filled in with one click (`clamav_preset`)
        if CLAMAV_PRESET {
            p.g(0.0).actions_start(vec![button("sc.clamav", &t.s("options.scan.custom.clamav")).small().on(!cx.data.contains_key("scannerBusy"))]);
        }
        p.g(0.0).field(&t.s("options.scan.custom.name"), vec![input("sc.name", &t.s("options.scan.custom.name"), f.st("name"))], "", "");
        let exe_hint = if cfg!(windows) { "C:\\Program Files\\…\\scanner.exe" } else { "/usr/bin/…" };
        p.g(0.0).field(&t.s("options.scan.custom.exe"), vec![input("sc.exe", &t.s("options.scan.custom.exe"), f.st("exe")).ltr().placeholder(exe_hint)], "", "");
        p.g(0.0).field(&t.s("options.scan.custom.args"), vec![area("sc.args", &t.s("options.scan.custom.args"), f.st("args"), 3)], "", "");
        let cbad = codes(f.st("clean")).is_none();
        let tbad = codes(f.st("threat")).is_none();
        p.g(0.0).pair(
            (&t.s("options.scan.custom.clean"), vec![input("sc.clean", &t.s("options.scan.custom.clean"), f.st("clean")).ltr().narrow().invalid(cbad)], "", ""),
            Some((&t.s("options.scan.custom.threat"), vec![input("sc.threat", &t.s("options.scan.custom.threat"), f.st("threat")).ltr().narrow().invalid(tbad)], "", "")),
        );
        p.g(12.0).pair((&t.s("options.scan.custom.timeout"), vec![input("sc.timeout", &t.s("options.scan.custom.timeout"), f.st("timeout")).narrow()], "", ""), None);
        let err = cx.err("scanner");
        if !err.is_empty() {
            p.p_plain(&err, 5);
        }
        let mut b = vec![button("sc.save", &t.s("options.scan.custom.save")).primary().on(!cx.data.contains_key("scannerBusy") && scanner_ready(&f))];
        if !current.is_null() {
            b.push(button("sc.remove", &t.s("options.scan.custom.remove")).on(!cx.data.contains_key("scannerBusy")));
        }
        p.g(0.0).actions_start(b);
    }
    p.margin(8.0);

    // MoreSettings: site logins and Windows sign-in, folded away at Simple
    let more = advanced || cx.st.open.get("more:privacy").copied().unwrap_or(false);
    if !advanced {
        p.block(0.0).summary("more:privacy", &t.s("options.moreSettings"), more, true, 6);
        p.fresh();
        if more {
            p.g(STACK);
        }
    }
    if !more {
        return;
    }
    // SiteLoginsSection
    p.section(&t.s("options.connections.logins"), &t.s("options.connections.loginsHelp"));
    let logins = cx.data("siteLogins").and_then(Value::as_array).cloned().unwrap_or_default();
    if logins.is_empty() {
        p.p_plain(&t.s("options.connections.loginsEmpty"), 1);
    }
    for (i, l) in logins.iter().enumerate() {
        p.g(if i == 0 { STACK } else { 3.0 }).line(vec![text(l.st("origin")).ltr(), text(format!(" · {}", l.st("username"))).tone(1), button(&format!("login.remove:{}", l.st("origin")), &t.s("options.connections.loginRemove")).on(!busy).gap(8.0)], 0);
    }
    let site = cx.draft("g:loginSite", "");
    let user = cx.draft("g:loginUser", "");
    let pass = cx.draft("g:loginPass", "");
    p.field(&t.s("options.connections.loginSite"), vec![input("g:loginSite", &t.s("options.connections.loginSite"), &site).ltr().placeholder("https://")], "", &cx.err("login"));
    p.field(&t.s("options.connections.loginUser"), vec![input("g:loginUser", &t.s("options.connections.loginUser"), &user).ltr()], "", "");
    p.field(&t.s("options.connections.loginPassword"), vec![input("g:loginPass", &t.s("options.connections.loginPassword"), &pass).ltr().secret()], "", "");
    let dirty = !site.trim().is_empty() || !user.trim().is_empty() || !pass.is_empty();
    let why = if site.trim().is_empty() { t.s("options.connections.loginNeedSite") } else if user.trim().is_empty() { t.s("options.connections.loginNeedUser") } else { String::new() };
    let mut b = vec![button("login.save", &t.s("options.connections.loginSave")).primary().on(!busy && why.is_empty())];
    if dirty {
        b.push(text(t.s("options.unsaved")).tone(1));
    }
    p.actions_start(b);
    if dirty && !why.is_empty() {
        p.para(&why, 2, true);
    }

    // WindowsSignInSection (not on Linux: no Windows sign-in there)
    if !super::index::shown::WINDOWS_SIGN_IN {
        return;
    }
    p.section(&t.s("options.connections.windowsSignIn"), &t.s("options.connections.windowsSignInHelp"));
    let ws = cx.s.at("windows_sign_in");
    p.check("winsign.intranet", &t.s("options.connections.windowsSignInIntranet"), "", ws.at("intranet").as_bool().unwrap_or(true), !busy);
    let saved: Vec<&str> = ws.arr("sites").iter().filter_map(Value::as_str).collect();
    let saved = saved.join("\n");
    let sites = cx.draft("g:winsign", &saved);
    let changed = sites_list(&sites).join("\n") != saved;
    p.field(&t.s("options.connections.windowsSignInSites"), vec![area("g:winsign", &t.s("options.connections.windowsSignInSites"), &sites, 3)], &t.s("options.connections.windowsSignInSitesHelp"), &cx.err("g:winsign"));
    let mut b = vec![button("winsign.save", &t.s("options.connections.windowsSignInSave")).on(!busy && changed)];
    if changed {
        b.push(text(t.s("options.unsaved")).tone(1));
    }
    p.actions_start(b);
}

fn sites_list(text: &str) -> Vec<String> {
    text.split(['\n', ',']).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

fn scanner_form(current: &Value) -> Value {
    let list = |k: &str, d: &str| {
        let v: Vec<String> = current.arr(k).iter().map(|x| x.to_string().trim_matches('"').to_string()).collect();
        if v.is_empty() { d.to_string() } else { v.join(if k == "args" { "\n" } else { ", " }) }
    };
    json!({
        "name": current.st("name"),
        "exe": current.st("exe"),
        "args": list("args", "{path}"),
        "clean": list("clean_codes", "0"),
        "threat": list("threat_codes", "1"),
        "timeout": current.un("timeout_secs").map(|n| n.to_string()).unwrap_or_default(),
    })
}

/// Whether the scanner form offers the ClamAV preset: Linux, where there is no Defender.
const CLAMAV_PRESET: bool = cfg!(target_os = "linux");

/// ClamAV as the custom scanner, as the engine picks it
/// (`voltget_scan::custom::clamav_preset`): `clamdscan` (the daemon's client,
/// handed the open file with `--fdpass` so the daemon needs no access to the
/// folder) when it is installed, else `clamscan`, and only a program root
/// alone can change. Clean is exit 0, a threat exit 1; 2 is an error, which
/// the scan reports as "not verified", never as clean. The longest scan
/// already typed is kept.
fn clamav_preset(found: &voltget_app_api::scan::custom::CustomScannerConfig, timeout: &str) -> Value {
    let join = |c: &[i32]| c.iter().map(i32::to_string).collect::<Vec<_>>().join(", ");
    json!({ "name": found.name, "exe": found.exe, "args": found.args.join("\n"), "clean": join(&found.clean_codes), "threat": join(&found.threat_codes), "timeout": timeout })
}

fn scanner_ready(f: &Value) -> bool {
    !f.st("name").trim().is_empty()
        && !f.st("exe").trim().is_empty()
        && f.st("args").contains("{path}")
        && codes(f.st("clean")).is_some_and(|c| !c.is_empty())
        && codes(f.st("threat")).is_some_and(|c| !c.is_empty())
        && (f.st("timeout").is_empty() || f.st("timeout").trim().parse::<u64>().is_ok())
}

/// Forms with unsaved input: a login being typed, the Windows sign-in sites.
pub fn dirty(cx: &Cx) -> bool {
    if cx.page != "privacy" {
        return false;
    }
    let typed = |k: &str| cx.st.drafts.get(k).is_some_and(|v| !v.trim().is_empty());
    let saved: Vec<&str> = cx.s.at("windows_sign_in").arr("sites").iter().filter_map(Value::as_str).collect();
    typed("g:loginSite") || typed("g:loginUser") || cx.st.drafts.get("g:loginPass").is_some_and(|v| !v.is_empty()) || cx.st.drafts.get("g:winsign").is_some_and(|d| sites_list(d).join("\n") != saved.join("\n"))
}

pub fn data(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    p.section(&t.s("data.export"), &t.s("data.exportHelp"));
    p.actions(vec![button("data.export", &t.s("data.exportButton")).on(!busy), button("data.import", &t.s("data.importButton")).on(!busy), button("data.idm", &t.s("data.idmButton")).on(!busy)]);
    if let Some(plan) = cx.data("idmPlan") {
        // IdmImport (ENG-076): what the list would add, before anything is added
        p.sub_begin();
        let n = |k: &str| t.num(plan.un(k).unwrap_or(0) as f64, 0);
        let invalid = t.num((plan.un("invalid").unwrap_or(0) + plan.un("over_limit").unwrap_or(0)) as f64, 0);
        p.p_plain(&t.t("data.idmPlan", &[("new", n("total_new").into()), ("here", n("already_here").into()), ("invalid", invalid.into())]), 0);
        let entries = plan.arr("new");
        if !entries.is_empty() {
            p.table_begin();
            for e in entries.iter().take(200) {
                let url = if e.st("file_name").is_empty() { e.st("url").to_string() } else { format!("{} {}", e.st("file_name"), e.st("url")) };
                p.table_row(cells(vec![text(url).ltr().truncate().fr(1.3), text(e.st("referer")).ltr().truncate().tone(1).fr(1.0)]), false);
            }
            p.table_end();
        }
        let total = plan.un("total_new").unwrap_or(0);
        if total > 200 {
            p.help(&t.t("data.idmMore", &[("count", t.num((total - 200) as f64, 0).into())]));
        }
        if plan.un("with_credentials").unwrap_or(0) > 0 {
            p.check("data.idmLogins", &t.t("data.idmLogins", &[("count", n("with_credentials").into())]), &t.s("data.idmLoginsHelp"), cx.form("idmLogins").and_then(Value::as_bool).unwrap_or(false), true);
        }
        p.actions(vec![button("data.idmCancel", &t.s("common.cancel")), button("data.idmImport", &t.t("data.idmImport", &[("count", n("total_new").into())])).primary().on(!busy && total > 0)]);
        p.sub_end();
    }
    p.section(&t.s("diag.title"), &t.s("diag.help"));
    p.actions(vec![button("data.diagnostics", &t.s("menu.exportDiagnostics")).on(!busy)]);
    p.section(&t.s("data.backup"), &t.s("data.backupHelp"));
    let with = cx.form("withCredentials").and_then(Value::as_bool).unwrap_or(false);
    p.check("data.withCredentials", &t.s("data.withCredentials"), &t.s("data.withCredentialsHelp"), with, true);
    p.actions(vec![button("data.backup", &t.s("data.backupButton")).on(!busy), button("data.restore", &t.s("data.restoreButton")).on(!busy)]);
    if let Some(plan) = cx.data("restorePlan") {
        p.sub_begin();
        let made = crate::dates::date_time(plan.at("created_unix").as_i64().unwrap_or(0) * 1000, t.locale);
        p.p_plain(&t.t("data.restorePlan", &[("made", made.into()), ("backup", t.num(plan.un("downloads_in_backup").unwrap_or(0) as f64, 0).into()), ("now", t.num(plan.un("downloads_now").unwrap_or(0) as f64, 0).into())]), 0);
        if plan.un("unreadable_downloads").unwrap_or(0) > 0 {
            p.help_tone(&t.t("data.restoreUnreadable", &[("count", plan.un("unreadable_downloads").unwrap_or(0).into())]), 4);
        }
        if plan.bo("newer") {
            p.help_tone(&t.s("data.restoreNewer"), 4);
        }
        if plan.bo("foreign") {
            p.help_tone(&t.s("data.restoreForeign"), 4);
        }
        p.help(&t.s(if plan.bo("credentials") { "data.restoreWithCredentials" } else { "data.restoreNoCredentials" }));
        p.help(&t.s("data.restoreWhen"));
        p.actions(vec![button("data.restoreCancel", &t.s("common.cancel")), button("data.restoreConfirm", &t.s("data.restoreConfirm")).primary().on(!busy)]);
        p.sub_end();
    }
    p.section(&t.s("data.journal"), &t.s("data.journalHelp"));
    let ret = cx.s.at("journal");
    let days = cx.draft("journal.days", &ret.un("max_days").unwrap_or(90).to_string());
    let mb = cx.draft("journal.mb", &(ret.un("max_bytes").unwrap_or(64 * MB) / MB).to_string());
    // .field-pair with three children: the two fields, then Save in the next row's first cell
    p.pair(
        (&t.s("data.keepDays"), vec![input("journal.days", &t.s("data.keepDays"), &days).narrow()], "", ""),
        Some((&t.s("data.keepMb"), vec![input("journal.mb", &t.s("data.keepMb"), &mb).narrow()], "", "")),
    );
    p.g(12.0).line(vec![button("journal.save", &t.s("common.save")).on(!busy).fr(1.0), text("").fr(1.0).gap(12.0)], 2);
    if let Some(b) = cx.data("journalStats").and_then(|s| s.un("bytes")) {
        p.help(&t.t("data.journalSize", &[("size", t.bytes(b).into())]));
    }
}

pub fn local_api(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    p.fresh().section(&t.s("localApi.title"), &t.s("localApi.help"));
    let Some(st) = cx.data("localApi") else { return };
    p.check("localApi.enabled", &t.s("localApi.enabled"), &t.s(if st.bo("listening") { "localApi.listening" } else { "localApi.notListening" }), st.bo("enabled"), !cx.busy);
    // td.mono.small (12 px), overflow-wrap: anywhere; Chromium breaks after any "-" here, even
    // between digits ("1234-5678"), where Slint's line breaker would not: a break after each
    if cx.shows(2) {
        p.kv(&t.s("localApi.pipe"), vec![text(st.st("pipe").replace('-', "-\u{200B}")).ltr().mono().small()], true);
    }
    p.help(&t.s("localApi.security"));
    p.help(&t.s("localApi.where"));
}

fn edit_scanner(c: &Rc<Ctl>, f: impl FnOnce(&mut Value)) {
    let current = c.snap.borrow().at("settings/scan/custom_scanner").clone();
    let existing = c.st.borrow().forms.get("scanner").cloned();
    let mut d = existing.unwrap_or_else(|| scanner_form(&current));
    f(&mut d);
    c.st.borrow_mut().forms.insert("scanner".into(), d);
    c.st.borrow_mut().errors.remove("scanner");
    c.refresh();
}

/// `useStructSetting` for the scan record: one field on the last value asked for (GUI-076).
fn set_scan(c: &Rc<Ctl>, k: &str, v: bool) {
    let mut s = c.snap.borrow().at("settings/scan").clone();
    s[k] = v.into();
    if let Some(st) = c.snap.borrow_mut().get_mut("settings").and_then(Value::as_object_mut) {
        st.insert("scan".into(), s.clone());
    }
    let core = app::core();
    c.run(async move { core.set_scan_settings(from_json(s)?).await.map_err(Into::into) }, |_, _| {});
}

/// Apply or remove the custom scanner; its refusal is said in the form.
fn apply_scanner(c: &Rc<Ctl>, custom: Option<Value>) {
    let core = app::core();
    c.data.borrow_mut().insert("scannerBusy", true.into());
    c.st.borrow_mut().errors.remove("scanner");
    c.refresh();
    let me = Rc::downgrade(c);
    let name = custom.as_ref().map(|x| x.st("name").to_string());
    app::spawn(
        async move {
            let cfg = match custom {
                Some(v) => Some(from_json(v)?),
                None => None,
            };
            core.set_scan_engine(cfg).await.map(|_| ()).map_err(UiError::from)
        },
        move |r| {
            let Some(c) = me.upgrade() else { return };
            c.data.borrow_mut().remove("scannerBusy");
            let t = app::lang();
            match r {
                Ok(()) => {
                    c.st.borrow_mut().forms.remove("scanner");
                    match name {
                        Some(n) => c.toast(t.t("options.scan.custom.saved", &[("name", n.into())]), 0),
                        None => {
                            c.st.borrow_mut().open.insert("scanner".into(), false);
                            c.toast(t.s("options.scan.custom.removed"), 0);
                        }
                    }
                }
                Err(e) => {
                    c.st.borrow_mut().errors.insert("scanner".into(), super::command_error(&t, &e));
                }
            }
            c.reload();
        },
    );
}

pub fn act(c: &Rc<Ctl>, id: &str, v: &str) -> bool {
    let core = app::core();
    let t = app::lang();
    if let Some(origin) = id.strip_prefix("login.remove:") {
        let origin = origin.to_string();
        c.run(async move { core.remove_site_login(&origin).await.map_err(Into::into) }, |c, _| c.load("privacy"));
        return true;
    }
    if let Some(k) = id.strip_prefix("sc.") {
        if matches!(k, "name" | "exe" | "args" | "clean" | "threat" | "timeout") {
            if let Some(x) = after(v, "edit:") {
                let (k, x) = (k.to_string(), x.to_string());
                c.st.borrow_mut().drafts.remove(id);
                edit_scanner(c, move |d| d[k.as_str()] = x.into());
            }
            return true;
        }
    }
    match id {
        "scan.enabled" => set_scan(c, "enabled", on(v)),
        "scan.extracted" => set_scan(c, "scan_extracted", on(v)),
        "scanner" | "more:privacy" => {
            let open_now = match id {
                "scanner" => c.st.borrow().open.get(id).copied().unwrap_or(!c.snap.borrow().at("settings/scan/custom_scanner").is_null()),
                _ => c.st.borrow().open.get(id).copied().unwrap_or(false),
            };
            c.st.borrow_mut().open.insert(id.to_string(), !open_now);
            c.refresh();
        }
        "sc.save" => {
            let current = c.snap.borrow().at("settings/scan/custom_scanner").clone();
            let f = c.st.borrow().forms.get("scanner").cloned().unwrap_or_else(|| scanner_form(&current));
            if !scanner_ready(&f) {
                return true;
            }
            let args: Vec<String> = f.st("args").lines().map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect();
            let timeout = f.st("timeout").trim().parse::<u64>().ok();
            apply_scanner(c, Some(json!({ "name": f.st("name").trim(), "exe": f.st("exe").trim(), "args": args, "clean_codes": codes(f.st("clean")).unwrap_or_default(), "threat_codes": codes(f.st("threat")).unwrap_or_default(), "timeout_secs": timeout })));
        }
        "sc.remove" => apply_scanner(c, None),
        "sc.clamav" if CLAMAV_PRESET => {
            let Some(found) = voltget_app_api::scan::custom::clamav_preset() else {
                c.toast(app::lang().s("options.scan.custom.clamavMissing"), 0);
                return true;
            };
            edit_scanner(c, move |d| {
                let timeout = d.st("timeout").to_string();
                *d = clamav_preset(&found, &timeout);
            });
        }
        "g:loginSite" | "g:loginUser" | "g:loginPass" => {
            c.st.borrow_mut().errors.remove("login");
            c.refresh();
        }
        "login.save" => {
            let (site, user, pass) = {
                let st = c.st.borrow();
                let get = |k: &str| st.drafts.get(k).cloned().unwrap_or_default();
                (get("g:loginSite").trim().to_string(), get("g:loginUser").trim().to_string(), get("g:loginPass"))
            };
            c.field_run("login", async move { core.set_site_login(&site, &user, &pass).await.map(|_| ()).map_err(Into::into) }, |c, r| {
                if r.is_ok() {
                    c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("g:login"));
                    c.load("privacy");
                }
            });
        }
        "winsign.intranet" => {
            let mut ws = c.snap.borrow().at("settings/windows_sign_in").clone();
            ws["intranet"] = on(v).into();
            if let Some(st) = c.snap.borrow_mut().get_mut("settings").and_then(Value::as_object_mut) {
                st.insert("windows_sign_in".into(), ws.clone());
            }
            c.run(async move { core.set_windows_sign_in(from_json(ws)?).await.map(|_| ()).map_err(Into::into) }, |_, _| {});
        }
        "g:winsign" => {}
        "winsign.save" => {
            let mut ws = c.snap.borrow().at("settings/windows_sign_in").clone();
            let text_ = c.st.borrow().drafts.get("g:winsign").cloned().unwrap_or_default();
            ws["sites"] = sites_list(&text_).into();
            c.field_run("g:winsign", async move { core.set_windows_sign_in(from_json(ws)?).await.map(|_| ()).map_err(Into::into) }, |c, _| {
                c.st.borrow_mut().drafts.remove("g:winsign");
            });
        }
        // ── data ──
        "data.export" => {
            c.pick(rfd::FileDialog::new().set_file_name("voltget-export.json").add_filter("VoltGet export", &["json"]), crate::aside::Ask::Save, move |c, file| {
                c.run(
                    async move {
                        let doc = core.export().await;
                        let bytes = serde_json::to_vec_pretty(&doc).map_err(io_error)?;
                        std::fs::write(file, bytes).map_err(io_error)
                    },
                    |c, _| c.toast(app::lang().s("data.exported"), 0),
                );
            });
        }
        "data.import" => {
            c.pick(rfd::FileDialog::new().add_filter("VoltGet export", &["json"]), crate::aside::Ask::File, move |c, file| {
                c.run(
                    async move {
                        let bytes = read_bounded(&file)?;
                        let plan = core.plan_import(&bytes).await?;
                        Ok::<_, UiError>((bytes, serde_json::to_value(plan).unwrap_or_default()))
                    },
                    |c, (bytes, plan)| {
                        PICKED_IMPORT.with(|p| *p.borrow_mut() = Some(bytes));
                        let t = app::lang();
                        let me = Rc::downgrade(c);
                        c.ask(
                            Ask {
                                title: t.s("data.importTitle"),
                                body: t.t("data.importPlan", &[("new", plan.arr("new").len().into()), ("here", plan.arr("already_here").len().into()), ("invalid", plan.arr("invalid").len().into())]),
                                buttons: vec![(t.s("common.cancel"), 0), (t.s("data.importButton"), 1)],
                                cancel: 0,
                                ..Default::default()
                            },
                            Box::new(move |i| {
                                let Some(c) = me.upgrade() else { return };
                                if i != 1 {
                                    return;
                                }
                                let Some(bytes) = PICKED_IMPORT.with(|p| p.borrow_mut().take()) else { return };
                                let core = app::core();
                                c.run(async move { core.import(&bytes).await.map_err(Into::into) }, |c, r| {
                                    let r = serde_json::to_value(r).unwrap_or_default();
                                    let t = app::lang();
                                    c.toast(t.t("data.imported", &[("count", r.arr("created").len().into()), ("rules", r.un("rules").unwrap_or(0).into())]), 0);
                                });
                            }),
                        );
                    },
                );
            });
        }
        "data.idm" => {
            c.pick(rfd::FileDialog::new().add_filter("IDM download list", &["ef2"]), crate::aside::Ask::File, move |c, file| {
                c.run(
                    async move {
                        let bytes = read_bounded(&file)?;
                        let plan = core.plan_import_idm(&bytes).await?;
                        Ok::<_, UiError>((bytes, serde_json::to_value(plan).unwrap_or_default()))
                    },
                    |c, (bytes, plan)| {
                        PICKED_IMPORT.with(|p| *p.borrow_mut() = Some(bytes));
                        c.data.borrow_mut().insert("idmPlan", plan);
                    },
                );
            });
        }
        "data.idmLogins" => {
            c.st.borrow_mut().forms.insert("idmLogins".into(), on(v).into());
            c.refresh();
        }
        "data.idmCancel" => {
            c.data.borrow_mut().remove("idmPlan");
            c.st.borrow_mut().forms.remove("idmLogins");
            c.refresh();
        }
        "data.idmImport" => {
            let logins = c.st.borrow().forms.get("idmLogins").and_then(Value::as_bool).unwrap_or(false);
            c.run(
                async move {
                    let bytes = PICKED_IMPORT.with(|p| p.borrow_mut().take()).ok_or_else(|| UiError { kind: "invalid_request", message: "no list was picked".into() })?;
                    core.import_idm(&bytes, logins).await.map_err(Into::into)
                },
                |c, r| {
                    c.data.borrow_mut().remove("idmPlan");
                    c.st.borrow_mut().forms.remove("idmLogins");
                    let r = serde_json::to_value(r).unwrap_or_default();
                    c.toast(app::lang().t("data.idmImported", &[("count", r.arr("created").len().into())]), 0);
                },
            );
        }
        "data.diagnostics" => {
            c.pick(rfd::FileDialog::new().set_file_name("voltget-diagnostics.json").add_filter("VoltGet diagnostics", &["json"]), crate::aside::Ask::Save, move |c, file| {
                let logs = app::log_dir();
                c.run(
                    async move {
                        let doc = core.diagnostics_bundle(logs.as_deref()).await;
                        std::fs::write(file, serde_json::to_vec_pretty(&doc).map_err(io_error)?).map_err(io_error)
                    },
                    |c, _| c.toast(app::lang().s("diag.saved"), 0),
                );
            });
        }
        "data.withCredentials" => {
            c.st.borrow_mut().forms.insert("withCredentials".into(), on(v).into());
            c.refresh();
        }
        "data.backup" => {
            let with = c.st.borrow().forms.get("withCredentials").and_then(Value::as_bool).unwrap_or(false);
            c.pick(rfd::FileDialog::new().set_file_name("voltget-backup.json").add_filter("VoltGet backup", &["json"]), crate::aside::Ask::Save, move |c, file| {
                // the UI settings go in it too
                let ui = Value::Object(app::prefs());
                c.run(
                    async move {
                        let bytes = core.backup(with, ui).await?;
                        std::fs::write(file, bytes).map_err(io_error)
                    },
                    |c, _| c.toast(app::lang().s("data.backedUp"), 0),
                );
            });
        }
        "data.restore" => {
            c.pick(rfd::FileDialog::new().add_filter("VoltGet backup", &["json"]), crate::aside::Ask::File, move |c, file| {
                c.run(
                    async move {
                        let bytes = read_bounded(&file)?;
                        let plan = core.plan_restore(&bytes).await?;
                        Ok::<_, UiError>((bytes, serde_json::to_value(plan).unwrap_or_default()))
                    },
                    |c, (bytes, plan)| {
                        PICKED_RESTORE.with(|p| *p.borrow_mut() = Some(bytes));
                        c.data.borrow_mut().insert("restorePlan", plan);
                    },
                );
            });
        }
        "data.restoreCancel" => {
            c.data.borrow_mut().remove("restorePlan");
            PICKED_RESTORE.with(|p| p.borrow_mut().take());
            c.refresh();
        }
        "data.restoreConfirm" => {
            c.run(
                async move {
                    let bytes = PICKED_RESTORE.with(|p| p.borrow_mut().take()).ok_or_else(|| UiError { kind: "invalid_request", message: "no backup was picked".into() })?;
                    core.stage_restore(&bytes).await.map(|_| ()).map_err(Into::into)
                },
                |c, _| {
                    c.data.borrow_mut().remove("restorePlan");
                    c.toast(app::lang().s("data.restoreStaged"), 0);
                },
            );
        }
        "journal.days" | "journal.mb" => {
            // `Math.max(1, Number(value) || 1)` on each change, as the reference's onChange: the field
            // shows at least 1 at once (`min` and `max` on its <input> only bound the arrows)
            if let Some(text_) = after(v, "edit:") {
                let n = text_.trim().parse::<f64>().ok().filter(|n| n.is_finite() && *n != 0.0).unwrap_or(1.0).max(1.0);
                let shown = if n.fract() == 0.0 { format!("{}", n as u64) } else { n.to_string() };
                c.st.borrow_mut().drafts.insert(id.to_string(), shown);
            }
        }
        "journal.save" => {
            let ret = c.snap.borrow().at("settings/journal").clone();
            let st = c.st.borrow();
            // sent as the field holds it, as the reference does (the Core says what it refuses)
            let days = st.drafts.get("journal.days").and_then(|d| d.trim().parse::<u64>().ok()).unwrap_or(ret.un("max_days").unwrap_or(90)).max(1);
            let mb = st.drafts.get("journal.mb").and_then(|d| d.trim().parse::<u64>().ok()).unwrap_or(ret.un("max_bytes").unwrap_or(64 * MB) / MB).max(1);
            drop(st);
            c.run(async move { core.set_journal_retention(from_json(json!({ "max_days": days, "max_bytes": mb * MB }))?).await.map_err(Into::into) }, |c, _| {
                c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("journal."));
                c.load("data");
            });
        }
        // ── the local API ──
        "localApi.enabled" => {
            let want = on(v);
            let go = move |c: &Rc<Ctl>| {
                let core = app::core();
                c.run(async move { core.set_local_api_enabled(want).await.map_err(Into::into) }, |c, _| c.load("mcp"));
            };
            if want {
                go(c);
            } else {
                // turning it off stops every script and tool that uses it: asked first (GUI-081)
                let me = Rc::downgrade(c);
                c.ask(
                    Ask { title: t.s("localApi.offTitle"), body: t.s("localApi.offBody"), tone: 1, buttons: vec![(t.s("common.cancel"), 0), (t.s("localApi.offConfirm"), 3)], cancel: 0, ..Default::default() },
                    Box::new(move |i| {
                        if let (1, Some(c)) = (i, me.upgrade()) {
                            go(&c);
                        }
                    }),
                );
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux: the ClamAV preset is a scanner the form takes as it is (clean 0, threat 1, `{path}`),
    /// `clamdscan` handed the open file, else `clamscan`; the longest scan typed is kept.
    #[test]
    fn the_clamav_preset_fills_a_ready_form() {
        use voltget_app_api::scan::custom::{clamav_preset_with, Owner};
        let root = |_: &std::path::Path| Some(Owner { regular_file: true, uid: 0, mode: 0o100755 });
        let d = clamav_preset(&clamav_preset_with(&root).unwrap(), "120");
        assert_eq!((d.st("exe"), d.st("args"), d.st("clean"), d.st("threat"), d.st("timeout")), ("/usr/bin/clamdscan", "--fdpass\n--no-summary\n{path}", "0", "1", "120"));
        assert!(scanner_ready(&d));
        let no_daemon = |p: &std::path::Path| (!p.ends_with("clamdscan")).then_some(Owner { regular_file: true, uid: 0, mode: 0o100755 });
        let s = clamav_preset(&clamav_preset_with(&no_daemon).unwrap(), "");
        assert_eq!((s.st("exe"), s.st("args")), ("/usr/bin/clamscan", "--no-summary\n--recursive\n{path}"));
        assert!(scanner_ready(&s));
        assert_eq!(CLAMAV_PRESET, cfg!(target_os = "linux"));
    }
}
