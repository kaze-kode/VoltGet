// SPDX-License-Identifier: AGPL-3.0-only
//! Browser & clipboard, Torrents and Media (OptionsPanels.tsx: BrowserPolicy,
//! QuickSites, ClipboardSection, ClipboardExclusions,
//! WindowsIntegrationSection, TorrentsPanel, SeedingSection, PortStatusLine,
//! MediaPanel; TorrentOptions.tsx).

use std::rc::Rc;
use std::sync::Arc;

use serde_json::{json, Value};
use voltget_browser_bridge::{BridgePolicy, BridgeService};

use super::build::*;
use super::pages_files::category_label;
use super::pages_network::SPEED_PRESETS;
use super::{after, from_json, io_error, on, Ask, Ctl, Cx, Put, J};
use crate::app;
use crate::error::UiError;
use crate::i18n::I18n as Lang;
use crate::OptCtl;

// ── the browser bridge's policy ──

/// The app's one bridge service (bridge.rs): the policy and trusted sites
/// these rows change are the ones the pipe serves browsers with.
pub fn bridge() -> Result<Arc<BridgeService>, UiError> {
    crate::bridge::require()
}

// The bridge's policy names a `BrowserKind`, which has no Chromium of its own: the Chromium build
// connects as another Chromium browser, so it is not a row here (registration's `TargetBrowser` is).
const BROWSERS: [&str; 6] = ["chrome", "edge", "brave", "firefox", "opera", "vivaldi"];

fn browser_name(b: &str) -> &str {
    match b {
        "chrome" => "Google Chrome",
        "edge" => "Microsoft Edge",
        "brave" => "Brave",
        "firefox" => "Firefox",
        "opera" => "Opera",
        "vivaldi" => "Vivaldi",
        "chromium" => "Chromium",
        "other_chromium" => "Chromium browser",
        other => other,
    }
}

pub fn load_browser(_c: &Rc<Ctl>, put: &Put) {
    match bridge() {
        Ok(b) => {
            put("policy")(serde_json::to_value(b.policy()).unwrap_or_default());
            put("trusted")(serde_json::to_value(b.trusted_http_sites()).unwrap_or_default());
        }
        Err(e) => put("policyError")(Value::String(e.message)),
    }
    app::spawn(async { serde_json::to_value(crate::protocol::windows_integration_get().await).unwrap_or_default() }, put("winint"));
}

pub fn load_torrents(_c: &Rc<Ctl>, put: &Put) {
    let core = app::core();
    let c2 = core.clone();
    app::spawn(async move { serde_json::to_value(c2.torrent_port_status().await).unwrap_or_default() }, put("portStatus"));
    app::spawn(async move { serde_json::to_value(core.torrent_alt_speed().await).unwrap_or_default() }, put("altSpeed"));
}

pub fn load_media(_c: &Rc<Ctl>, put: &Put) {
    let core = app::core();
    let c2 = core.clone();
    app::spawn(async move { serde_json::to_value(c2.media_helpers().await).unwrap_or_default() }, put("helpers"));
    app::spawn(async move { serde_json::to_value(core.site_reader().await).unwrap_or_default() }, put("reader"));
}

/// A `.list-table` of sites, each with Forget (QuickSites, the trusted plain-HTTP sites).
fn site_list(p: &mut Page, t: &Lang, sites: &[String], prefix: &str, empty: &str, enabled: bool) {
    if sites.is_empty() {
        p.p_plain(&t.s(empty), 1);
        return;
    }
    p.table_begin();
    for h in sites {
        // .lt-row's columns: the name (1.3fr), the actions in the 1fr column at its end
        p.table_row(cells(vec![text(h).mono().ltr().truncate().fr(1.3), text("").fr(1.0), button(&format!("{prefix}{h}"), &t.s("browser.forget")).small().on(enabled).label(&format!("{}: {h}", t.s("browser.forget")))]), false);
    }
    p.table_end();
}

pub fn browser(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let policy = cx.data("policy");
    let busy = cx.data.contains_key("policyBusy");
    if let Some(e) = cx.data("policyError").and_then(Value::as_str) {
        p.notice(e, 5);
        p.block(0.0);
    }
    p.section(&t.s("options.browser.setupTitle"), &t.s("options.browser.setupHelp"));
    p.actions_start(vec![button("browser.center", &t.s("options.browser.openCenter")).small()]);

    p.section(&t.s("browser.privacy"), "");
    let ready = policy.is_some() && !busy;
    p.check("browser.private", &t.s("browser.private"), &t.s("browser.privateHelp"), policy.is_some_and(|p| p.bo("allow_private")), ready);
    // fieldset.plain: 8 px above, its legend bold and 4 px above its rows; no gaps between them
    p.g(STACK + 8.0).legend_bold(&t.s("browser.accept"));
    let refused: Vec<&str> = policy.map(|p| p.arr("refused_browsers").iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    for (i, b) in BROWSERS.iter().enumerate() {
        p.g(if i == 0 { 0.0 } else { 0.0 }).check(&format!("browser.accept:{b}"), browser_name(b), "", !refused.contains(b), ready);
    }
    p.g(0.0).help(&t.s("browser.acceptHelp"));

    // QuickSites (GUI-019)
    p.section(&t.s("quick.title"), &t.s("quick.help"));
    let quick = cx.pref_list("quickDownloadSites");
    site_list(p, t, &quick, "quick.forget:", "quick.empty", true);
    p.section(&t.s("browser.trusted"), &t.s("browser.trustedHelp"));
    let trusted: Vec<String> = cx.data("trusted").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
    site_list(p, t, &trusted, "trusted.forget:", "browser.trustedEmpty", !busy);

    // ClipboardSection
    p.section(&t.s("options.general.clipboard"), "");
    let monitor = cx.pref_bool("clipboardMonitor");
    p.check("pref:clipboardMonitor", &t.s("options.general.clipboardMonitor"), &t.s("options.general.clipboardMonitorHelp"), monitor, true);
    if monitor {
        // fieldset.radio-group: legend, its p.field-help (2 px above, 12 px below: a flex
        // container's child keeps its margins), the three lists 2 px apart
        p.legend(&t.s("options.clipboard.exclusions"));
        p.g(0.0).p_field_help(&t.s("options.clipboard.exclusionsHelp"));
        for (k, label, help, ph) in [
            ("clipboardExcludeHosts", "options.clipboard.hosts", "options.clipboard.hostsHelp", "example.com"),
            ("clipboardExcludeExtensions", "options.clipboard.extensions", "options.clipboard.extensionsHelp", "html"),
            ("clipboardExcludePatterns", "options.clipboard.patterns", "options.clipboard.patternsHelp", "*/login*"),
        ] {
            let saved = cx.pref_list(k).join("\n");
            p.g(2.0).field(&t.s(label), vec![area(&format!("clip:{k}"), &t.s(label), &cx.draft(&format!("clip:{k}"), &saved), 2).mono().placeholder(ph)], &t.s(help), &cx.err(&format!("clip:{k}")));
        }
    }

    // WindowsIntegrationSection (not on Linux: the package's desktop entry declares magnet links and .torrent files)
    if !super::index::shown::WINDOWS_INTEGRATION {
        return;
    }
    p.section(&t.s("options.windows.title"), &t.t("options.windows.help", &[("ext", t.ltr(".torrent").into())]));
    let w = cx.data("winint");
    let can = w.is_some_and(|w| w.bo("available"));
    let ibusy = cx.busy;
    for (a, label) in [("magnet", t.s("options.windows.magnet")), ("torrent", t.t("options.windows.torrent", &[("ext", t.ltr(".torrent").into())]))] {
        let s = w.map(|w| w.at(a));
        let state = s.map(|s| s.st("state")).unwrap_or("");
        let words = match s {
            None => String::new(),
            Some(_) if state == "stale" => t.s("options.windows.stale"),
            Some(_) if state == "not_registered" => t.s("options.windows.notRegistered"),
            Some(s) if s.bo("default") => t.s("options.windows.isDefault"),
            Some(_) => t.s("options.windows.notDefault"),
        };
        let strong = state == "registered" && s.is_some_and(|s| s.bo("default"));
        let mut line = vec![text(words).tone(if strong { 0 } else { 1 }).grow()];
        if state == "not_registered" {
            line.push(button(&format!("winint.register:{a}"), &t.s("options.windows.register")).on(!ibusy && can).gap(8.0));
        }
        if state == "stale" {
            line.push(button(&format!("winint.repair:{a}"), &t.s("options.windows.repair")).on(!ibusy && can).gap(8.0));
        }
        if s.is_some() && state != "not_registered" {
            line.push(button(&format!("winint.unregister:{a}"), &t.s("options.windows.unregister")).on(!ibusy && can).gap(8.0));
        }
        p.field(&label, line, "", "");
    }
    if w.is_some() && !can {
        p.para(&t.s("options.general.autostartUnavailable"), 1, true);
    }
    let registered = w.is_some_and(|w| ["magnet", "torrent"].iter().any(|a| w.at(a).st("state") != "not_registered"));
    p.actions_start(vec![button("winint.defaults", &t.s("options.windows.openDefaults")).on(!ibusy && registered)]);
}

/// `exclusionEntries`: what the shell keeps of one list (64 entries of up to
/// 128 UTF-8 bytes), and what it would refuse, so that can be said (GUI-077).
fn exclusion_entries(text: &str) -> (Vec<String>, usize, usize) {
    let all: Vec<String> = text.split(['\r', '\n', ',', ';']).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
    let too_long = all.iter().filter(|x| x.len() > 128).count();
    let fit: Vec<String> = all.into_iter().filter(|x| x.len() <= 128).collect();
    let too_many = fit.len().saturating_sub(64);
    (fit.into_iter().take(64).collect(), too_long, too_many)
}

// ── Torrents ──

const SEED_MODES: [&str; 4] = ["stop", "ratio", "time", "forever"];

/// `SpeedLimitSelect`: the presets, a stored value that is not one, and "none" first.
fn speed_choices(value: Option<u64>) -> Vec<u64> {
    let mut v = SPEED_PRESETS.to_vec();
    if let Some(x) = value.filter(|x| *x > 0 && !SPEED_PRESETS.contains(x)) {
        v.push(x);
        v.sort();
    }
    v
}

fn speed_select(id: &str, label: &str, t: &Lang, value: Option<u64>, none: Option<String>, enabled: bool) -> OptCtl {
    let vals = speed_choices(value);
    let mut opts = vec![none.clone().unwrap_or_else(|| t.s("speed.unlimited"))];
    opts.extend(vals.iter().map(|b| t.limit_speed(*b)));
    let cur = value.and_then(|v| vals.iter().position(|b| *b == v)).map(|i| i + 1).unwrap_or(0);
    let s = select(id, label, opts, cur).on(enabled);
    // .input.narrow, or as wide as its first choice with a name of its own (.fit-select)
    if none.is_some() { s.natural() } else { s.narrow() }
}

/// `countOrNull`: empty for libtorrent's own, else a whole number from `min`.
fn count_or_null(s: &str, min: u64) -> Result<Option<u64>, ()> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    match s.parse::<u64>() {
        Ok(n) if n >= min && n <= 65535 => Ok(Some(n)),
        _ => Err(()),
    }
}

/// "Torrents seeding at once" as typed: empty for no limit, else a number, rounded as the reference rounds
/// it (`Math.round(Number(atOnce))`); Err for what is not a number (the reference's box is a number input,
/// which takes no letters at all).
fn max_active_of(s: &str) -> Result<Option<u64>, ()> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    match s.parse::<f64>() {
        Ok(n) if n.is_finite() && n >= 0.0 => Ok(Some(n.round() as u64)),
        _ => Err(()),
    }
}

fn hhmm(m: u64) -> String {
    format!("{:02}:{:02}", m / 60, m % 60)
}

pub fn torrents(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let s = cx.s;
    let busy = cx.busy;

    // SeedingSection
    let pol = s.at("seeding");
    let mode = if pol.st("mode").is_empty() { "stop" } else { pol.st("mode") };
    p.section(&t.s("options.torrents.title"), &t.s("options.torrents.help"));
    p.field(&t.s("options.torrents.after"), vec![select("seed.mode", &t.s("options.torrents.after"), SEED_MODES.iter().map(|m| t.s(&format!("options.torrents.mode.{m}"))).collect(), SEED_MODES.iter().position(|m| *m == mode).unwrap_or(0)).on(!busy)], "", &cx.err("seed"));
    if mode == "ratio" {
        let ratio = cx.draft("seed.ratio", &num(pol.fl("ratio").unwrap_or(1.0)));
        let ok = ratio.trim().parse::<f64>().is_ok_and(|r| (0.1..=100.0).contains(&r));
        p.field2(&t.s("options.torrents.ratio"), vec![input("seed.ratio", &t.s("options.torrents.ratio"), &ratio).ltr().narrow().invalid(!ok)], if ok { vec![] } else { vec![text(t.s("options.catTorrent.badRatio")).tone(5)] }, &t.s("options.torrents.ratioHelp"));
    }
    if mode == "time" {
        let minutes = cx.draft("seed.minutes", &pol.un("minutes").unwrap_or(60).to_string());
        let ok = minutes.trim().parse::<u64>().is_ok_and(|m| (1..=10080).contains(&m));
        p.field2(&t.s("options.torrents.minutes"), vec![input("seed.minutes", &t.s("options.torrents.minutes"), &minutes).ltr().narrow().invalid(!ok)], if ok { vec![] } else { vec![text(t.s("options.catTorrent.badMinutes")).tone(5)] }, "");
    }
    if mode != "stop" {
        let at_once = cx.draft("seed.max", &pol.un("max_active").map(|n| n.to_string()).unwrap_or_default());
        // round 98 (O14): what is not a number is said at the box, as its neighbours say theirs, and never
        // saved (it was saved as "no limit", and the box went empty)
        let ok = max_active_of(&at_once).is_ok();
        p.field2(&t.s("options.torrents.maxActive"), vec![input("seed.max", &t.s("options.torrents.maxActive"), &at_once).ltr().narrow().invalid(!ok)], if ok { vec![] } else { vec![text(t.s("speed.customNotNumber")).tone(5)] }, &t.s("options.torrents.maxActiveHelp"));
    }
    p.check("torrent.forwarding", &t.s("options.torrents.portForwarding"), &t.s("options.torrents.portForwardingHelp"), s.bo("torrent_port_forwarding"), !busy);
    let port = cx.draft("torrent.port", &s.un("torrent_listen_port").map(|n| n.to_string()).unwrap_or_default());
    // .port-input: as wide as "New each start" when empty, never less than a narrow box
    let port_box = input("torrent.port", &t.s("options.torrents.listenPort"), &port).ltr().placeholder(&t.s("options.torrents.listenPortRandom")).on(!busy);
    p.field(&t.s("options.torrents.listenPort"), vec![port_box.narrow()], &format!("{} {}", t.s("options.torrents.listenPortHelp"), t.s("options.torrents.portReconnects")), &cx.err("torrent.port"));
    p.help(&port_line(cx.data("portStatus"), t));

    // TorrentNetworkSection
    p.section(&t.s("options.torrentNet.title"), &t.s("options.torrentNet.help"));
    let conns = cx.draft("tnet.conns", &s.un("torrent_connections_limit").map(|n| n.to_string()).unwrap_or_default());
    let slots = cx.draft("tnet.slots", &s.un("torrent_upload_slots").map(|n| n.to_string()).unwrap_or_default());
    let touched = cx.st.touched.contains("tnet");
    let cbad = touched && count_or_null(&conns, 2).is_err();
    let sbad = touched && count_or_null(&slots, 1).is_err();
    let bad = |b: bool, min: u64| if b { t.t("options.torrentNet.badCount", &[("min", min.into())]) } else { String::new() };
    p.pair(
        (&t.s("options.torrentNet.connections"), vec![input("tnet.conns", &t.s("options.torrentNet.connections"), &conns).ltr().narrow().placeholder("200").invalid(cbad).on(!busy)], &t.s("options.torrentNet.connectionsHelp"), &bad(cbad, 2)),
        Some((&t.s("options.torrentNet.slots"), vec![input("tnet.slots", &t.s("options.torrentNet.slots"), &slots).ltr().narrow().placeholder("8").invalid(sbad).on(!busy)], &t.s("options.torrentNet.slotsHelp"), &bad(sbad, 1))),
    );
    let enc = if s.st("torrent_encryption").is_empty() { "allow" } else { s.st("torrent_encryption") };
    let encs = ["allow", "prefer", "require"];
    p.field(&t.s("options.torrentNet.encryption"), vec![select("tnet.enc", &t.s("options.torrentNet.encryption"), encs.iter().map(|e| t.s(&format!("options.torrentNet.encryption.{e}"))).collect(), encs.iter().position(|e| *e == enc).unwrap_or(0)).on(!busy)], &format!("{} {}", t.s(&format!("options.torrentNet.encryptionHelp.{enc}")), t.s("options.torrents.portReconnects")), "");
    let f = s.at("torrent_ip_filter");
    let status = if f.is_null() {
        t.s("options.torrentNet.ipFilterOff")
    } else {
        t.t("options.torrentNet.ipFilterOn", &[("ranges", f.un("ranges").unwrap_or(0).into()), ("rejected", f.un("rejected").unwrap_or(0).into()), ("when", crate::dates::date_time(f.at("updated_unix").as_i64().unwrap_or(0) * 1000, t.locale).into())])
    };
    let mut btns = vec![button("tnet.ipLoad", &t.s("options.torrentNet.ipFilterLoad")).small().on(!busy)];
    if !f.is_null() {
        btns.push(button("tnet.ipRemove", &t.s("options.torrentNet.ipFilterRemove")).small().ghost().on(!busy).gap(8.0));
    }
    p.field_lines(&t.s("options.torrentNet.ipFilter"), vec![text(status).small().tone(1)], btns, 1, &t.s("options.torrentNet.ipFilterHelp"));

    // AltSpeedSection
    speed_schedule(p, cx);

    // CategoryTorrentRules
    let cats = cx.snap.arr("categories");
    if !cats.is_empty() {
        let d = cat_form(cx);
        let id = d.st("id");
        p.section(&t.s("options.catTorrent.title"), &t.s("options.catTorrent.help"));
        p.field(&t.s("options.categories.name"), vec![select("ctr.cat", &t.s("options.categories.name"), cats.iter().map(|c| category_label(c, t)).collect(), cats.iter().position(|c| c.st("id") == id).unwrap_or(0))], "", "");
        let pol = d.at("policy");
        let global = Some(t.s("options.catTorrent.global"));
        p.pair(
            (&t.s("options.catTorrent.download"), vec![speed_select("ctr.down", &t.s("options.catTorrent.download"), t, pol.un("download_limit_bps"), global.clone(), !busy)], "", ""),
            Some((&t.s("options.catTorrent.upload"), vec![speed_select("ctr.up", &t.s("options.catTorrent.upload"), t, pol.un("upload_limit_bps"), global, !busy)], "", "")),
        );
        let m = pol.st("seed_mode");
        let mut opts = vec![t.s("options.catTorrent.global")];
        opts.extend(SEED_MODES.iter().map(|x| t.s(&format!("options.torrents.mode.{x}"))));
        p.field(&t.s("options.catTorrent.after"), vec![select("ctr.mode", &t.s("options.catTorrent.after"), opts, SEED_MODES.iter().position(|x| *x == m).map(|i| i + 1).unwrap_or(0)).on(!busy)], &t.s("options.catTorrent.afterHelp"), "");
        let (rok, mok) = cat_valid(&d);
        if m == "ratio" {
            let r = cx.draft("ctr.ratio", &num(pol.un("seed_ratio_x100").unwrap_or(100) as f64 / 100.0));
            p.field2(&t.s("options.torrents.ratio"), vec![input("ctr.ratio", &t.s("options.torrents.ratio"), &r).ltr().narrow().invalid(!rok)], if rok { vec![] } else { vec![text(t.s("options.catTorrent.badRatio")).tone(5)] }, &t.s("options.torrents.ratioHelp"));
        }
        if m == "time" {
            let mins = cx.draft("ctr.minutes", &pol.un("seed_minutes").unwrap_or(60).to_string());
            p.field2(&t.s("options.torrents.minutes"), vec![input("ctr.minutes", &t.s("options.torrents.minutes"), &mins).ltr().narrow().invalid(!mok)], if mok { vec![] } else { vec![text(t.s("options.catTorrent.badMinutes")).tone(5)] }, "");
        }
        p.check("ctr.existing", &t.s("options.catTorrent.existing"), &t.s("options.catTorrent.existingHelp"), d.bo("existing"), true);
        p.actions(vec![button("ctr.save", &t.s("common.save")).primary().on(!busy && !id.is_empty() && rok && mok)]);
    }
}

fn num(v: f64) -> String {
    let s = format!("{v}");
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

/// `PortStatusLine`: the port torrents listen on, and what the router said.
fn port_line(st: Option<&Value>, t: &Lang) -> String {
    let Some(st) = st.filter(|s| s.at("listen_port").as_u64().is_some()) else { return t.s("options.torrents.portIdle") };
    // a port is a name, not a quantity: never grouped
    let port = st.un("listen_port").unwrap_or(0).to_string();
    let mut lines = vec![match st.un("configured_port") {
        Some(want) if want.to_string() != port => t.t("options.torrents.portFallback", &[("wanted", want.to_string().into()), ("port", port.clone().into())]),
        _ => t.t("options.torrents.portNow", &[("port", port.clone().into())]),
    }];
    if st.bo("forwarding_requested") {
        let answers = st.arr("answers");
        if answers.is_empty() {
            lines.push(t.s("options.torrents.mapAsking"));
        }
        for a in answers {
            let protocol = match a.st("protocol") {
                "upnp" => "UPnP",
                "natpmp" => "NAT-PMP",
                other => other,
            };
            lines.push(match a.un("mapped_port") {
                Some(m) => t.t("options.torrents.mapDone", &[("protocol", protocol.into()), ("port", m.to_string().into())]),
                None => t.t("options.torrents.mapFailed", &[("protocol", protocol.into()), ("reason", a.st("error").into())]),
            });
        }
    }
    lines.join(" ")
}

/// `SpeedScheduleSection` for torrents: the alternative speed, when it applies, a switch.
fn speed_schedule(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    p.section(&t.s("options.altSpeed.title"), &t.s("options.altSpeed.help"));
    let Some(state) = cx.data("altSpeed") else {
        p.help("…");
        return;
    };
    let draft = cx.form("g:alt");
    let alt = draft.cloned().unwrap_or_else(|| state.at("settings").clone());
    let windows = alt.arr("windows").to_vec();
    let mode = if alt.st("mode").is_empty() { "normal" } else { alt.st("mode") };
    let valid = mode != "scheduled" || (!windows.is_empty() && windows.iter().all(|w| w.arr("days").iter().any(|d| d.as_bool() == Some(true))));
    let active = state.bo("active");
    let mut status = t.s(if active { "options.altSpeed.onNow" } else { "options.altSpeed.offNow" });
    if let Some(n) = state.at("next_change_unix").as_i64() {
        status = format!("{status} {}", t.t("options.altSpeed.nextChange", &[("when", crate::dates::date_time(n * 1000, t.locale).into())]));
    }
    p.help(&status);
    p.actions(vec![button("alt.flip", &t.s(if active { "options.altSpeed.switchOff" } else { "options.altSpeed.switchOn" })).small().on(!busy && draft.is_none())]);
    let modes = ["normal", "alternative", "scheduled"];
    p.field(&t.s("options.altSpeed.mode"), vec![select("alt.mode", &t.s("options.altSpeed.mode"), modes.iter().map(|m| t.s(&format!("options.altSpeed.mode.{m}"))).collect(), modes.iter().position(|m| *m == mode).unwrap_or(0)).on(!busy)], &t.s("options.altSpeed.modeHelp"), "");
    p.pair(
        (&t.s("options.altSpeed.download"), vec![speed_select("alt.down", &t.s("options.altSpeed.download"), t, alt.un("download_bps"), None, !busy)], "", ""),
        Some((&t.s("options.altSpeed.upload"), vec![speed_select("alt.up", &t.s("options.altSpeed.upload"), t, alt.un("upload_bps"), None, !busy)], "", "")),
    );
    if mode == "scheduled" {
        p.sub_begin();
        for (i, w) in windows.iter().enumerate() {
            let mut line: Vec<OptCtl> = (0..7).map(|d| checkbox(&format!("alt.day:{i}:{d}"), &crate::dates::weekday_short(d, t.locale), w.arr("days").get(d as usize).and_then(Value::as_bool).unwrap_or(false)).on(!busy).gap(if d == 0 { 0.0 } else { 4.0 })).collect();
            line.push(input(&format!("alt.from:{i}"), &t.s("options.altSpeed.from"), &cx.draft(&format!("alt.from:{i}"), &hhmm(w.un("from").unwrap_or(0)))).ltr().narrow().on(!busy).gap(4.0));
            line.push(text("–").gap(4.0));
            line.push(input(&format!("alt.to:{i}"), &t.s("options.altSpeed.to"), &cx.draft(&format!("alt.to:{i}"), &hhmm(w.un("to").unwrap_or(0)))).ltr().narrow().on(!busy).gap(4.0));
            line.push(icon_button(&format!("alt.remove:{i}"), "trash", &t.s("common.remove")).on(!busy).gap(4.0));
            p.line(line, 0);
        }
        p.line(vec![button("alt.add", &t.s("options.altSpeed.addWindow")).icon("plus").small().on(!busy && windows.len() < 32)], 0);
        p.help(&t.s("options.altSpeed.scheduleHelp"));
        if !valid {
            p.help_tone(&t.s("options.altSpeed.needDays"), 4);
        }
        p.sub_end();
    }
    if draft.is_some() {
        p.actions(vec![button("alt.cancel", &t.s("common.cancel")), button("alt.save", &t.s("common.save")).primary().on(!busy && valid)]);
    }
}

/// The category whose torrent rules are shown, and its rules as edited.
fn cat_form(cx: &Cx) -> Value {
    if let Some(d) = cx.form("g:ctr") {
        return d.clone();
    }
    let cats = cx.snap.arr("categories");
    let c = cx.form("ctrCat").and_then(Value::as_str).and_then(|id| cats.iter().find(|c| c.st("id") == id)).or(cats.first());
    json!({ "id": c.map(|c| c.st("id")).unwrap_or(""), "policy": c.map(|c| c.at("torrent").clone()).filter(|v| !v.is_null()).unwrap_or(json!({})), "existing": false })
}

/// A ratio or a time the engine would not take is never saved as 0 (GUI-058).
fn cat_valid(d: &Value) -> (bool, bool) {
    let pol = d.at("policy");
    let m = pol.st("seed_mode");
    let r = pol.un("seed_ratio_x100").unwrap_or(100);
    let mins = pol.un("seed_minutes").unwrap_or(60);
    (m != "ratio" || (10..=10000).contains(&r), m != "time" || (1..=10080).contains(&mins))
}

pub fn media(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    let h = cx.data("helpers");
    p.section(&t.s("media.title"), &t.s("media.help"));
    p.table_begin();
    for (label, key, uses) in [("FFmpeg", "ffmpeg", "media.ffmpegUses"), ("yt-dlp", "yt_dlp", "media.ytDlpUses")] {
        let st = h.map(|h| h.at(key));
        let state = match st {
            None => "…".to_string(),
            Some(s) => match s.st("status") {
                "ready" => t.t("media.ready", &[("version", s.st("version").into())]),
                "missing" => t.s("media.missing"),
                "not_approved" => t.s("media.notApproved"),
                _ => t.s("media.unusable"),
            },
        };
        let detail = st.filter(|s| s.st("status") != "ready").map(|s| s.st("detail").to_string()).unwrap_or_default();
        // .lt-row's three tracks (1.3fr, 1fr, auto): the empty third still has its gap before it
        p.table_row(cells(vec![text(label).truncate().fr(1.3), stack(state, detail, 4, t.s(uses)).fr(1.0), text("")]), false);
    }
    p.table_end();
    if let Some(acc) = h.map(|h| h.arr("accepted")).filter(|a| !a.is_empty()) {
        let list: Vec<&str> = acc.iter().filter_map(Value::as_str).collect();
        p.help(&format!("{} {}", t.s("media.accepted"), t.ltr(&list.join(" · "))));
    }
    p.section(&t.s("media.siteReader.title"), &t.s("media.siteReader.help"));
    let r = cx.data("reader");
    let line = match r {
        None => "…".to_string(),
        Some(r) => {
            let v = if !r.st("active").is_empty() { r.st("active") } else if !r.st("installed").is_empty() { r.st("installed") } else { "—" };
            let how = t.s(if !r.st("active").is_empty() { "media.siteReader.updated" } else { "media.siteReader.installedWith" });
            t.t("media.siteReader.inUse", &[("version", format!("{v} ({how})").into())])
        }
    };
    p.help(&line);
    if let Some(v) = r.map(|r| r.st("available")).filter(|v| !v.is_empty()) {
        p.help(&format!("{}: {}", t.s("update.new"), t.ltr(v)));
    }
    if r.is_some_and(|r| !r.bo("can_update")) {
        p.help(&t.s("media.siteReader.unavailable"));
    }
    p.actions(vec![
        button("media.check", &t.s("media.siteReader.check")).on(!busy && r.is_some_and(|r| r.bo("can_update"))),
        button("media.rollBack", &t.s("media.siteReader.rollBack")).on(!busy && r.is_some_and(|r| !r.st("active").is_empty())),
    ]);
    p.section(&t.s("media.folder"), &t.s("media.folderHelp"));
    let folder = h.map(|h| h.st("folder")).unwrap_or("");
    p.field(&t.s("media.folder"), vec![input("media.folderBox", &t.s("media.folder"), folder).ltr().placeholder(&t.s("media.noFolder")).readonly(), button("media.browse", &t.s("common.browse")).icon("folder-open").on(!busy).gap(8.0)], "", "");
    p.actions(vec![button("media.clear", &t.s("media.clear")).on(!busy && !folder.is_empty()), button("media.refresh", &t.s("media.check")).on(!busy)]);
}

/// Forms with unsaved input: the alternative speed's, a category's torrent rules.
pub fn dirty(cx: &Cx) -> bool {
    cx.form("g:alt").is_some() || cx.form("g:ctr").is_some_and(|d| {
        let id = d.st("id");
        let saved = cx.snap.arr("categories").iter().find(|c| c.st("id") == id).map(|c| c.at("torrent").clone()).filter(|v| !v.is_null()).unwrap_or(json!({}));
        *d.at("policy") != saved
    })
}

fn alt_base(c: &Ctl) -> Value {
    c.data.borrow().get("altSpeed").map(|s| s.at("settings").clone()).unwrap_or(json!({ "mode": "normal", "windows": [] }))
}

fn edit_alt(c: &Rc<Ctl>, f: impl FnOnce(&mut Value)) {
    let existing = c.st.borrow().forms.get("g:alt").cloned();
    let mut d = existing.unwrap_or_else(|| alt_base(c));
    f(&mut d);
    c.st.borrow_mut().forms.insert("g:alt".into(), d);
    c.refresh();
}

fn ctr_base(c: &Ctl) -> Value {
    let snap = c.snap.borrow();
    let prefs = super::read_prefs(app::prefs());
    let data = c.data.borrow();
    let st = c.st.borrow();
    let t = app::lang();
    let cx = Cx { t: &t, snap: &snap, s: snap.at("settings"), prefs: &prefs, level: 1, data: &data, st: &st, busy: false, page: "torrents" };
    cat_form(&cx)
}

fn edit_ctr(c: &Rc<Ctl>, f: impl FnOnce(&mut Value)) {
    let mut d = ctr_base(c);
    f(&mut d);
    c.st.borrow_mut().forms.insert("g:ctr".into(), d);
    c.refresh();
}

/// Save the seeding policy; a refusal is said at its field and the stored values come back (GUI-080).
fn save_seed(c: &Rc<Ctl>, next: Value) {
    let core = app::core();
    c.field_run("seed", async move { core.set_seeding_policy(from_json(next)?).await.map_err(Into::into) }, |c, _| {
        c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("seed."));
    });
}

pub fn act(c: &Rc<Ctl>, id: &str, v: &str) -> bool {
    let core = app::core();
    let t = app::lang();
    let s = || c.snap.borrow().at("settings").clone();
    // ── browser policy ──
    let set_policy = |c: &Rc<Ctl>, f: &dyn Fn(&mut BridgePolicy)| {
        let Ok(b) = bridge() else { return };
        let mut p = b.policy();
        f(&mut p);
        match b.set_policy(p) {
            Ok(()) => {
                c.data.borrow_mut().remove("policyError");
            }
            Err(e) => {
                let t = app::lang();
                c.data.borrow_mut().insert("policyError", Value::String(super::command_error(&t, &io_error(e))));
            }
        }
        c.data.borrow_mut().insert("policy", serde_json::to_value(b.policy()).unwrap_or_default());
        c.refresh();
    };
    if let Some(b) = id.strip_prefix("browser.accept:") {
        let want = on(v);
        let kind: Option<voltget_browser::protocol::BrowserKind> = serde_json::from_value(json!(b)).ok();
        if let Some(k) = kind {
            set_policy(c, &|p| {
                p.refused_browsers.retain(|x| *x != k);
                if !want {
                    p.refused_browsers.push(k);
                }
            });
        }
        return true;
    }
    if let Some(h) = id.strip_prefix("quick.forget:") {
        let left: Vec<Value> = app::prefs().get("quickDownloadSites").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter(|x| x.as_str() != Some(h)).collect();
        c.set_pref("quickDownloadSites", Value::Array(left));
        return true;
    }
    if let Some(h) = id.strip_prefix("trusted.forget:") {
        if let Ok(b) = bridge() {
            if let Err(e) = b.forget_http_site(h) {
                c.data.borrow_mut().insert("policyError", Value::String(super::command_error(&t, &UiError { kind: "store", message: e.to_string() })));
            }
            c.data.borrow_mut().insert("trusted", serde_json::to_value(b.trusted_http_sites()).unwrap_or_default());
            c.refresh();
        }
        return true;
    }
    if let Some(k) = id.strip_prefix("clip:") {
        if let Some(text_) = after(v, "blur:") {
            // what the shell would refuse is said, never dropped quietly (GUI-077)
            let (kept, long, many) = exclusion_entries(text_);
            let mut why = Vec::new();
            if long > 0 {
                why.push(t.t("options.clipboard.tooLong", &[("count", long.into()), ("max", 128u64.into())]));
            }
            if many > 0 {
                why.push(t.t("options.clipboard.tooMany", &[("count", many.into()), ("max", 64u64.into())]));
            }
            {
                let mut st = c.st.borrow_mut();
                st.drafts.remove(id);
                if why.is_empty() {
                    st.errors.remove(id);
                } else {
                    st.errors.insert(id.to_string(), why.join(" "));
                }
            }
            c.set_pref(k, Value::Array(kept.into_iter().map(Value::String).collect()));
        }
        return true;
    }
    for (prefix, on_) in [("winint.register:", Some(true)), ("winint.unregister:", Some(false)), ("winint.repair:", None)] {
        let Some(a) = id.strip_prefix(prefix) else { continue };
        let assoc: crate::protocol::Association = match serde_json::from_value(json!(a)) {
            Ok(x) => x,
            Err(_) => return true,
        };
        let go = move |c: &Rc<Ctl>| {
            c.run(
                async move {
                    match on_ {
                        Some(on) => crate::protocol::windows_integration_set(assoc, on).await,
                        None => crate::protocol::windows_integration_repair(assoc).await,
                    }
                },
                |c, st| {
                    c.data.borrow_mut().insert("winint", serde_json::to_value(st).unwrap_or_default());
                },
            );
        };
        if on_ == Some(false) {
            // what Explorer and the browser do with magnets and .torrent files changes for every copy: asked first
            let label = if a == "magnet" { t.s("options.windows.magnet") } else { t.t("options.windows.torrent", &[("ext", t.ltr(".torrent").into())]) };
            let me = Rc::downgrade(c);
            c.ask(
                Ask { title: t.t("options.windows.unregisterTitle", &[("what", label.into())]), body: t.s("options.windows.unregisterBody"), tone: 1, buttons: vec![(t.s("common.cancel"), 0), (t.s("options.windows.unregister"), 3)], cancel: 0, ..Default::default() },
                Box::new(move |i| {
                    if let (1, Some(c)) = (i, me.upgrade()) {
                        go(&c);
                    }
                }),
            );
        } else {
            go(c);
        }
        return true;
    }
    if let Some(rest) = id.strip_prefix("alt.day:") {
        let (i, d) = rest.split_once(':').unwrap_or(("0", "0"));
        let (i, d): (usize, usize) = (i.parse().unwrap_or(0), d.parse().unwrap_or(0));
        let want = on(v);
        edit_alt(c, move |a| {
            if let Some(w) = a["windows"].get_mut(i) {
                w["days"][d] = want.into();
            }
        });
        return true;
    }
    for key in ["alt.from:", "alt.to:"] {
        let Some(i) = id.strip_prefix(key) else { continue };
        let i: usize = i.parse().unwrap_or(0);
        if let Some(text_) = after(v, "blur:").or_else(|| after(v, "accept:")) {
            c.st.borrow_mut().drafts.remove(id);
            if let Some(m) = crate::dates::parse_time(text_) {
                let field = if key == "alt.from:" { "from" } else { "to" };
                edit_alt(c, move |a| {
                    if let Some(w) = a["windows"].get_mut(i) {
                        w[field] = m.into();
                    }
                });
            } else {
                c.refresh();
            }
        }
        return true;
    }
    if let Some(i) = id.strip_prefix("alt.remove:") {
        let i: usize = i.parse().unwrap_or(0);
        edit_alt(c, move |a| {
            if let Some(ws) = a["windows"].as_array_mut() {
                if i < ws.len() {
                    ws.remove(i);
                }
            }
        });
        return true;
    }
    match id {
        "browser.center" => crate::windows::open_tool("browser", None),
        "browser.private" => {
            let want = on(v);
            set_policy(c, &|p| p.allow_private = want);
        }
        "winint.defaults" => {
            c.run(async { Ok::<bool, UiError>(crate::protocol::windows_integration_open_defaults().await) }, |_, _| {});
        }
        // ── torrents ──
        "seed.mode" => {
            let mut pol = s().at("seeding").clone();
            pol["mode"] = SEED_MODES[v.parse::<usize>().unwrap_or(0).min(3)].into();
            save_seed(c, pol);
        }
        "seed.ratio" | "seed.minutes" | "seed.max" => {
            // committed when the field loses focus, as the reference (onBlur): Enter does nothing there
            let Some(text_) = after(v, "blur:") else { return true };
            let mut pol = s().at("seeding").clone();
            match id {
                "seed.ratio" => match text_.trim().parse::<f64>() {
                    Ok(r) if (0.1..=100.0).contains(&r) && Some(r) != pol.fl("ratio") => pol["ratio"] = r.into(),
                    _ => return true,
                },
                "seed.minutes" => match text_.trim().parse::<u64>() {
                    Ok(m) if (1..=10080).contains(&m) && Some(m) != pol.un("minutes") => pol["minutes"] = m.into(),
                    _ => return true,
                },
                _ => {
                    // empty: no limit; what is not a number stays in its box, marked, and is not sent
                    let Ok(n) = max_active_of(text_) else {
                        c.refresh();
                        return true;
                    };
                    if n == pol.un("max_active") {
                        return true;
                    }
                    pol["max_active"] = n.map(Value::from).unwrap_or(Value::Null);
                }
            }
            save_seed(c, pol);
        }
        "torrent.forwarding" => {
            let want = on(v);
            c.run(async move { core.set_torrent_port_forwarding(want).await.map_err(Into::into) }, |_, _| {});
        }
        "torrent.port" => {
            // committed when the field loses focus, as the reference (onBlur): Enter does nothing there
            let Some(text_) = after(v, "blur:") else { return true };
            let next = if text_.trim().is_empty() { None } else { text_.trim().parse::<f64>().ok().map(|n| n.round() as u64) };
            if next == s().un("torrent_listen_port") {
                c.st.borrow_mut().drafts.remove(id);
                return true;
            }
            let port = next.map(|n| n.min(65535) as u16);
            let bad = next.is_some_and(|n| n > 65535) || (!text_.trim().is_empty() && next.is_none());
            c.field_run(
                "torrent.port",
                async move {
                    if bad {
                        // the reference's command takes a u16: Tauri refuses the call before the Core sees
                        // it, not as a bridge error, so the field says the generic sentence
                        return Err(UiError { kind: "invalid_args", message: "not a port".into() });
                    }
                    core.set_torrent_listen_port(port).await.map_err(Into::into)
                },
                |c, _| {
                    c.st.borrow_mut().drafts.remove("torrent.port");
                },
            );
        }
        "tnet.conns" | "tnet.slots" => {
            let Some(_) = after(v, "blur:") else { return true };
            c.st.borrow_mut().touched.insert("tnet".into());
            let st = s();
            let get = |k: &str, saved: Option<u64>| c.st.borrow().drafts.get(k).cloned().unwrap_or_else(|| saved.map(|n| n.to_string()).unwrap_or_default());
            let conns = count_or_null(&get("tnet.conns", st.un("torrent_connections_limit")), 2);
            let slots = count_or_null(&get("tnet.slots", st.un("torrent_upload_slots")), 1);
            match (conns, slots) {
                (Ok(cn), Ok(sl)) if cn != st.un("torrent_connections_limit") || sl != st.un("torrent_upload_slots") => {
                    c.run(async move { core.set_torrent_connection_limits(cn.map(|n| n as u32), sl.map(|n| n as u32)).await.map_err(Into::into) }, |c, _| {
                        c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("tnet."));
                    });
                }
                _ => c.refresh(),
            }
        }
        "tnet.enc" => {
            let e = ["allow", "prefer", "require"][v.parse::<usize>().unwrap_or(0).min(2)];
            c.run(async move { core.set_torrent_encryption(from_json(json!(e))?).await.map_err(Into::into) }, |_, _| {});
        }
        "tnet.ipLoad" => {
            c.pick(rfd::FileDialog::new().add_filter("IP filter", &["dat", "p2p", "txt"]).add_filter("*", &["*"]), crate::aside::Ask::File, move |c, file| {
                c.run(
                    async move {
                        let len = std::fs::metadata(&file).map_err(io_error)?.len();
                        if len > 32 * 1024 * 1024 {
                            return Err(UiError { kind: "too_large", message: "the file is larger than 32 MB".into() });
                        }
                        let text_ = String::from_utf8_lossy(&std::fs::read(&file).map_err(io_error)?).into_owned();
                        core.set_torrent_ip_filter(Some(text_)).await.map(|_| ()).map_err(Into::into)
                    },
                    |_, _| {},
                );
            });
        }
        "tnet.ipRemove" => {
            c.run(async move { core.set_torrent_ip_filter(None).await.map(|_| ()).map_err(Into::into) }, |_, _| {});
        }
        "alt.flip" => {
            let active = c.data.borrow().get("altSpeed").is_some_and(|a| a.bo("active"));
            c.run(async move { core.switch_torrent_alt_speed(!active).await.map_err(Into::into) }, |c, _| c.load("torrents"));
        }
        "alt.mode" => {
            let m = ["normal", "alternative", "scheduled"][v.parse::<usize>().unwrap_or(0).min(2)];
            edit_alt(c, move |a| a["mode"] = m.into());
        }
        "alt.down" | "alt.up" => {
            let field = if id == "alt.down" { "download_bps" } else { "upload_bps" };
            let cur = c.st.borrow().forms.get("g:alt").cloned().unwrap_or_else(|| alt_base(c));
            let vals = speed_choices(cur.un(field));
            let i: usize = v.parse().unwrap_or(0);
            let want = if i == 0 { Value::Null } else { vals.get(i - 1).copied().map(Value::from).unwrap_or(Value::Null) };
            edit_alt(c, move |a| a[field] = want);
        }
        "alt.add" => edit_alt(c, |a| {
            let w = json!({ "days": [true, true, true, true, true, false, false], "from": 9 * 60, "to": 17 * 60 });
            match a["windows"].as_array_mut() {
                Some(ws) => ws.push(w),
                None => a["windows"] = json!([w]),
            }
        }),
        "alt.cancel" => {
            c.st.borrow_mut().forms.remove("g:alt");
            c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("alt."));
            c.refresh();
        }
        "alt.save" => {
            let Some(mut d) = c.st.borrow().forms.get("g:alt").cloned() else { return true };
            d["override_until"] = Value::Null;
            c.run(async move { core.set_torrent_alt_speed(from_json(d)?).await.map_err(Into::into) }, |c, _| {
                c.st.borrow_mut().forms.remove("g:alt");
                c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("alt."));
                c.load("torrents");
            });
        }
        "ctr.cat" => {
            let id = c.snap.borrow().arr("categories").get(v.parse::<usize>().unwrap_or(0)).map(|x| x.st("id").to_string()).unwrap_or_default();
            let mut st = c.st.borrow_mut();
            st.forms.remove("g:ctr");
            st.forms.insert("ctrCat".into(), id.into());
            st.drafts.retain(|k, _| !k.starts_with("ctr."));
            drop(st);
            c.refresh();
        }
        "ctr.down" | "ctr.up" => {
            let field = if id == "ctr.down" { "download_limit_bps" } else { "upload_limit_bps" };
            let i: usize = v.parse().unwrap_or(0);
            edit_ctr(c, move |d| {
                let vals = speed_choices(d.at("policy").un(field));
                d["policy"][field] = if i == 0 { Value::Null } else { vals.get(i - 1).copied().map(Value::from).unwrap_or(Value::Null) };
            });
        }
        "ctr.mode" => {
            let i: usize = v.parse().unwrap_or(0);
            edit_ctr(c, move |d| d["policy"]["seed_mode"] = if i == 0 { Value::Null } else { SEED_MODES[(i - 1).min(3)].into() });
        }
        "ctr.ratio" | "ctr.minutes" => {
            let Some(text_) = after(v, "edit:") else { return true };
            let text_ = text_.to_string();
            let ratio = id == "ctr.ratio";
            edit_ctr(c, move |d| {
                if ratio {
                    d["policy"]["seed_ratio_x100"] = (text_.trim().parse::<f64>().unwrap_or(0.0) * 100.0).round().max(0.0).into();
                } else {
                    d["policy"]["seed_minutes"] = text_.trim().parse::<f64>().unwrap_or(0.0).round().max(0.0).into();
                }
            });
        }
        "ctr.existing" => {
            let want = on(v);
            edit_ctr(c, move |d| d["existing"] = want.into());
        }
        "ctr.save" => {
            let d = ctr_base(c);
            let (rok, mok) = cat_valid(&d);
            if !rok || !mok {
                return true;
            }
            let cat = d.st("id").to_string();
            let existing = d.bo("existing");
            let pol = d.at("policy").clone();
            let empty = pol.as_object().is_none_or(|o| o.values().all(Value::is_null));
            c.run(
                async move {
                    let p = if empty { None } else { Some(from_json(pol)?) };
                    core.set_category_torrent_policy(&cat, p, existing).await.map_err(Into::into)
                },
                |c, _| {
                    c.st.borrow_mut().forms.remove("g:ctr");
                    c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("ctr."));
                },
            );
        }
        // ── media ──
        "media.check" => {
            c.run(async move { core.update_site_reader().await.map_err(Into::into) }, |c, r| {
                let r = serde_json::to_value(r).unwrap_or_default();
                let t = app::lang();
                c.toast(if r.st("result") == "current" { t.s("media.siteReader.current") } else { t.t("media.siteReader.installedVersion", &[("version", r.st("version").into())]) }, 0);
                c.load("media");
            });
        }
        "media.rollBack" => {
            c.run(async move { core.roll_back_site_reader().await.map_err(Into::into) }, |c, _| c.load("media"));
        }
        "media.browse" => {
            let start = c.data.borrow().get("helpers").map(|h| h.st("folder").to_string()).unwrap_or_default();
            let mut d = rfd::FileDialog::new();
            if std::path::Path::new(&start).is_dir() {
                d = d.set_directory(&start);
            }
            c.pick(d, crate::aside::Ask::Folder, move |c, f| {
                let f = f.to_string_lossy().to_string();
                c.run(async move { core.set_helpers_dir(Some(f)).await.map_err(Into::into) }, |c, h| {
                    c.data.borrow_mut().insert("helpers", serde_json::to_value(h).unwrap_or_default());
                });
            });
        }
        "media.clear" => {
            c.run(async move { core.set_helpers_dir(None).await.map_err(Into::into) }, |c, h| {
                c.data.borrow_mut().insert("helpers", serde_json::to_value(h).unwrap_or_default());
            });
        }
        "media.refresh" => {
            c.run(async move { Ok::<_, UiError>(core.refresh_media_helpers().await) }, |c, h| {
                c.data.borrow_mut().insert("helpers", serde_json::to_value(h).unwrap_or_default());
            });
        }
        "media.folderBox" => {}
        _ => {
            if id.starts_with("seed.") || id.starts_with("tnet.") || id.starts_with("ctr.") || id.starts_with("alt.") {
                return true;
            }
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::Model;

    /// Round 98 (O14): "Torrents seeding at once" that is not a number is said at its box and never saved.
    /// Before, "five" or "3 torrents" was saved as no limit and the box went empty.
    #[test]
    fn a_seeding_count_that_is_not_a_number_is_said_not_saved_as_no_limit() {
        assert_eq!(max_active_of(""), Ok(None), "empty: no limit, as the page says");
        assert_eq!(max_active_of(" 3 "), Ok(Some(3)));
        assert_eq!(max_active_of("2.6"), Ok(Some(3)), "rounded, as the reference rounds it");
        for bad in ["five", "3 torrents", "-1", "NaN", "inf", "1,5"] {
            assert_eq!(max_active_of(bad), Err(()), "{bad}");
        }
        // the handler sends nothing for it
        let src = include_str!("pages_sources.rs").replace("\r\n", "\n");
        let arm = &src[src.find("\"seed.ratio\" | \"seed.minutes\" | \"seed.max\" =>").expect("the arm")..src.find("\"torrent.forwarding\" =>").expect("the next arm")];
        assert!(arm.contains("let Ok(n) = max_active_of(text_) else"), "{arm}");

        // the page: the box marked, the sentence under it, while what was typed is not a number
        let t = Lang::new("en");
        let snap = json!({ "settings": { "seeding": { "mode": "ratio", "ratio": 1.0, "minutes": 60, "max_active": 3 } } });
        let (prefs, data) = (serde_json::Map::new(), std::collections::HashMap::new());
        let row_of = |typed: Option<&str>| {
            let mut st = crate::options::St::default();
            if let Some(x) = typed {
                st.drafts.insert("seed.max".into(), x.into());
            }
            let cx = Cx { t: &t, snap: &snap, s: snap.at("settings"), prefs: &prefs, level: 1, data: &data, st: &st, busy: false, page: "torrents" };
            let mut p = Page::new();
            torrents(&mut p, &cx);
            let row = p.rows.into_iter().find(|r| r.ctls.iter().any(|c| c.id == "seed.max")).expect("the box's row");
            let the_box = row.ctls.iter().find(|c| c.id == "seed.max").expect("the box");
            let under: Vec<String> = row.ctls_b.iter().map(|c| c.text.to_string()).collect();
            (the_box.value.to_string(), the_box.invalid, under)
        };
        assert_eq!(row_of(None), ("3".to_string(), false, vec![]), "the stored limit");
        assert_eq!(row_of(Some("5")), ("5".to_string(), false, vec![]));
        assert_eq!(row_of(Some("")), (String::new(), false, vec![]), "emptied: no limit");
        assert_eq!(row_of(Some("five")), ("five".to_string(), true, vec![t.s("speed.customNotNumber")]));
    }
}
