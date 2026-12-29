// SPDX-License-Identifier: AGPL-3.0-only
//! Speed & connections, Networks, Proxy and Data quotas (OptionsPanels.tsx:
//! ConnectionsPanel, DownloadsAtOnceSection, ServerLimitsField,
//! RestoreConnections, NetworksPanel, VoltBoostMemorySection, RetrySection,
//! ProxyPanel; QuotasPanel.tsx).

use std::rc::Rc;

use serde_json::{json, Value};

use super::build::*;
use super::{after, from_json, on, Ask, Ctl, Cx, J};
use crate::app;
use crate::error::UiError;
use crate::i18n::I18n as Lang;

const KB: u64 = 1024;
const MB: u64 = 1024 * 1024;
/// SPEED_PRESETS (model/downloads.ts).
pub const SPEED_PRESETS: [u64; 7] = [512 * KB, MB, 2 * MB, 5 * MB, 10 * MB, 20 * MB, 50 * MB];
const MAX_ACTIVE_DOWNLOADS: u64 = 64;
const DEFAULT_MAX_ACTIVE_DOWNLOADS: u64 = 8;
const MAX_ACTIVE_LIMIT: u64 = 16;
const MAX_CONNECTIONS_PER_DOWNLOAD: u64 = 64;
const GLOBAL_MAX_CHOICES: [u64; 13] = [1, 2, 3, 4, 5, 6, 8, 10, 12, 16, 24, 32, MAX_ACTIVE_DOWNLOADS];
const RETRY_ATTEMPTS: [u64; 6] = [3, 5, 10, 20, 50, 100];
const CEILINGS: [u64; 7] = [0, 2, 4, 8, 16, 32, MAX_CONNECTIONS_PER_DOWNLOAD];
const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * MIB;
const MIN_QUOTA_BYTES: f64 = MIB;

// ── speed limits (model/speedLimit.ts) ──

/// The locale's decimal separator.
fn decimal(locale: &str) -> char {
    crate::i18n::number(1.5, locale, 1).chars().find(|c| !c.is_numeric()).unwrap_or('.')
}

/// `parseAmount`: Arabic-Indic digits read; the locale's separator, a comma or a point, once; no grouping.
fn parse_amount(text: &str, locale: &str) -> Option<f64> {
    let sep = decimal(locale);
    let s: String = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '\u{0660}'..='\u{0669}' => char::from_digit(c as u32 - 0x0660, 10).unwrap(),
            '\u{06F0}'..='\u{06F9}' => char::from_digit(c as u32 - 0x06F0, 10).unwrap(),
            '٫' | ',' => '.',
            c if c == sep => '.',
            c => c,
        })
        .collect();
    let ok = !s.is_empty() && s.matches('.').count() <= 1 && s.chars().all(|c| c.is_ascii_digit() || c == '.') && !s.ends_with('.');
    if ok { s.parse().ok() } else { None }
}

/// `parseLimit`: bytes per second, from 1 KB/s to 10 GB/s.
fn parse_limit(text: &str, unit_mb: bool, locale: &str) -> Option<u64> {
    let n = parse_amount(text, locale)?;
    if n <= 0.0 {
        return None;
    }
    let bps = (n * if unit_mb { MB } else { KB } as f64).round() as u64;
    (KB..=10 * 1024 * MB).contains(&bps).then_some(bps)
}

/// `splitLimit`: the custom box's text (up to two decimals) and its unit.
fn split_limit(bps: Option<u64>, t: &Lang) -> (String, bool) {
    match bps.filter(|b| *b > 0) {
        None => (String::new(), true),
        Some(b) => {
            let mb = b >= MB;
            let mut s = t.num(b as f64 / if mb { MB } else { KB } as f64, 2).replace(|c: char| !c.is_numeric() && c != decimal(t.locale), "");
            if s.contains(decimal(t.locale)) {
                while s.ends_with(|c: char| c.to_digit(10) == Some(0) || c == '٠' || c == '۰') {
                    s.pop();
                }
                if s.ends_with(decimal(t.locale)) {
                    s.pop();
                }
            }
            (s, mb)
        }
    }
}

/// `MoreSettings`: shown at Advanced and above; folded away below it.
fn more_open(cx: &Cx, key: &str, shown: bool) -> bool {
    shown || cx.st.open.get(key).copied().unwrap_or(false)
}

fn global_max(s: &Value) -> Option<u64> {
    // absent from an older Core: its default; null: no cap
    match s.get("max_active_downloads") {
        Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().unwrap_or(DEFAULT_MAX_ACTIVE_DOWNLOADS)),
        None => Some(DEFAULT_MAX_ACTIVE_DOWNLOADS),
    }
}

fn global_choices(g: Option<u64>) -> Vec<Option<u64>> {
    let mut v: Vec<Option<u64>> = GLOBAL_MAX_CHOICES.iter().map(|n| Some(*n)).collect();
    if let Some(g) = g.filter(|g| !GLOBAL_MAX_CHOICES.contains(g)) {
        v.push(Some(g));
    }
    v.push(None);
    v
}

fn upload_choices(up: Option<u64>) -> Vec<Option<u64>> {
    let mut v: Vec<Option<u64>> = vec![None];
    if let Some(u) = up.filter(|u| !SPEED_PRESETS.contains(u)) {
        v.push(Some(u));
    }
    v.extend(SPEED_PRESETS.iter().map(|b| Some(*b)));
    v
}

fn retry_choices(max: u64) -> Vec<u64> {
    let mut v = RETRY_ATTEMPTS.to_vec();
    if !v.contains(&max) {
        v.push(max);
        v.sort();
    }
    v
}

pub fn connections(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let s = cx.s;
    let advanced = cx.shows(1);
    let busy = cx.busy;

    // Bandwidth
    p.section(&t.s("options.connections.speed"), &t.s("options.connections.speedHelp"));
    let limit = s.at("global_limit_bps").as_u64();
    let preset = match limit {
        None => "unlimited".to_string(),
        Some(l) if SPEED_PRESETS.contains(&l) => l.to_string(),
        Some(_) => "custom".to_string(),
    };
    let mode = cx.form("speedMode").and_then(Value::as_str).map(str::to_string).unwrap_or(preset);
    let mut opts = vec![t.s("speed.unlimited")];
    opts.extend(SPEED_PRESETS.iter().map(|b| t.limit_speed(*b)));
    opts.push(t.s("speed.customValue"));
    let cur = if mode == "unlimited" { 0 } else if mode == "custom" { opts.len() - 1 } else { SPEED_PRESETS.iter().position(|b| b.to_string() == mode).map(|i| i + 1).unwrap_or(0) };
    let mut line = vec![select("speed.mode", &t.s("options.connections.speedLimit"), opts, cur).on(!busy)];
    let mut err = String::new();
    if mode == "custom" {
        let (text0, mb0) = split_limit(limit, t);
        let custom = cx.draft("speed.custom", &text0);
        let mb = cx.form("speedUnit").and_then(Value::as_bool).unwrap_or(mb0);
        let parsed = parse_limit(&custom, mb, t.locale);
        let bad = !custom.is_empty() && parsed.is_none();
        if bad {
            err = t.s("options.connections.badLimit");
        }
        line.push(input("speed.custom", &t.s("options.connections.customLimit"), &custom).narrow().ltr().invalid(bad).gap(8.0));
        line.push(select("speed.unit", &t.s("speed.customUnit"), vec!["KB/s".into(), "MB/s".into()], mb as usize).gap(8.0));
        line.push(button("speed.apply", &t.s("common.apply")).on(!busy && parsed.is_some()).gap(8.0));
    }
    p.field(&t.s("options.connections.speedLimit"), line, &t.s("options.connections.speedAlso"), &err);
    let upload = s.at("global_upload_limit_bps").as_u64();
    let uvals = upload_choices(upload);
    let uopts: Vec<String> = uvals.iter().map(|v| v.map(|b| t.limit_speed(b)).unwrap_or_else(|| t.s("speed.unlimited"))).collect();
    p.field(&t.s("options.connections.uploadLimit"), vec![select("speed.upload", &t.s("options.connections.uploadLimit"), uopts, uvals.iter().position(|v| *v == upload).unwrap_or(0)).on(!busy)], &t.s("options.connections.uploadHelp"), "");

    // DownloadsAtOnceSection (GUI-083)
    p.section(&t.s("options.atOnce.title"), &t.s("options.downloads.globalMaxHelp"));
    let global = global_max(s);
    let gvals = global_choices(global);
    let gopts: Vec<String> = gvals.iter().map(|v| v.map(|n| n.to_string()).unwrap_or_else(|| t.s("options.downloads.noGlobalMax"))).collect();
    p.field(&t.s("options.downloads.globalMax"), vec![select("atOnce.global", &t.s("options.downloads.globalMax"), gopts, gvals.iter().position(|v| *v == global).unwrap_or(0)).narrow().on(!busy)], "", "");
    if let Some(m) = cx.snap.arr("queues").iter().find(|q| q.un("id") == Some(1)) {
        let ma = m.un("max_active").unwrap_or(4);
        p.field(&t.s("options.downloads.simultaneous"), vec![select("atOnce.main", &t.s("options.downloads.simultaneous"), (1..=MAX_ACTIVE_LIMIT).map(|n| n.to_string()).collect(), (ma.clamp(1, MAX_ACTIVE_LIMIT) - 1) as usize).narrow().on(!busy)], &t.s("options.downloads.simultaneousHelp"), "");
        let now = match global {
            None => t.t("options.atOnce.nowNoCap", &[("main", ma.into())]),
            Some(g) => t.t("options.atOnce.now", &[("all", g.into()), ("main", ma.min(g).into())]),
        };
        p.help_with(&now, 1, vec![link("atOnce.queues", &t.s("options.atOnce.queues"))]);
    }

    // Acceleration
    let single = s.st("acceleration") != "automatic";
    p.section(&t.s("options.connections.acceleration"), &t.s(if single { "options.connections.singleHelp" } else { "options.connections.accelerationHelp" }));
    p.radio("accel:automatic", &t.s("options.connections.automatic"), !single, !busy);
    p.g(2.0).radio("accel:single_connection", &t.s("options.connections.single"), single, !busy);
    let folded = !advanced;
    let open = more_open(cx, "more:accel", advanced);
    if folded {
        p.summary("more:accel", &t.s("options.moreSettings"), open, true, 6);
    }
    if open {
        // in a fold its blocks are 12 px apart (.opt-more-body), else the section's 6
        let gap = if folded { PAGE_GAP } else { STACK };
        let ceil = s.at("max_connections_per_download").as_u64().unwrap_or(0);
        let copts: Vec<String> = CEILINGS.iter().map(|n| if *n == 0 { t.s("options.connections.automatic") } else { t.num(*n as f64, 0) }).collect();
        p.field(&t.s("options.connections.maxConnections"), vec![select("accel.ceiling", &t.s("options.connections.maxConnections"), copts, CEILINGS.iter().position(|n| *n == ceil).unwrap_or(0)).narrow().on(!busy && !single)], &t.s(if single { "options.connections.unusedSingle" } else { "options.connections.maxConnectionsHelp" }), "");
        // ServerLimitsField
        let saved = format_limits(s.arr("server_limits"));
        let text_ = cx.draft("g:serverLimits", &saved);
        let changed = server_limits_changed(&text_, &saved);
        p.g(gap).field(&t.s("options.connections.serverLimits"), vec![area("g:serverLimits", &t.s("options.connections.serverLimits"), &text_, 3).placeholder("example.com 2")], &t.s("options.connections.serverLimitsHelp"), &cx.err("g:serverLimits"));
        let mut acts = vec![button("serverLimits.save", &t.s("options.connections.serverLimitsSave")).on(!busy && changed)];
        if changed {
            acts.push(text(t.s("options.unsaved")).tone(1));
        }
        p.g(STACK).actions_start(acts);
        p.g(gap).check("http3", &t.s("options.connections.http3"), "", s.bo("http3"), !busy);
        let mut help = t.s("options.connections.http3Help");
        if !s.at("proxy").is_null() && s.bo("http3") {
            help = format!("{help} {}", t.s("options.connections.http3Proxied"));
        }
        p.g(STACK).p_field_help(&help);
        // RC2 issue 12: off unless the user turns it on; says what it costs.
        p.g(gap).check("predownload", &t.s("options.connections.predownload"), "", s.bo("predownload"), !busy);
        p.g(STACK).p_field_help(&t.s("options.connections.predownloadHelp"));
    }

    // MoreSettings at the page's level: what Volt Boost learned, retries
    let open = more_open(cx, "more:conn", advanced);
    if folded {
        p.block(0.0).summary("more:conn", &t.s("options.moreSettings"), open, true, 6);
        p.fresh();
        if open {
            p.g(STACK);
        }
    }
    if open {
        if !single {
            p.section(&t.s("options.connections.memory"), &t.s("options.connections.memoryHelp"));
            let n = cx.data("voltBoost").and_then(|v| v.un("remembered")).unwrap_or(0);
            p.p_plain(&t.t("options.connections.memoryCount", &[("count", n.into())]), 0);
            p.actions(vec![button("voltBoost.forget", &t.s("options.connections.forget")).on(!busy && n > 0)]);
        }
        p.section(&t.s("options.connections.retry"), &t.s("options.connections.retryHelp"));
        let r = s.at("retry");
        let enabled = r.at("enabled").as_bool().unwrap_or(true);
        let max = r.un("max_attempts").unwrap_or(10);
        let vals = retry_choices(max);
        let mut ropts: Vec<String> = vals.iter().map(|n| t.t("options.connections.retryTimes", &[("count", (*n).into())])).collect();
        ropts.push(t.s("options.connections.retryIndefinite"));
        let rcur = if r.bo("indefinite") { vals.len() } else { vals.iter().position(|n| *n == max).unwrap_or(2) };
        p.check("retry.enabled", &t.s("options.connections.retryEnabled"), "", enabled, !busy);
        p.field(&t.s("options.connections.retryAttempts"), vec![select("retry.attempts", &t.s("options.connections.retryAttempts"), ropts, rcur).on(!busy && enabled)], &t.s("options.connections.retryAttemptsHelp"), "");
    }

    // RestoreConnections
    let none = restore_work(cx.s).is_empty();
    p.block(8.0).line(vec![button("restoreConnections", &t.s("options.restore")).ghost().small().on(!busy && !none)], 0);
}

/// `formatServerLimits`.
fn format_limits(l: &[Value]) -> String {
    l.iter().map(|x| format!("{} {}", x.st("site"), x.un("max_connections").unwrap_or(0))).collect::<Vec<_>>().join("\n")
}

/// `parseServerLimits`: "site n" per line; a line without a trailing number goes with 0, for the Core to refuse.
fn parse_limits(text: &str) -> Vec<(String, u64)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|line| {
            let digits = line.len() - line.trim_end_matches(|c: char| c.is_ascii_digit()).len();
            let head = &line[..line.len() - digits];
            let site = head.trim_end_matches(|c: char| c.is_whitespace() || c == '=');
            if digits > 0 && site.len() < head.len() {
                (site.trim().to_string(), line[line.len() - digits..].parse().unwrap_or(0))
            } else {
                (line.to_string(), 0)
            }
        })
        .collect()
}

/// `keptSite`: as the Core keeps a site — folded, without `*.` or outer dots.
fn kept_site(s: &str) -> String {
    let mut x = s.trim().to_lowercase();
    while let Some(r) = x.strip_prefix("*.") {
        x = r.to_string();
    }
    x.trim_start_matches('.').trim_end_matches('.').to_string()
}

fn server_limits_changed(text: &str, saved: &str) -> bool {
    parse_limits(text).iter().map(|(s, n)| format!("{} {n}", kept_site(s))).collect::<Vec<_>>().join("\n") != saved
}

/// What "Restore Defaults" would change, by the name the list says (GUI-088).
fn restore_work(s: &Value) -> Vec<(&'static str, &'static str)> {
    let mut w = Vec::new();
    if !s.at("global_limit_bps").is_null() {
        w.push(("speed", "options.connections.speedLimit"));
    }
    if !s.at("global_upload_limit_bps").is_null() {
        w.push(("upload", "options.connections.uploadLimit"));
    }
    if s.st("acceleration") != "automatic" {
        w.push(("accel", "options.connections.acceleration"));
    }
    if !s.at("max_connections_per_download").is_null() {
        w.push(("ceiling", "options.connections.maxConnections"));
    }
    if !s.arr("server_limits").is_empty() {
        w.push(("servers", "options.connections.serverLimits"));
    }
    if s.bo("http3") {
        w.push(("http3", "options.connections.http3"));
    }
    let d = s.at("default_interfaces");
    if !d.arr("excluded").is_empty() || !d.at("pinned").is_null() {
        w.push(("networks", "options.connections.networks"));
    }
    if s.st("metered_networks") != "ask" {
        w.push(("metered", "options.connections.meteredPolicy"));
    }
    let r = s.at("retry");
    if r.is_object() && (r.at("enabled").as_bool() != Some(true) || r.un("max_attempts") != Some(10) || r.bo("indefinite")) {
        w.push(("retry", "options.connections.retry"));
    }
    w
}

// ── Networks (model/adapters.ts) ──

fn selectable(i: &Value) -> bool {
    i.bo("usable") && i.bo("multiwan_eligible") && matches!(i.st("kind"), "wifi" | "ethernet" | "mobile")
}

fn kind_key(i: &Value) -> &'static str {
    let k = i.st("kind");
    if matches!(k, "wifi" | "ethernet" | "mobile") && !i.bo("multiwan_eligible") {
        return "netx.kind.virtual";
    }
    match k {
        "ethernet" => "netx.kind.ethernet",
        "wifi" => "netx.kind.wifi",
        "mobile" => "netx.kind.mobile",
        "vpn" => "netx.kind.vpn",
        "virtual" => "netx.kind.virtual",
        "tunnel" => "netx.kind.tunnel",
        "loopback" => "netx.kind.loopback",
        _ => "netx.kind.other",
    }
}

pub fn networks(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let s = cx.s;
    let busy = cx.busy;
    let single = s.st("acceleration") != "automatic";
    let d = s.at("default_interfaces");
    let never: Vec<u64> = d.arr("excluded").iter().filter_map(Value::as_u64).collect();
    let ifs = cx.snap.arr("interfaces");
    let id_of = |i: &Value| i.un("id").unwrap_or(u64::MAX);
    // connected Wi-Fi and Ethernet adapters, and any other while a saved "never" names it
    let nets: Vec<&Value> = ifs.iter().filter(|i| selectable(i) || (i.bo("usable") && i.st("kind") != "vpn" && never.contains(&id_of(i)))).collect();
    let in_use = nets.iter().filter(|i| !never.contains(&id_of(i))).count();
    let vpns: Vec<&Value> = ifs.iter().filter(|i| i.bo("usable") && i.st("kind") == "vpn" && !nets.iter().any(|n| n.at("id") == i.at("id"))).collect();
    p.section(&t.s("options.connections.networks"), &t.s("options.connections.networksHelp"));
    if single {
        p.notice(&t.s("options.connections.networksSingle"), 4);
    }
    // fieldset.plain (8 px above, disabled in single-connection mode); ul.plain-list items 3 px apart
    let row = |p: &mut Page, i: &Value, last: bool, gap: f32| {
        let id = id_of(i);
        let mut muted = String::new();
        if !selectable(i) && i.st("kind") != "vpn" {
            muted.push_str(&format!(" · {}", t.s(kind_key(i))));
        }
        // Linux: no network is known to be metered there, so none is called either
        if super::index::shown::METERED {
            muted.push_str(&format!(" · {}", t.s(if i.st("metered") == "likely_metered" { "options.connections.metered" } else { "options.connections.unmetered" })));
        }
        p.g(gap).check_inline(&format!("net:{id}"), false, !never.contains(&id), !busy && !last && !single, vec![text(i.st("name")), text(muted).tone(1)]).named(&t.t("options.connections.useAdapter", &[("name", i.st("name").into())]));
    };
    if nets.is_empty() {
        p.g(STACK + 8.0).li(&t.s("options.connections.noNetworks"), 1);
    }
    for (k, i) in nets.iter().enumerate() {
        let last = !never.contains(&id_of(i)) && in_use == 1;
        row(p, i, last, if k == 0 { STACK + 8.0 } else { 3.0 });
    }
    if !vpns.is_empty() {
        p.g(12.0).group_head(&t.s("netx.kind.vpn"));
        p.g(2.0).para(&t.s("options.connections.notOffered"), 2, true);
        for (k, i) in vpns.iter().enumerate() {
            row(p, i, false, if k == 0 { 12.0 } else { 3.0 });
        }
    }
    if in_use == 1 {
        p.g(2.0).para(&t.s("options.connections.lastAdapter"), 2, true);
    }
    p.g(if in_use == 1 { 12.0 } else { 2.0 }).para(&t.s("options.connections.neverHelp"), 2, true);
    // Linux: no metered-network rule (Windows says which networks are metered)
    if !super::index::shown::METERED {
        return;
    }
    let pol = [("ask", "options.connections.meteredAsk"), ("never", "options.connections.meteredNever"), ("always", "options.connections.meteredAlways")];
    let cur = pol.iter().position(|x| x.0 == s.st("metered_networks")).unwrap_or(0);
    p.g(12.0).field(&t.s("options.connections.meteredPolicy"), vec![select("metered", &t.s("options.connections.meteredPolicy"), pol.iter().map(|k| t.s(k.1)).collect(), cur).on(!busy && !single)], &t.s("options.connections.meteredHelp"), "");
}

// ── Proxy ──

const PROXY_KINDS: [(&str, &str); 4] = [("http", "HTTP"), ("https", "HTTPS"), ("socks5", "SOCKS5"), ("socks4", "SOCKS4a")];

/// `proxyForm`: the form for the saved proxy (with none, the kept "Connect directly to" list, GUI-078).
fn proxy_saved(s: &Value) -> Value {
    let p = s.at("proxy");
    let mode = if p.is_null() { "none" } else if p.st("kind") == "system" { "system" } else { "manual" };
    let kind = if !p.is_null() && p.st("kind") != "system" { p.st("kind") } else { "http" };
    let port = p.un("port").filter(|n| *n > 0).unwrap_or(8080);
    let list = if p.is_null() { s.arr("proxy_bypass_kept") } else { p.arr("bypass") };
    let bypass: Vec<&str> = list.iter().filter_map(Value::as_str).collect();
    json!({ "mode": mode, "kind": kind, "host": p.st("host"), "port": port.to_string(), "user": p.st("username"), "bypass": bypass.join("\n"), "windowsSignIn": p.bo("windows_sign_in"), "plainGet": p.bo("plain_http_via_get") })
}

fn proxy_form(cx: &Cx) -> Value {
    cx.form("g:proxy").cloned().unwrap_or_else(|| proxy_saved(cx.s))
}

fn bypass_entries(text: &str) -> Vec<String> {
    text.split(['\r', '\n', ';', ',']).map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).collect()
}

/// The saved list a proxy saved now would compare with, as strings.
fn saved_bypass(s: &Value) -> Vec<String> {
    let list = if s.at("proxy").is_null() { s.arr("proxy_bypass_kept") } else { s.at("proxy").arr("bypass") };
    list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()
}

pub fn proxy(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    let f = proxy_form(cx);
    let saved = cx.s.at("proxy");
    let mode = f.st("mode");
    let kind = f.st("kind");
    let manual = mode == "manual";
    let http = kind == "http" || kind == "https";
    let password = cx.draft("g:proxyPass", "");
    let dirty = dirty_proxy(cx);
    let kept = saved_bypass(cx.s);
    p.section(&t.s("options.proxy.title"), &t.s("options.proxy.help"));
    p.radio("proxy.mode:none", &t.s("options.proxy.none"), mode == "none", true);
    if mode == "none" && !kept.is_empty() {
        p.g(2.0).para(&t.s("options.proxy.noneKeepsBypass"), 2, true);
        for (i, e) in kept.iter().enumerate() {
            p.g(if i == 0 { 0.0 } else { 3.0 }).para(e, 2, true);
        }
    }
    p.g(2.0).radio("proxy.mode:system", &t.s("options.proxy.system"), mode == "system", true);
    p.g(2.0).radio("proxy.mode:manual", &t.s("options.proxy.use"), manual, true);
    if mode == "system" {
        p.p_field_help(&t.s("options.proxy.systemHelp"));
    }
    if manual {
        let k = PROXY_KINDS.iter().position(|x| x.0 == kind).unwrap_or(0);
        p.field(&t.s("options.proxy.type"), vec![select("proxy.kind", &t.s("options.proxy.type"), PROXY_KINDS.iter().map(|x| x.1.to_string()).collect(), k).narrow()], &if kind == "https" { t.s("options.proxy.httpsHelp") } else { String::new() }, "");
        p.field(&t.s("options.proxy.host"), vec![input("proxy.host", &t.s("options.proxy.host"), f.st("host")).ltr().placeholder("proxy.example")], "", &cx.err("g:proxy"));
        p.field(&t.s("options.proxy.port"), vec![input("proxy.port", &t.s("options.proxy.port"), f.st("port")).ltr().narrow()], "", "");
        p.field(&t.s("options.proxy.user"), vec![input("proxy.user", &t.s("options.proxy.user"), f.st("user")).ltr()], "", "");
        if kind == "socks4" {
            p.p_field_help(&t.s("options.proxy.socks4User"));
        } else {
            let has = saved.bo("has_password");
            let ph = if has { "••••••••".to_string() } else { t.s("options.proxy.passwordNone") };
            p.field(&t.s("options.proxy.password"), vec![input("g:proxyPass", &t.s("options.proxy.password"), &password).ltr().secret().placeholder(&ph)], &if has { t.s("options.proxy.passwordSaved") } else { String::new() }, "");
        }
        // Linux: no Windows sign-in (SSPI) for a proxy
        if http && super::index::shown::WINDOWS_SIGN_IN {
            p.check("proxy.windowsSignIn", &t.s("options.proxy.windowsSignIn"), &t.s("options.proxy.windowsSignInHelp"), f.bo("windowsSignIn"), true);
        }
        if http {
            p.check("proxy.plainGet", &t.s("options.proxy.plainGet"), &t.s("options.proxy.plainGetHelp"), f.bo("plainGet"), true);
        }
    }
    if mode != "none" {
        p.field(&t.s("options.proxy.bypass"), vec![area("proxy.bypass", &t.s("options.proxy.bypass"), f.st("bypass"), 3).placeholder("*.intranet.example")], &t.s("options.proxy.bypassHelp"), "");
    }
    if !manual && !cx.err("g:proxy").is_empty() {
        p.p_plain(&cx.err("g:proxy"), 5);
    }
    let why = if manual && f.st("host").trim().is_empty() {
        t.s("options.proxy.needHost")
    } else if manual && f.st("port").is_empty() {
        t.s("options.proxy.needPort")
    } else {
        String::new()
    };
    let testing = cx.data.contains_key("proxyTesting");
    let mut acts = vec![
        button("proxy.save", &t.s("common.save")).primary().on(!busy && why.is_empty()),
        button("proxy.import", &t.s("options.proxy.import")).on(!busy),
        button("proxy.test", &t.s("options.proxy.test")).on(!busy && !testing && why.is_empty()),
    ];
    if manual && saved.bo("has_password") && kind != "socks4" {
        acts.push(button("proxy.clearPassword", &t.s("options.proxy.clearPassword")).on(!busy));
    }
    if dirty {
        acts.push(text(t.s("options.unsaved")).tone(1));
    }
    p.actions(acts);
    if !why.is_empty() {
        p.para(&why, 2, true);
    }
    if dirty {
        p.p_field_help(&t.s("options.proxy.saveRestarts"));
    }
    if mode != "none" {
        p.help(&t.s(if manual && kind == "socks5" { "options.proxy.torrentsThrough" } else { "options.proxy.torrentsDirect" }));
    }
}

fn dirty_proxy(cx: &Cx) -> bool {
    cx.form("g:proxy").is_some_and(|x| *x != proxy_saved(cx.s)) || cx.st.drafts.get("g:proxyPass").is_some_and(|p| !p.is_empty())
}

/// The proxy as the form holds it, as Save sends it (null: No proxy).
fn proxy_draft(f: &Value, password: &str) -> Value {
    match f.st("mode") {
        "none" => Value::Null,
        "system" => json!({ "kind": "system", "host": "", "port": 0, "username": null, "password": null }),
        _ => {
            let kind = f.st("kind");
            let user = f.st("user").trim();
            let mut v = json!({
                "kind": kind,
                "host": f.st("host").trim(),
                "port": f.st("port").parse::<u64>().unwrap_or(0),
                "username": if user.is_empty() { Value::Null } else { user.into() },
                "password": if kind == "socks4" || password.is_empty() { Value::Null } else { password.into() },
            });
            if kind == "http" || kind == "https" {
                v["windows_sign_in"] = f.bo("windowsSignIn").into();
                v["plain_http_via_get"] = f.bo("plainGet").into();
            }
            v
        }
    }
}

// ── Data quotas ──

pub fn queue_label(q: &Value, t: &Lang) -> String {
    if q.un("id") == Some(1) && q.st("name") == "Main" { t.s("queue.main") } else { q.st("name").to_string() }
}

fn period_label(pd: &Value, t: &Lang) -> String {
    if pd.st("kind") == "monthly" { t.t("quota.period.monthlyFrom", &[("day", pd.un("reset_day").unwrap_or(1).into())]) } else { t.s(&format!("quota.period.{}", pd.st("kind"))) }
}

fn scope_label(sc: &Value, t: &Lang, queues: &[Value]) -> String {
    match sc.st("kind") {
        "all" => t.s("quota.scope.all"),
        "metered" => t.s("quota.scope.metered"),
        "adapter" => t.t("quota.scope.adapterNamed", &[("name", sc.st("value").into())]),
        _ => {
            let name = queues.iter().find(|q| q.at("id") == sc.at("value")).map(|q| queue_label(q, t)).unwrap_or_else(|| sc.at("value").to_string());
            t.t("quota.scope.queueNamed", &[("name", name.into())])
        }
    }
}

fn quota_limit(d: &Value) -> f64 {
    (d.fl("amount").unwrap_or(0.0) * if d.st("unit") == "gib" { GIB } else { MIB }).round()
}

fn num_text(v: f64) -> String {
    let s = format!("{v}");
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

pub fn quotas(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    let queues = cx.snap.arr("queues");
    let draft = cx.form("quota");
    p.section(&t.s("quota.title"), &t.s("quota.help"));
    p.table_begin();
    let head = |k: &str| text(t.s(k)).small().weight(600).tone(1).truncate();
    p.table_head(cells(vec![head("quota.scope").fr_min(1.0, 80.0), head("quota.period").fr_min(1.2, 100.0), head("quota.used").fr_min(1.4, 110.0), head("quota.resets").fr_min(1.0, 90.0), text("")]));
    let list = cx.data("quotas").map(|v| v.as_array().cloned().unwrap_or_default());
    if list.as_ref().is_some_and(Vec::is_empty) {
        p.table_empty(&t.s("quota.none"));
    }
    for s in list.unwrap_or_default() {
        let q = s.at("quota");
        let id = q.un("id").unwrap_or(0);
        let used = s.un("used_bytes").unwrap_or(0);
        let limit = q.un("limit_bytes").unwrap_or(1).max(1);
        let spent = s.bo("exhausted");
        // " · Used up" (warn), " · Only warn me" and " · More allowed" (muted)
        let mut tail = String::new();
        if spent {
            tail.push_str(&format!(" · {}", t.s("quota.spent")));
        }
        if s.bo("warning") && !spent {
            tail.push_str(&format!(" · {}", t.s("quota.warning")));
        }
        let warn = !tail.is_empty();
        if q.st("action") == "warn" {
            tail.push_str(&format!(" · {}", t.s("quota.action.warn")));
        }
        if s.bo("overridden") {
            tail.push_str(&format!(" · {}", t.s("quota.overridden")));
        }
        let line = t.t("quota.usedOf", &[("used", t.bytes(used).into()), ("limit", t.bytes(limit).into())]);
        let resets = crate::dates::date_time(s.at("resets_at_unix").as_i64().unwrap_or(0) * 1000, t.locale);
        let dim = !q.bo("enabled");
        let tone = if dim { 2 } else { 0 };
        let mut row = vec![
            text(scope_label(q.at("scope"), t, queues)).truncate().tone(tone).fr_min(1.0, 80.0),
            text(period_label(q.at("period"), t)).truncate().tone(tone).fr_min(1.2, 100.0),
            meter(used as f64 / limit as f64, line, tail, warn).fr_min(1.4, 110.0),
            text(resets).truncate().tone(tone).fr_min(1.0, 90.0),
        ];
        if spent {
            row.push(button(&format!("quota.allow:{id}"), &t.s("quota.allowMore")).small().on(!busy));
        }
        row.push(icon_button(&format!("quota.edit:{id}"), "pencil", &t.s("common.edit")).on(draft.is_none()));
        row.push(icon_button(&format!("quota.remove:{id}"), "trash", &t.s("common.remove")).on(!busy));
        p.table_row(cells(row), dim);
    }
    p.table_end();
    let Some(d) = draft else {
        p.actions(vec![button("quota.add", &t.s("quota.add")).icon("plus")]);
        return;
    };
    p.sub_begin();
    let scope = d.st("scope");
    let sk = ["all", "queue", "adapter", "metered"];
    let scope_sel = select("quota.f:scope", &t.s("quota.scope"), sk.iter().map(|k| t.s(&format!("quota.scope.{k}"))).collect(), sk.iter().position(|k| *k == scope).unwrap_or(0));
    let second: Option<(String, Vec<crate::OptCtl>)> = match scope {
        "queue" => {
            let qi = queues.iter().position(|q| q.at("id") == d.at("queue")).unwrap_or(0);
            Some((t.s("scheduler.queue"), vec![select("quota.f:queue", &t.s("scheduler.queue"), queues.iter().map(|q| queue_label(q, t)).collect(), qi)]))
        }
        "adapter" => Some((t.s("quota.adapterName"), vec![input("quota.f:adapter", &t.s("quota.adapterName"), d.st("adapter"))])),
        _ => None,
    };
    let scope_label_ = t.s("quota.scope");
    p.pair((&scope_label_, vec![scope_sel], "", ""), second.as_ref().map(|(l, c)| (l.as_str(), c.clone(), "", "")));
    let pk = ["hourly", "daily", "weekly", "monthly"];
    let period = d.st("period");
    let per = select("quota.f:period", &t.s("quota.period"), pk.iter().map(|k| t.s(&format!("quota.period.{k}"))).collect(), pk.iter().position(|k| *k == period).unwrap_or(3));
    let amount = cx.draft("quota.f:amount", &num_text(d.fl("amount").unwrap_or(0.0)));
    let limit_line = vec![input("quota.f:amount", &t.s("quota.limit"), &amount).narrow(), select("quota.f:unit", &t.s("quota.unit"), vec!["MB".into(), "GB".into()], (d.st("unit") == "gib") as usize).gap(8.0)];
    let (lp, ll) = (t.s("quota.period"), t.s("quota.limit"));
    if period == "monthly" {
        let day = cx.draft("quota.f:resetDay", &d.un("resetDay").unwrap_or(1).to_string());
        p.pair((&lp, vec![per], "", ""), Some((&t.s("quota.resetDay"), vec![input("quota.f:resetDay", &t.s("quota.resetDay"), &day).narrow()], "", "")));
        p.pair((&ll, limit_line, "", ""), None);
    } else {
        p.pair((&lp, vec![per], "", ""), Some((&ll, limit_line, "", "")));
    }
    let warn = d.un("warnPercent").unwrap_or(0);
    let warn_text = cx.draft("quota.f:warn", &if warn > 0 { warn.to_string() } else { String::new() });
    p.pair(
        (&t.s("quota.action"), vec![select("quota.f:action", &t.s("quota.action"), vec![t.s("quota.action.hold"), t.s("quota.action.warn")], (d.st("action") == "warn") as usize)], "", ""),
        Some((&t.s("quota.warnAt"), vec![input("quota.f:warn", &t.s("quota.warnAt"), &warn_text).narrow().placeholder("-")], "", "")),
    );
    p.check("quota.f:enabled", &t.s("quota.enabled"), "", d.at("enabled").as_bool().unwrap_or(true), true);
    let ready = quota_limit(d) >= MIN_QUOTA_BYTES && (scope != "adapter" || !d.st("adapter").trim().is_empty());
    p.actions(vec![button("quota.cancel", &t.s("common.cancel")), button("quota.save", &t.s("common.save")).primary().on(!busy && ready)]);
    p.sub_end();
}

/// Forms with unsaved input: the site limits, the proxy.
pub fn dirty(cx: &Cx) -> bool {
    match cx.page {
        "connections" => cx.st.drafts.get("g:serverLimits").is_some_and(|d| server_limits_changed(d, &format_limits(cx.s.arr("server_limits")))),
        "proxy" => dirty_proxy(cx),
        _ => false,
    }
}

fn set_form(c: &Rc<Ctl>, key: &str, base: impl FnOnce(&Ctl) -> Value, f: impl FnOnce(&mut Value)) {
    let existing = c.st.borrow().forms.get(key).cloned();
    let mut d = existing.unwrap_or_else(|| base(c));
    f(&mut d);
    c.st.borrow_mut().forms.insert(key.to_string(), d);
    c.st.borrow_mut().errors.remove(key);
    c.refresh();
}

fn proxy_base(c: &Ctl) -> Value {
    proxy_saved(c.snap.borrow().at("settings"))
}

fn quota_input(d: &Value) -> Value {
    let scope = match d.st("scope") {
        "all" => json!({ "kind": "all" }),
        "metered" => json!({ "kind": "metered" }),
        "queue" => json!({ "kind": "queue", "value": d.at("queue") }),
        _ => json!({ "kind": "adapter", "value": d.st("adapter").trim() }),
    };
    let period = if d.st("period") == "monthly" { json!({ "kind": "monthly", "reset_day": d.un("resetDay").unwrap_or(1) }) } else { json!({ "kind": d.st("period") }) };
    let warn = d.un("warnPercent").unwrap_or(0);
    json!({ "scope": scope, "period": period, "limit_bytes": quota_limit(d) as u64, "enabled": d.at("enabled").as_bool().unwrap_or(true), "action": d.st("action"), "warn_percent": if warn > 0 { Value::from(warn) } else { Value::Null } })
}

fn quota_blank(c: &Ctl) -> Value {
    let snap = c.snap.borrow();
    let queue = snap.arr("queues").first().map(|x| x.at("id").clone()).unwrap_or(1.into());
    let adapter = snap.arr("interfaces").iter().find(|i| selectable(i)).map(|i| i.st("name").to_string()).unwrap_or_default();
    json!({ "id": null, "scope": "all", "queue": queue, "adapter": adapter, "period": "monthly", "resetDay": 1, "amount": 50, "unit": "gib", "enabled": true, "action": "hold", "warnPercent": 0 })
}

pub fn act(c: &Rc<Ctl>, id: &str, v: &str) -> bool {
    let core = app::core();
    let t = app::lang();
    let s = || c.snap.borrow().at("settings").clone();
    if let Some(a) = id.strip_prefix("accel:") {
        let a = a.to_string();
        c.run(async move { core.set_acceleration(from_json(json!(a))?).await.map_err(Into::into) }, |_, _| {});
        return true;
    }
    if id.starts_with("more:") {
        let now = c.st.borrow().open.get(id).copied().unwrap_or(false);
        c.st.borrow_mut().open.insert(id.to_string(), !now);
        c.refresh();
        return true;
    }
    if let Some(n) = id.strip_prefix("net:") {
        let n: u64 = n.parse().unwrap_or(0);
        let mut d = s().at("default_interfaces").clone();
        let mut ex: Vec<Value> = d.arr("excluded").iter().filter(|x| x.as_u64() != Some(n)).cloned().collect();
        if !on(v) {
            ex.push(n.into());
        }
        d["excluded"] = ex.into();
        d["pinned"] = Value::Null;
        c.run(async move { core.set_interface_policy(from_json(d)?).await.map_err(Into::into) }, |_, _| {});
        return true;
    }
    if let Some(m) = id.strip_prefix("proxy.mode:") {
        let m = m.to_string();
        set_form(c, "g:proxy", proxy_base, move |d| d["mode"] = m.into());
        return true;
    }
    if let Some(k) = id.strip_prefix("quota.f:") {
        let mut d = c.st.borrow().forms.get("quota").cloned().unwrap_or_else(|| quota_blank(c));
        let text_ = after(v, "edit:");
        match k {
            "scope" => d["scope"] = ["all", "queue", "adapter", "metered"][v.parse::<usize>().unwrap_or(0).min(3)].into(),
            "queue" => {
                let q = c.snap.borrow().arr("queues").get(v.parse::<usize>().unwrap_or(0)).map(|q| q.at("id").clone()).unwrap_or(1.into());
                d["queue"] = q;
            }
            "period" => d["period"] = ["hourly", "daily", "weekly", "monthly"][v.parse::<usize>().unwrap_or(3).min(3)].into(),
            "unit" => d["unit"] = (if v == "1" { "gib" } else { "mib" }).into(),
            "action" => d["action"] = (if v == "1" { "warn" } else { "hold" }).into(),
            "enabled" => d["enabled"] = on(v).into(),
            "adapter" => match text_ {
                Some(x) => d["adapter"] = x.into(),
                None => return true,
            },
            "amount" => match text_ {
                Some(x) => d["amount"] = parse_amount(x, t.locale).unwrap_or(0.0).max(0.0).into(),
                None => return true,
            },
            "resetDay" => match text_ {
                Some(x) => d["resetDay"] = x.trim().parse::<u64>().unwrap_or(1).clamp(1, 28).into(),
                None => return true,
            },
            "warn" => match text_ {
                Some(x) => d["warnPercent"] = x.trim().parse::<f64>().map(|n| n.round().clamp(0.0, 99.0) as u64).unwrap_or(0).into(),
                None => return true,
            },
            _ => return false,
        }
        c.st.borrow_mut().forms.insert("quota".into(), d);
        c.refresh();
        return true;
    }
    if let Some(qid) = id.strip_prefix("quota.edit:") {
        let qid: u64 = qid.parse().unwrap_or(0);
        let list = c.data.borrow().get("quotas").cloned().unwrap_or_default();
        let Some(st) = list.as_array().and_then(|l| l.iter().find(|x| x.at("quota/id").as_u64() == Some(qid))).cloned() else { return true };
        let q = st.at("quota");
        let lb = q.un("limit_bytes").unwrap_or(0) as f64;
        let gib = lb % GIB == 0.0 || lb >= 10.0 * GIB;
        let amount = if gib { ((lb / GIB) * 100.0).round() / 100.0 } else { ((lb / MIB) * 10.0).round() / 10.0 };
        let blank = quota_blank(c);
        let d = json!({
            "id": qid,
            "scope": q.st("scope/kind"),
            "queue": if q.st("scope/kind") == "queue" { q.at("scope/value").clone() } else { blank.at("queue").clone() },
            "adapter": if q.st("scope/kind") == "adapter" { q.st("scope/value").to_string() } else { blank.st("adapter").to_string() },
            "period": q.st("period/kind"),
            "resetDay": q.at("period/reset_day").as_u64().unwrap_or(1),
            "amount": amount,
            "unit": if gib { "gib" } else { "mib" },
            "enabled": q.bo("enabled"),
            "action": if q.st("action").is_empty() { "hold" } else { q.st("action") },
            "warnPercent": q.un("warn_percent").unwrap_or(0),
        });
        c.st.borrow_mut().forms.insert("quota".into(), d);
        c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("quota.f:"));
        c.refresh();
        return true;
    }
    if let Some(qid) = id.strip_prefix("quota.remove:") {
        let qid: u32 = qid.parse().unwrap_or(0);
        let me = Rc::downgrade(c);
        c.ask(
            Ask { title: t.s("quota.removeTitle"), tone: 1, buttons: vec![(t.s("common.cancel"), 0), (t.s("common.remove"), 3)], cancel: 0, ..Default::default() },
            Box::new(move |i| {
                if let (1, Some(c)) = (i, me.upgrade()) {
                    let core = app::core();
                    c.run(async move { core.remove_quota(qid).await.map_err(Into::into) }, |c, _| c.load("quotas"));
                }
            }),
        );
        return true;
    }
    if let Some(qid) = id.strip_prefix("quota.allow:") {
        let qid: u32 = qid.parse().unwrap_or(0);
        c.run(async move { core.allow_quota_overrun(qid).await.map_err(Into::into) }, |c, _| c.load("quotas"));
        return true;
    }
    match id {
        "speed.mode" => {
            let i: usize = v.parse().unwrap_or(0);
            if i == 0 || i <= SPEED_PRESETS.len() {
                c.st.borrow_mut().forms.remove("speedMode");
                let b = if i == 0 { None } else { Some(SPEED_PRESETS[i - 1]) };
                c.run(async move { core.set_global_limit(b).await.map_err(Into::into) }, |_, _| {});
            } else {
                c.st.borrow_mut().forms.insert("speedMode".into(), "custom".into());
                c.refresh();
            }
        }
        "speed.custom" => {}
        "speed.unit" => {
            c.st.borrow_mut().forms.insert("speedUnit".into(), (v == "1").into());
            c.refresh();
        }
        "speed.apply" => {
            let (text0, mb0) = split_limit(s().at("global_limit_bps").as_u64(), &t);
            let custom = c.st.borrow().drafts.get("speed.custom").cloned().unwrap_or(text0);
            let mb = c.st.borrow().forms.get("speedUnit").and_then(Value::as_bool).unwrap_or(mb0);
            if let Some(b) = parse_limit(&custom, mb, t.locale) {
                c.run(async move { core.set_global_limit(Some(b)).await.map_err(Into::into) }, |_, _| {});
            }
        }
        "speed.upload" => {
            let want = upload_choices(s().at("global_upload_limit_bps").as_u64()).get(v.parse::<usize>().unwrap_or(0)).copied().flatten();
            c.run(async move { core.set_global_upload_limit(want).await.map_err(Into::into) }, |_, _| {});
        }
        "atOnce.global" => {
            let want = global_choices(global_max(&s())).get(v.parse::<usize>().unwrap_or(0)).copied().flatten().map(|n| n as u32);
            c.run(async move { core.set_max_active_downloads(want).await.map_err(Into::into) }, |_, _| {});
        }
        "atOnce.main" => {
            let n = v.parse::<u32>().unwrap_or(0) + 1;
            c.run(async move { core.set_queue_max_active(from_json(json!(1))?, n).await.map_err(Into::into) }, |_, _| {});
        }
        "atOnce.queues" => crate::windows::open_tool("queues", None),
        "accel.ceiling" => {
            let n = CEILINGS[v.parse::<usize>().unwrap_or(0).min(CEILINGS.len() - 1)] as u32;
            c.run(async move { core.set_connection_ceiling(Some(n).filter(|n| *n > 0)).await.map_err(Into::into) }, |_, _| {});
        }
        "g:serverLimits" => {}
        "serverLimits.save" => {
            let saved = format_limits(s().arr("server_limits"));
            let text_ = c.st.borrow().drafts.get("g:serverLimits").cloned().unwrap_or(saved);
            let list: Vec<Value> = parse_limits(&text_).into_iter().map(|(site, n)| json!({ "site": site, "max_connections": n })).collect();
            c.field_run("g:serverLimits", async move { core.set_server_limits(from_json(Value::Array(list))?).await.map_err(Into::into) }, |c, _| {
                // saved, or refused: the field shows the stored list either way (GUI-080)
                c.st.borrow_mut().drafts.remove("g:serverLimits");
            });
        }
        "http3" => {
            let want = on(v);
            c.run(async move { core.set_http3(want).await.map_err(Into::into) }, |_, _| {});
        }
        "predownload" => {
            let want = on(v);
            c.run(async move { core.set_predownload(want).await.map_err(Into::into) }, |_, _| {});
        }
        "voltBoost.forget" => {
            c.run(async move { core.forget_volt_boost_memory().await.map_err(Into::into) }, |c, _| {
                c.toast(app::lang().s("options.connections.forgotten"), 0);
                c.load("connections");
            });
        }
        "retry.enabled" | "retry.attempts" => {
            let mut r = s().at("retry").clone();
            if !r.is_object() {
                r = json!({ "enabled": true, "max_attempts": 10, "indefinite": false });
            }
            if id == "retry.enabled" {
                r["enabled"] = on(v).into();
            } else {
                let vals = retry_choices(r.un("max_attempts").unwrap_or(10));
                let i = v.parse::<usize>().unwrap_or(0);
                if i >= vals.len() {
                    r["indefinite"] = true.into();
                } else {
                    r["indefinite"] = false.into();
                    r["max_attempts"] = vals[i].into();
                }
            }
            // on the last value asked for (GUI-076)
            if let Some(st) = c.snap.borrow_mut().get_mut("settings").and_then(Value::as_object_mut) {
                st.insert("retry".into(), r.clone());
            }
            c.run(async move { core.set_retry_policy(from_json(r)?).await.map_err(Into::into) }, |_, _| {});
        }
        "restoreConnections" => {
            let st = s();
            let work = restore_work(&st);
            if work.is_empty() {
                return true;
            }
            let list = work.iter().map(|(_, n)| t.s(n)).collect::<Vec<_>>().join(", ");
            let me = Rc::downgrade(c);
            c.ask(
                Ask { title: t.s("options.restoreTitle"), body: t.t("options.restoreBody", &[("list", list.into())]), tone: 1, buttons: vec![(t.s("common.cancel"), 0), (t.s("options.restore"), 1)], cancel: 0, ..Default::default() },
                Box::new(move |i| {
                    let (1, Some(c)) = (i, me.upgrade()) else { return };
                    let core = app::core();
                    let defaults = st.at("default_interfaces").clone();
                    c.run(
                        async move {
                            for (k, _) in work {
                                match k {
                                    "speed" => core.set_global_limit(None).await?,
                                    "upload" => core.set_global_upload_limit(None).await?,
                                    "accel" => core.set_acceleration(from_json(json!("automatic"))?).await?,
                                    "ceiling" => core.set_connection_ceiling(None).await?,
                                    "servers" => core.set_server_limits(Vec::new()).await?,
                                    "http3" => core.set_http3(false).await?,
                                    "networks" => {
                                        let mut d = defaults.clone();
                                        d["excluded"] = json!([]);
                                        d["pinned"] = Value::Null;
                                        core.set_interface_policy(from_json(d)?).await?
                                    }
                                    "metered" => core.set_metered_networks(from_json(json!("ask"))?).await?,
                                    _ => core.set_retry_policy(from_json(json!({ "enabled": true, "max_attempts": 10, "indefinite": false }))?).await?,
                                }
                            }
                            Ok::<(), UiError>(())
                        },
                        |c, _| c.toast(app::lang().s("options.restored"), 0),
                    );
                }),
            );
        }
        "metered" => {
            let k = ["ask", "never", "always"][v.parse::<usize>().unwrap_or(0).min(2)];
            c.run(async move { core.set_metered_networks(from_json(json!(k))?).await.map_err(Into::into) }, |_, _| {});
        }
        // ── proxy ──
        "proxy.kind" => {
            let k = PROXY_KINDS[v.parse::<usize>().unwrap_or(0).min(3)].0;
            set_form(c, "g:proxy", proxy_base, move |d| d["kind"] = k.into());
        }
        "proxy.host" | "proxy.port" | "proxy.user" | "proxy.bypass" => {
            let Some(x) = after(v, "edit:") else { return true };
            c.st.borrow_mut().drafts.remove(id);
            let key = id["proxy.".len()..].to_string();
            let x = if key == "port" { x.chars().filter(char::is_ascii_digit).collect::<String>() } else { x.to_string() };
            set_form(c, "g:proxy", proxy_base, move |d| d[key.as_str()] = x.into());
        }
        "proxy.windowsSignIn" | "proxy.plainGet" => {
            let key = id["proxy.".len()..].to_string();
            let want = on(v);
            set_form(c, "g:proxy", proxy_base, move |d| d[key.as_str()] = want.into());
        }
        "g:proxyPass" => {}
        "proxy.save" => {
            let f = c.st.borrow().forms.get("g:proxy").cloned().unwrap_or_else(|| proxy_base(c));
            let pass = c.st.borrow().drafts.get("g:proxyPass").cloned().unwrap_or_default();
            let draft = proxy_draft(&f, &pass);
            let none = f.st("mode") == "none";
            let entries = bypass_entries(f.st("bypass"));
            let saved = saved_bypass(&s());
            c.field_run(
                "g:proxy",
                async move {
                    core.set_proxy(if draft.is_null() { None } else { Some(from_json(draft)?) }).await?;
                    if !none && entries != saved {
                        core.set_proxy_bypass(entries).await?;
                    }
                    Ok(())
                },
                move |c, r| {
                    if r.is_ok() {
                        c.st.borrow_mut().forms.remove("g:proxy");
                        c.st.borrow_mut().drafts.remove("g:proxyPass");
                        c.toast(app::lang().s(if none { "options.proxy.removed" } else { "options.proxy.saved" }), 0);
                    }
                },
            );
        }
        "proxy.import" => {
            // fill the form from Windows' settings; nothing is saved until Save
            c.run(async move { core.windows_proxy().await.map_err(Into::into) }, |c, w| {
                let w = serde_json::to_value(w).unwrap_or_default();
                let t = app::lang();
                let bypass: Vec<String> = w.arr("bypass").iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
                let kind = w.st("kind").to_string();
                let with_bypass = move |d: &mut Value, b: &[String]| {
                    if !b.is_empty() {
                        d["bypass"] = b.join("\n").into();
                    }
                };
                if !kind.is_empty() && kind != "system" && !w.st("host").is_empty() && w.un("port").unwrap_or(0) > 0 {
                    let (host, port) = (w.st("host").to_string(), w.un("port").unwrap_or(0));
                    set_form(c, "g:proxy", proxy_base, move |d| {
                        with_bypass(d, &bypass);
                        d["mode"] = "manual".into();
                        d["kind"] = kind.into();
                        d["host"] = host.into();
                        d["port"] = port.to_string().into();
                    });
                    c.toast(t.s("options.proxy.importedFixed"), 0);
                } else if !w.st("unsupported").is_empty() {
                    // Linux: a PAC/WPAD, SOCKS5 or https:// system proxy, or settings that could not be
                    // read; nothing is filled in (Windows never sets this)
                    c.toast(t.t("options.proxy.importUnsupported", &[("reason", w.st("unsupported").into())]), 0);
                } else if w.bo("auto_detect") || !w.st("auto_config_url").is_empty() {
                    set_form(c, "g:proxy", proxy_base, move |d| {
                        with_bypass(d, &bypass);
                        d["mode"] = "system".into();
                    });
                    c.toast(t.s("options.proxy.importedAuto"), 0);
                } else {
                    if !bypass.is_empty() {
                        set_form(c, "g:proxy", proxy_base, move |d| with_bypass(d, &bypass));
                    }
                    c.toast(t.s("options.proxy.importedNone"), 0);
                }
            });
        }
        "proxy.test" => {
            // what the form holds now, saved or not, as a download would use it (GUI-091)
            let f = c.st.borrow().forms.get("g:proxy").cloned().unwrap_or_else(|| proxy_base(c));
            let pass = c.st.borrow().drafts.get("g:proxyPass").cloned().unwrap_or_default();
            let draft = proxy_draft(&f, &pass);
            let none = f.st("mode") == "none";
            let entries = bypass_entries(f.st("bypass"));
            c.data.borrow_mut().insert("proxyTesting", true.into());
            c.refresh();
            let me = Rc::downgrade(c);
            app::spawn(
                async move {
                    let d = if draft.is_null() { None } else { Some(from_json(draft)?) };
                    core.test_proxy_draft(d, if none { None } else { Some(entries) }, None).await.map_err(UiError::from)
                },
                move |r| {
                    let Some(c) = me.upgrade() else { return };
                    c.data.borrow_mut().remove("proxyTesting");
                    let t = app::lang();
                    match r {
                        Ok(r) => {
                            let r = serde_json::to_value(r).unwrap_or_default();
                            let ms = r.un("millis").unwrap_or(0);
                            if !r.bo("ok") {
                                c.toast(t.t("options.proxy.testFailed", &[("reason", r.st("message").into())]), 2);
                            } else if !r.st("via").is_empty() {
                                c.toast(t.t("options.proxy.testOkVia", &[("via", r.st("via").into()), ("ms", ms.into())]), 0);
                            } else {
                                c.toast(t.t("options.proxy.testOkDirect", &[("ms", ms.into())]), 0);
                            }
                        }
                        Err(e) => c.toast(super::command_error(&t, &e), 2),
                    }
                    c.refresh();
                },
            );
        }
        "proxy.clearPassword" => {
            // the saved account unchanged, with an empty password: the Core clears it
            let p = s().at("proxy").clone();
            if p.is_null() {
                return true;
            }
            let mut input = json!({ "kind": p.st("kind"), "host": p.st("host"), "port": p.un("port").unwrap_or(0), "username": p.at("username"), "password": "" });
            if matches!(p.st("kind"), "http" | "https") {
                input["windows_sign_in"] = p.bo("windows_sign_in").into();
                input["plain_http_via_get"] = p.bo("plain_http_via_get").into();
            }
            c.run(async move { core.set_proxy(Some(from_json(input)?)).await.map_err(Into::into) }, |c, _| {
                c.st.borrow_mut().drafts.remove("g:proxyPass");
                c.toast(app::lang().s("options.proxy.passwordRemoved"), 0);
            });
        }
        // ── quotas ──
        "quota.add" => {
            let d = quota_blank(c);
            c.st.borrow_mut().forms.insert("quota".into(), d);
            c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("quota.f:"));
            c.refresh();
        }
        "quota.cancel" => {
            c.st.borrow_mut().forms.remove("quota");
            c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("quota.f:"));
            c.refresh();
        }
        "quota.save" => {
            let Some(d) = c.st.borrow().forms.get("quota").cloned() else { return true };
            let input = quota_input(&d);
            let qid = d.at("id").as_u64().map(|n| n as u32);
            c.run(
                async move {
                    let input = from_json(input)?;
                    match qid {
                        Some(i) => core.update_quota(i, input).await?,
                        None => {
                            core.add_quota(input).await?;
                        }
                    }
                    Ok::<(), UiError>(())
                },
                |c, _| {
                    c.st.borrow_mut().forms.remove("quota");
                    c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("quota.f:"));
                    c.load("quotas");
                },
            );
        }
        _ => return false,
    }
    true
}
