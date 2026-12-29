// SPDX-License-Identifier: AGPL-3.0-only
//! Cloud, Integrations and Providers (CloudPanel.tsx; OptionsPanels.tsx:
//! IntegrationsPanel; PlatformPanels.tsx: ProvidersPanel; model/cloud.ts).

use std::rc::Rc;
use std::time::Duration;

use serde_json::{json, Value};

use super::build::*;
use super::pages_files::category_label;
use super::{after, from_json, io_error, on, Ask, Ctl, Cx, Put, J};
use crate::app;
use crate::error::UiError;
use crate::i18n::I18n as Lang;
use crate::{OptCard, OptCtl};

// ── Integrations ──

pub fn integrations(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    let d = cx.s.at("debrid");
    let connected = d.bo("connected");
    p.section(&t.s("options.debrid.title"), &t.s("options.debrid.help"));
    p.field(&t.s("options.debrid.service"), vec![text(t.s("options.debrid.realDebrid")).value_line()], "", "");
    let status = if connected && !d.st("attention").is_empty() {
        text(t.s(if d.st("attention") == "token_rejected" { "options.debrid.attention.tokenRejected" } else { "options.debrid.attention.notPermitted" })).tone(4)
    } else {
        text(t.s(if connected { "options.debrid.connected" } else { "options.debrid.notConnected" })).tone(if connected { 3 } else { 1 })
    };
    p.field(&t.s("props.status"), vec![status.value_line()], "", "");
    if connected {
        let a = d.at("account");
        if !a.is_null() {
            if !a.st("username").is_empty() {
                p.field(&t.s("options.debrid.account"), vec![text(a.st("username")).ltr().value_line()], "", "");
            }
            p.field(&t.s("options.debrid.plan"), vec![text(t.s(&format!("options.debrid.plan.{}", a.st("kind")))).value_line()], "", "");
            if let Some(e) = a.at("expires_unix").as_i64().filter(|e| *e > 0) {
                p.field(&t.s("options.debrid.expires"), vec![text(crate::dates::date_time(e * 1000, t.locale)).value_line()], "", "");
            }
        }
        let hosts = d.un("host_count").filter(|n| *n > 0).map(|n| t.num(n as f64, 0)).unwrap_or_else(|| t.s("options.debrid.sitesUnknown"));
        p.field(&t.s("options.debrid.sites"), vec![text(hosts).ltr().value_line()], &t.s("options.debrid.sitesHelp"), "");
        p.check("debrid.use", &t.s("options.debrid.use"), &t.s("options.debrid.useHelp"), d.bo("enabled"), !busy);
        p.actions(vec![button("debrid.verify", &t.s("options.debrid.verify")).on(!busy), button("debrid.disconnect", &t.s("options.debrid.disconnect")).on(!busy)]);
    } else {
        let token = cx.draft("debrid.token", "");
        p.field(&t.s("options.debrid.token"), vec![input("debrid.token", &t.s("options.debrid.token"), &token).ltr().secret()], &t.s("options.debrid.tokenHelp"), "");
        p.actions(vec![button("debrid.connect", &t.s("options.debrid.connect")).primary().on(!busy && !token.trim().is_empty())]);
    }
}

/// `.field-value`: the line as tall as a control.
trait ValueLine {
    fn value_line(self) -> OptCtl;
}
impl ValueLine for OptCtl {
    fn value_line(self) -> OptCtl {
        OptCtl { rows: -1, ..self }
    }
}

// ── Providers ──

pub fn providers(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    p.section(&t.s("providers.title"), &t.s("providers.help"));
    // .grid-providers: 40px minmax(120px, 1.2fr) minmax(120px, 1.4fr) minmax(110px, 1.2fr)
    p.table_begin();
    let head = |k: &str| text(t.s(k)).small().weight(600).tone(1).truncate();
    p.table_head(cells(vec![head("providers.on").width(40.0), head("providers.name").fr_min(1.2, 120.0), head("providers.serves").fr_min(1.4, 120.0), head("providers.state").fr_min(1.2, 110.0)]));
    for pr in cx.data("providers").and_then(Value::as_array).cloned().unwrap_or_default() {
        let id = pr.st("id");
        let health = match pr.st("health/state") {
            "failing" => t.t("providers.failing", &[("reason", pr.st("health/reason").into())]),
            "broken" => t.t("providers.broken", &[("reason", pr.st("health/reason").into())]),
            s => t.s(&format!("providers.health.{s}")),
        };
        let on_cell = if pr.bo("builtin") { text(t.s("providers.builtin")).small().tone(1).width(40.0) } else { checkbox(&format!("provider.on:{id}"), "", pr.bo("enabled")).on(!busy && pr.st("health/state") != "broken").label(&t.s("providers.on")).width(40.0) };
        let hosts: Vec<&str> = pr.at("permissions/hosts").as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let mut name = text(pr.st("name")).truncate().fr_min(1.2, 120.0);
        if !pr.st("version").is_empty() {
            name = name.sub(format!(" {}", pr.st("version")), 1);
        }
        p.table_row(cells(vec![on_cell, name, text(hosts.join(", ")).ltr().truncate().tone(1).fr_min(1.4, 120.0), text(health).truncate().fr_min(1.2, 110.0)]), false);
    }
    p.table_end();
    p.help(&t.s("providers.isolation"));
    p.actions(vec![button("providers.folder", &t.s("providers.openFolder")).icon("folder-open"), button("providers.refresh", &t.s("menu.refresh")).ghost()]);
}

// ── Cloud ──

pub fn load_cloud(_c: &Rc<Ctl>, put: &Put) {
    let core = app::core();
    put("cloudProviders")(serde_json::to_value(core.cloud_providers()).unwrap_or_default());
    let c2 = core.clone();
    // opening the page checks what is unverified or stale
    app::spawn(
        async move {
            c2.refresh_cloud_connections().await;
            serde_json::to_value(c2.cloud_connections().await).unwrap_or_default()
        },
        put("cloudConnections"),
    );
    let c3 = core.clone();
    app::spawn(async move { serde_json::to_value(c3.cloud_rules_without_destination().await).unwrap_or_default() }, put("cloudOrphans"));
    // each place's rules, for "Send new downloads here" (GUI-108)
    app::spawn(
        async move {
            let mut m = serde_json::Map::new();
            for d in core.cloud_destinations().await {
                let id = serde_json::to_value(&d).ok().and_then(|v| v.get("id").and_then(Value::as_u64)).unwrap_or(0);
                m.insert(id.to_string(), serde_json::to_value(core.cloud_destination_rules(id as u32).await).unwrap_or_default());
            }
            Value::Object(m)
        },
        put("destRules"),
    );
}

fn provider_name(t: &Lang, p: &str) -> String {
    t.s(&format!("cloud.provider.{p}"))
}

fn letters(p: &str) -> &'static str {
    match p {
        "google_drive" => "G",
        "one_drive" => "O",
        "dropbox" => "D",
        "s3" => "S3",
        "telegram" => "T",
        "nextcloud" => "N",
        "mediafire" => "MF",
        "box" => "B",
        "pcloud" => "P",
        _ => "M",
    }
}

fn signs_in_on_its_page(p: &str) -> bool {
    matches!(p, "google_drive" | "one_drive" | "dropbox" | "box" | "pcloud" | "nextcloud")
}

/// `destinationStatus`.
fn destination_status(d: &Value, c: Option<&Value>) -> String {
    match c {
        Some(c) => c.st("state").to_string(),
        None => if d.st("attention") == "sign_in_again" { "auth_required" } else { "unverified" }.to_string(),
    }
}

/// `providerStatus`: a card's status from its destinations.
fn provider_status(info: &Value, dests: &[Value], conns: &[Value]) -> String {
    let mine: Vec<&Value> = dests.iter().filter(|d| d.st("target/provider") == info.st("provider")).collect();
    if mine.is_empty() {
        return if info.st("sign_in") == "unavailable" { "unavailable" } else { "connect" }.to_string();
    }
    let states: Vec<String> = mine.iter().map(|d| destination_status(d, conns.iter().find(|c| c.at("destination") == d.at("id")))).collect();
    ["connected", "testing", "auth_required", "limited", "offline", "failed", "unverified", "disconnecting"].iter().find(|s| states.iter().any(|x| x == *s)).unwrap_or(&"unverified").to_string()
}

/// `factsLine`.
fn facts_line(info: &Value, t: &Lang) -> String {
    let f = info.at("facts");
    if f.is_null() {
        return String::new();
    }
    let mut out = vec![t.s(if f.bo("resumable") { "cloud.fact.resumes" } else { "cloud.fact.restarts" }), t.s(if f.st("verification") == "size_only" { "cloud.fact.checkedSize" } else { "cloud.fact.checkedContent" })];
    if let Some(m) = f.un("max_file_bytes").filter(|m| *m > 0) {
        out.push(t.t("cloud.fact.maxSize", &[("size", t.bytes(m).into())]));
    }
    out.join(" · ")
}

fn status_tone(s: &str) -> i32 {
    match s {
        "connected" => 1,
        "auth_required" | "limited" => 3,
        "failed" => 4,
        _ => 2,
    }
}

fn shipped(list: &[Value]) -> Vec<Value> {
    list.iter().filter(|p| p.at("facts/shipped").as_bool().unwrap_or(p.st("provider") != "mega")).cloned().collect()
}

fn blank_target(p: &str) -> Value {
    match p {
        "s3" => json!({ "provider": "s3", "endpoint": "", "region": "us-east-1", "bucket": "", "prefix": "VoltGet/", "path_style": false }),
        "telegram" => json!({ "provider": "telegram", "chat_id": "" }),
        "nextcloud" => json!({ "provider": "nextcloud", "server": "", "folder": "VoltGet", "private_network": false }),
        "webdav" => json!({ "provider": "webdav", "endpoint": "", "folder": "VoltGet", "private_network": false }),
        other => json!({ "provider": other, "folder": "VoltGet" }),
    }
}

/// The guided flow and its form, as the panel's state holds them.
fn flow<'a>(cx: &'a Cx) -> Option<&'a Value> {
    cx.form("g:cloud")
}

fn info_of<'a>(cx: &'a Cx, p: &str) -> Option<&'a Value> {
    cx.data("cloudProviders").and_then(|l| l.as_array()).and_then(|l| l.iter().find(|x| x.st("provider") == p))
}

/// `presetEndpoint`.
fn preset_endpoint(pr: &Value, region: &str, account: &str) -> Option<String> {
    let label = |v: &str| !v.is_empty() && v.len() <= 63 && v.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') && !v.starts_with('-') && !v.ends_with('-');
    let e = pr.st("endpoint");
    if e.is_empty() {
        return None;
    }
    let (r, a) = (region.trim(), account.trim().to_lowercase());
    if e.contains("{region}") && !label(r) {
        return None;
    }
    if pr.bo("needs_account") && !label(&a) {
        return None;
    }
    Some(e.replace("{region}", r).replace("{account}", &a))
}

/// `resolved`: the target as the Core gets it.
fn resolved(f: &Value, cx: &Cx) -> Option<Value> {
    let mut t = f.at("target").clone();
    match t.st("provider") {
        "nextcloud" => {
            t["server"] = t.st("server").trim().into();
            Some(t)
        }
        "webdav" => {
            t["endpoint"] = t.st("endpoint").trim().into();
            Some(t)
        }
        "s3" if f.at("reconnect").is_null() && f.at("edit").is_null() => {
            let presets = info_of(cx, "s3").map(|i| i.arr("presets").to_vec()).unwrap_or_default();
            let preset = presets.iter().find(|p| p.st("id") == f.st("preset"));
            if let Some(pr) = preset.filter(|p| !p.st("endpoint").is_empty()) {
                let e = preset_endpoint(pr, t.st("region"), f.st("account"))?;
                let region = if pr.st("endpoint").contains("{region}") { t.st("region").trim().to_string() } else { pr.st("region").to_string() };
                t["endpoint"] = e.into();
                t["region"] = region.into();
                return Some(t);
            }
            let e = t.st("endpoint").trim().to_string();
            if e.starts_with("https://") && e.len() > 8 {
                t["endpoint"] = e.into();
                Some(t)
            } else {
                None
            }
        }
        _ => Some(t),
    }
}

fn where_ready(f: &Value, cx: &Cx) -> bool {
    let Some(r) = resolved(f, cx) else { return false };
    match r.st("provider") {
        "s3" => r.st("bucket").trim().len() >= 3 && !r.st("region").trim().is_empty(),
        "telegram" => !r.st("chat_id").trim().is_empty(),
        "nextcloud" => r.st("server").starts_with("https://") && r.st("server").len() > 8,
        "webdav" => r.st("endpoint").starts_with("https://") && r.st("endpoint").len() > 8,
        _ => true,
    }
}

fn flow_input(f: &Value, cx: &Cx) -> Value {
    let p = f.st("provider");
    let label = if f.st("label").trim().is_empty() { provider_name(cx.t, p) } else { f.st("label").trim().to_string() };
    json!({ "label": label, "target": resolved(f, cx).unwrap_or_else(|| f.at("target").clone()), "conflict": f.st("conflict") })
}

fn sign_in_kind(cx: &Cx, f: &Value) -> String {
    info_of(cx, f.st("provider")).map(|i| i.st("sign_in").to_string()).unwrap_or_default()
}

fn secret_kinds(kind: &str, app_password: bool) -> bool {
    matches!(kind, "keys" | "bot_token" | "user_password" | "email_password") || (kind == "server_login" && app_password)
}

/// `typedSecret`: the secret the form holds, or None while incomplete.
fn typed_secret(cx: &Cx, f: &Value) -> Option<Value> {
    let d = |k: &str| cx.st.drafts.get(&format!("cl.{k}")).cloned().unwrap_or_default();
    match sign_in_kind(cx, f).as_str() {
        "keys" => {
            let (id, secret, token) = (d("keyId").trim().to_string(), d("secret"), d("session").trim().to_string());
            (!id.is_empty() && !secret.is_empty()).then(|| {
                let mut v = json!({ "kind": "s3_keys", "access_key_id": id, "secret_access_key": secret });
                if !token.is_empty() {
                    v["session_token"] = token.into();
                }
                v
            })
        }
        "bot_token" => Some(d("secret").trim().to_string()).filter(|s| !s.is_empty()).map(|s| json!({ "kind": "bot_token", "token": s })),
        "user_password" | "server_login" => (!d("user").trim().is_empty() && !d("secret").is_empty()).then(|| json!({ "kind": "webdav_password", "username": d("user").trim(), "password": d("secret") })),
        "email_password" => (!d("email").trim().is_empty() && !d("secret").is_empty()).then(|| json!({ "kind": "mediafire_password", "email": d("email").trim(), "password": d("secret") })),
        _ => None,
    }
}

pub fn cloud(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    let dests = cx.s.at("cloud").arr("destinations").to_vec();
    let conns = cx.data("cloudConnections").and_then(Value::as_array).cloned().unwrap_or_default();
    let providers = cx.data("cloudProviders").and_then(Value::as_array).cloned().unwrap_or_default();
    let ships = shipped(&providers);
    let connectable: Vec<&Value> = ships.iter().filter(|p| p.st("sign_in") != "unavailable").collect();
    let f = flow(cx);

    // .cloud-onboard.subform: 12 px above and below; its title an h2; the steps an ol
    if dests.is_empty() && f.is_none() {
        p.g(12.0).sub_begin();
        p.h2(&t.s("cloud.onboard.title"));
        p.marked("1.", &t.s("cloud.onboard.step1"));
        p.g(0.0).marked("2.", &t.s("cloud.onboard.step2"));
        p.g(0.0).marked("3.", &t.s("cloud.onboard.step3"));
        p.actions_start(vec![button("cloud.start", &t.s("cloud.onboard.cta")).primary().on(!connectable.is_empty())]);
        p.sub_end();
        p.block(12.0);
    }

    p.section(&t.s("cloud.services.title"), &t.s("cloud.help"));
    let orphans: Vec<&str> = cx.data("cloudOrphans").and_then(Value::as_array).map(|a| a.iter().map(|x| x.st("name")).collect()).unwrap_or_default();
    if !orphans.is_empty() {
        p.notice(&t.t("cloud.rulesOrphaned", &[("names", orphans.join(", ").into())]), 0);
    }
    let cards: Vec<OptCard> = ships
        .iter()
        .map(|info| {
            let pv = info.st("provider");
            let status = provider_status(info, &dests, &conns);
            let chat = info.st("facts/class") == "chat_delivery";
            let cannot = info.st("sign_in") == "unavailable";
            OptCard {
                id: format!("cloud.choose:{pv}").into(),
                mark: letters(pv).into(),
                webdav: pv == "webdav",
                name: provider_name(t, pv).into(),
                chip: if status == "connect" { Default::default() } else { t.s(&format!("cloud.status.{status}")).into() },
                chip_tone: status_tone(&status),
                chat,
                kind_line: t.s(if chat { "cloud.card.chat" } else { "cloud.card.storage" }).into(),
                facts: facts_line(info, t).into(),
                note: if cannot && status != "unavailable" { t.s("cloud.unavailable").into() } else { Default::default() },
                button: if cannot { Default::default() } else { t.s(if status == "connect" { "cloud.status.connect" } else { "cloud.card.another" }).into() },
                primary: status == "connect",
                warn_border: status == "auth_required" || status == "failed",
            }
        })
        .collect();
    for (i, pair) in cards.chunks(2).enumerate() {
        p.g(if i == 0 { STACK } else { 8.0 }).cards(pair.to_vec());
    }

    // .cloud-flow.subform
    // at the page's level: its 12 px margins beside the page's 12 px gaps
    if let Some(f) = f {
        p.block(12.0);
        cloud_flow(p, cx, f, &connectable);
        p.block(12.0);
    }

    if !dests.is_empty() {
        p.section(&t.s("cloud.title"), "");
        for d in &dests {
            destination_row(p, cx, d, conns.iter().find(|c| c.at("destination") == d.at("id")), busy);
        }
    }

    // details.cloud-details.cloud-how, open while nothing is connected; 8 px above and below
    let how_open = cx.st.open.get("cloud.how").copied().unwrap_or(dests.is_empty());
    p.block(8.0).summary("cloud.how", &t.s("cloud.how.title"), how_open, false, 0);
    if how_open {
        let mut items = vec!["cloud.how.after", "cloud.how.verified", "cloud.how.localStays", "cloud.how.separate", "cloud.how.test"];
        if ships.iter().any(|p| p.st("provider") == "telegram") {
            items.push("cloud.how.chat");
        }
        for (i, k) in items.iter().enumerate() {
            p.g(if i == 0 { 4.0 } else { 0.0 }).marked("•", &t.s(k));
        }
    }
    let adv_open = cx.st.open.get("cloud.exports").copied().unwrap_or(false);
    // the two details' 8 px margins beside the page's 12 px gap (a flex column: they do not collapse)
    p.block(8.0 + 8.0).summary("cloud.exports", &t.s("cloud.advanced.exports"), adv_open, false, 0);
    if adv_open {
        let c = cx.s.at("cloud");
        let conc = c.un("max_concurrent").unwrap_or(2).clamp(1, 4);
        p.g(0.0).field(&t.s("cloud.concurrent"), vec![select("cloud.concurrent", &t.s("cloud.concurrent"), (1..=4).map(|n| n.to_string()).collect(), (conc - 1) as usize).narrow()], &t.s("cloud.concurrentHelp"), "");
        let kb = c.un("upload_limit_bps").map(|b| (b as f64 / 1024.0).round() as u64).unwrap_or(0);
        // round 98 (O14): what is not a number is said at the box and never saved (it was saved as "no limit")
        let typed = cx.draft("cloud.limit", &kb.to_string());
        let bad = limit_kb_of(&typed).is_none();
        p.g(0.0).field(&t.s("cloud.uploadLimit"), vec![input("cloud.limit", &t.s("cloud.uploadLimit"), &typed).narrow().invalid(bad), text(t.s("rules.kbps")).tone(1).gap(8.0)], &t.s("cloud.uploadLimitHelp"), &if bad { t.s("speed.customNotNumber") } else { String::new() });
    }
    p.g(8.0);
}

fn cloud_flow(p: &mut Page, cx: &Cx, f: &Value, connectable: &[&Value]) {
    let t = cx.t;
    let busy = cx.busy;
    let step = f.un("step").unwrap_or(1);
    let pv = f.st("provider");
    let edit = !f.at("edit").is_null();
    p.sub_begin();
    if step < 4 && !edit {
        // p.cloud-flow-step: margin 0
        p.para(&t.t("cloud.flow.step", &[("step", step.into()), ("total", 3u64.into())]), 1, false);
    }
    let title = match step {
        1 => t.s("cloud.flow.choose"),
        2 => t.s("cloud.flow.where"),
        3 => t.s("cloud.flow.signIn"),
        _ => t.t("cloud.flow.done", &[("name", f.st("done").into())]),
    };
    p.h2(&title);
    match step {
        1 => {
            let mut b: Vec<OptCtl> = connectable.iter().map(|x| button(&format!("cloud.choose:{}", x.st("provider")), &provider_name(t, x.st("provider")))).collect();
            b = spaced(b, 4.0);
            p.line(b, 0);
            p.actions_start(vec![button("cloud.close", &t.s("common.cancel")).ghost()]);
        }
        2 => {
            let target = f.at("target");
            let issue = f.st("issue/field").to_string();
            p.field(&t.s("cloud.name"), vec![input("cl.label", &t.s("cloud.name"), f.st("label")).placeholder(&provider_name(t, pv)).invalid(issue == "label")], "", "");
            let tin = |k: &str, v: &str| input(&format!("cl.t:{k}"), "", v).ltr().invalid(issue == k);
            match pv {
                "s3" => {
                    let presets = info_of(cx, "s3").map(|i| i.arr("presets").to_vec()).unwrap_or_default();
                    let preset = presets.iter().find(|x| x.st("id") == f.st("preset"));
                    if !presets.is_empty() {
                        p.field(&t.s("cloud.providerLabel"), vec![select("cl.preset", &t.s("cloud.providerLabel"), presets.iter().map(|x| if x.st("id") == "custom" { t.s("cloud.s3.preset.custom") } else { x.st("name").to_string() }).collect(), presets.iter().position(|x| Some(x) == preset).unwrap_or(0))], "", "");
                    }
                    let typed = preset.is_none_or(|x| x.st("endpoint").is_empty());
                    let region = typed || preset.is_some_and(|x| x.st("endpoint").contains("{region}"));
                    if typed {
                        p.field(&t.s("cloud.s3.endpoint"), vec![tin("endpoint", target.st("endpoint")).placeholder("https://")], "", "");
                    }
                    if preset.is_some_and(|x| x.bo("needs_account")) {
                        p.field(&t.s("cloud.s3.account"), vec![input("cl.account", &t.s("cloud.s3.account"), f.st("account")).ltr()], "", "");
                    }
                    if region {
                        p.field(&t.s("cloud.s3.region"), vec![tin("region", target.st("region")).narrow()], "", "");
                    }
                    p.field(&t.s("cloud.s3.bucket"), vec![tin("bucket", target.st("bucket"))], "", "");
                    p.field(&t.s("cloud.s3.prefix"), vec![tin("prefix", target.st("prefix"))], "", "");
                }
                "telegram" => {
                    p.field(&t.s("cloud.telegram.chat"), vec![tin("chat_id", target.st("chat_id")).placeholder("-1001234567890")], &t.s("cloud.telegram.chatHelp"), "");
                }
                "nextcloud" | "webdav" => {
                    let (k, label, help) = if pv == "nextcloud" { ("server", "cloud.nc.server", "cloud.nc.serverHelp") } else { ("endpoint", "cloud.dav.endpoint", "cloud.dav.endpointHelp") };
                    let mut c = tin(k, target.st(k)).placeholder("https://");
                    if edit {
                        c = c.readonly();
                    }
                    p.field(&t.s(label), vec![c], &t.s(help), "");
                    p.field(&t.s("cloud.folder"), vec![tin("folder", target.st("folder"))], "", "");
                    p.check("cl.private", &t.s("cloud.privateNet"), &t.s("cloud.privateNetHelp"), target.bo("private_network"), true);
                }
                _ => {
                    p.field(&t.s("cloud.folder"), vec![tin("folder", target.st("folder"))], "", "");
                }
            }
            // details.cloud-details: the conflict choice, S3's path-style, Telegram's own server
            let adv = cx.st.open.get("cl.advanced").copied().unwrap_or(false);
            p.g(8.0 + 8.0).summary("cl.advanced", &t.s("cloud.advanced.title"), adv, false, 0);
            if adv {
                if info_of(cx, pv).is_some_and(|i| i.at("facts/conflict_fail").as_bool() == Some(true)) {
                    p.g(0.0).field(&t.s("cloud.conflict.label"), vec![select("cl.conflict", &t.s("cloud.conflict.label"), vec![t.s("cloud.conflict.keepBoth"), t.s("cloud.conflict.fail")], (f.st("conflict") == "fail") as usize)], &if pv == "google_drive" { t.s("cloud.conflict.driveNote") } else { String::new() }, "");
                }
                if pv == "s3" && info_of(cx, "s3").map(|i| i.arr("presets").iter().find(|x| x.st("id") == f.st("preset")).is_none_or(|x| x.st("endpoint").is_empty())).unwrap_or(true) {
                    p.g(0.0).check("cl.pathStyle", &t.s("cloud.s3.pathStyle"), "", target.bo("path_style"), true);
                }
                if pv == "telegram" {
                    p.g(0.0).field(&t.s("cloud.telegram.server"), vec![input("cl.t:api_base", &t.s("cloud.telegram.server"), target.st("api_base")).ltr().placeholder("https://")], "", "");
                }
            }
            p.g(8.0 + 8.0);
            if !f.st("issue/message").is_empty() {
                p.para(f.st("issue/message"), 5, false);
            }
            let back = if edit { button("cloud.close", &t.s("common.cancel")).ghost() } else { button("cloud.back1", &t.s("cloud.flow.back")).ghost() };
            p.actions_start(vec![back, button("cloud.next", &t.s(if edit { "common.save" } else { "cloud.flow.next" })).primary().on(!busy && where_ready(f, cx))]);
        }
        3 => {
            let kind = sign_in_kind(cx, f);
            let app_pw = f.bo("appPassword");
            let secrets = secret_kinds(&kind, app_pw);
            let mut trust = t.s("cloud.trust");
            if signs_in_on_its_page(pv) && !secrets {
                trust = format!("{trust} · {}", t.t("cloud.trust.ownPage", &[("provider", provider_name(t, pv).into())]));
            }
            p.line(vec![text("✓").tone(3), text(trust).gap(4.0).fr(1.0)], 2);
            let sign = f.at("signIn");
            match sign.st("kind") {
                "device" => {
                    p.p_plain(&t.t("cloud.device", &[("code", sign.st("user_code").into())]), 0);
                    p.para(sign.st("user_code"), 0, false);
                    p.actions_start(vec![button("cloud.openPage", &t.s("cloud.openPage")), button("cloud.close", &t.s("common.cancel")).ghost()]);
                }
                "browser" => {
                    p.p_plain(&t.s("cloud.nc.waiting"), 0);
                    p.actions_start(vec![button("cloud.openPage", &t.s("cloud.openPage")), button("cloud.close", &t.s("common.cancel")).ghost()]);
                }
                "paste_code" => {
                    p.p_plain(&t.s(if pv == "box" { "cloud.paste.state" } else { "cloud.paste" }), 0);
                    let code = cx.draft("cl.code", "");
                    p.field(&t.s("cloud.code"), vec![input("cl.code", &t.s("cloud.code"), &code).ltr()], "", "");
                    p.actions_start(vec![button("cloud.openPage", &t.s("cloud.openPage")), button("cloud.finishCode", &t.s("cloud.finish")).primary().on(!busy && !code.trim().is_empty()), button("cloud.close", &t.s("common.cancel")).ghost()]);
                }
                _ => {
                    let d = |k: &str| cx.draft(&format!("cl.{k}"), "");
                    let refused = !f.st("refused/text").is_empty();
                    if kind == "server_login" && !app_pw {
                        p.p_plain(&t.s("cloud.nc.browserHint"), 1);
                        p.actions_start(vec![button("cloud.connect", &t.s("cloud.nc.browser")).primary().on(!busy), button("cloud.appPassword", &t.s("cloud.nc.orAppPassword")).ghost()]);
                    }
                    if kind == "keys" {
                        p.field(&t.s("cloud.s3.keyId"), vec![input("cl.keyId", &t.s("cloud.s3.keyId"), &d("keyId")).ltr()], "", "");
                        p.field(&t.s("cloud.s3.secret"), vec![input("cl.secret", &t.s("cloud.s3.secret"), &d("secret")).secret().invalid(refused)], "", "");
                        p.field(&t.s("cloud.s3.sessionToken"), vec![input("cl.session", &t.s("cloud.s3.sessionToken"), &d("session")).secret()], &t.s("cloud.s3.sessionTokenHelp"), "");
                        p.p_plain(&t.s("cloud.s3.permissions"), 1);
                    }
                    if kind == "bot_token" {
                        p.field(&t.s("cloud.telegram.token"), vec![input("cl.secret", &t.s("cloud.telegram.token"), &d("secret")).secret().invalid(refused)], &t.s("cloud.telegram.tokenHelp"), "");
                    }
                    if kind == "user_password" || (kind == "server_login" && app_pw) {
                        p.field(&t.s("cloud.dav.user"), vec![input("cl.user", &t.s("cloud.dav.user"), &d("user")).ltr()], "", "");
                        p.field(&t.s("cloud.dav.password"), vec![input("cl.secret", &t.s("cloud.dav.password"), &d("secret")).secret().invalid(refused)], "", "");
                        let open = cx.st.open.get("cl.2fa").copied().unwrap_or(false);
                        p.g(8.0 + 8.0).summary("cl.2fa", &t.s("cloud.twoFactor.q"), open, false, 0);
                        if open {
                            p.g(4.0).para(&t.s("cloud.twoFactor.help"), 0, false);
                        }
                        p.g(8.0 + 8.0);
                    }
                    if kind == "email_password" {
                        p.field(&t.s("cloud.mf.email"), vec![input("cl.email", &t.s("cloud.mf.email"), &d("email")).ltr()], "", "");
                        p.field(&t.s("cloud.mf.password"), vec![input("cl.secret", &t.s("cloud.mf.password"), &d("secret")).secret().invalid(refused)], &t.s("cloud.mf.passwordHint"), "");
                    }
                    if let Some(c) = cx.data("cloudTested") {
                        let ok = c.st("state") == "connected";
                        let mut lines = vec![t.s(test_message_key(c, pv))];
                        if !c.st("account").is_empty() {
                            lines.push(format!("{} {}", t.s("cloud.accountIs"), c.st("account")));
                        }
                        // the address the test used in place of the one typed: the form now holds it
                        if let Some(a) = cx.data("cloudAdopted").and_then(Value::as_str).filter(|a| !a.is_empty()) {
                            lines.push(t.t("cloud.test.adopted", &[("address", t.ltr(a).into())]));
                        }
                        if !ok {
                            let reason = if c.st("access/kind") == "unavailable" { c.st("access/reason") } else { c.st("error/message") };
                            if !reason.is_empty() {
                                lines.push(reason.to_string());
                            }
                        }
                        p.notice(&lines.join("\n"), if ok { 0 } else if c.st("state") == "offline" { 0 } else { 5 });
                    }
                    if refused {
                        let mut s = f.st("refused/text").to_string();
                        if !f.st("refused/detail").is_empty() {
                            s = format!("{s}\n{}", f.st("refused/detail"));
                        }
                        p.notice(&s, 5);
                    }
                    let typed = typed_secret(cx, f).is_some();
                    let testing = cx.data.contains_key("cloudTesting");
                    let connecting = cx.data.contains_key("cloudConnecting");
                    let mut b = Vec::new();
                    if f.at("reconnect").is_null() {
                        b.push(button("cloud.back2", &t.s("cloud.flow.back")).ghost());
                    }
                    if secrets {
                        b.push(button("cloud.test", &t.s(if testing { "cloud.status.testing" } else { "cloud.test" })).on(!busy && !connecting && !testing && typed));
                    }
                    if secrets || kind != "server_login" {
                        b.push(button("cloud.connect", &t.s(if secrets { "cloud.finish" } else { "cloud.signIn" })).primary().on(!busy && !connecting && !testing && (!secrets || typed)));
                    }
                    b.push(button("cloud.close", &t.s("common.cancel")).ghost());
                    p.actions_start(b);
                }
            }
        }
        _ => {
            for line in done_lines(t, f) {
                p.p_plain(&line, 0);
            }
            p.actions_start(vec![button("cloud.close", &t.s("common.close")).primary()]);
        }
    }
    p.sub_end();
}

/// The done step's text: the address Finish saved in place of the one typed,
/// when it did (RC2 issue 08), then what to do next.
fn done_lines(t: &Lang, f: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(a) = f.at("adopted").as_str().filter(|a| !a.is_empty()) {
        lines.push(t.t("cloud.flow.adopted", &[("address", t.ltr(a).into())]));
    }
    lines.push(t.s("cloud.flow.doneHint"));
    lines
}

/// `testMessageKey`.
fn test_message_key(c: &Value, provider: &str) -> &'static str {
    match c.st("state") {
        "connected" => "cloud.test.ok",
        "limited" => "cloud.test.limited",
        "offline" => "cloud.test.offline",
        "auth_required" => {
            if provider == "webdav" || provider == "nextcloud" {
                "cloud.test.twoFactor"
            } else if signs_in_on_its_page(provider) {
                "cloud.test.expired"
            } else {
                "cloud.test.auth"
            }
        }
        _ => {
            if c.st("error/code") == "untrusted" {
                "cloud.test.untrusted"
            } else {
                "cloud.test.failed"
            }
        }
    }
}

/// `DestinationRow`: one connected place, what it is, what was found, and what can be done.
fn destination_row(p: &mut Page, cx: &Cx, d: &Value, c: Option<&Value>, busy: bool) {
    let t = cx.t;
    let id = d.un("id").unwrap_or(0);
    let pv = d.st("target/provider");
    let state = destination_status(d, c);
    let again = state == "auth_required" || d.st("attention") == "sign_in_again";
    let account = c.map(|c| c.st("account")).filter(|a| !a.is_empty()).unwrap_or(d.st("account"));
    let mut muted = format!(" · {}", provider_name(t, pv));
    if !account.is_empty() {
        muted.push_str(&format!(" · {account}"));
    }
    if let Some(s) = c.map(|c| c.st("server")).filter(|s| !s.is_empty()) {
        muted.push_str(&format!(" · {s}"));
    }
    let mut detail = Vec::new();
    if let Some(k) = c.and_then(|c| match (c.st("state"), c.st("access/kind")) {
        ("connected" | "testing", "writable") => Some("cloud.access.writable"),
        ("connected" | "testing", "will_be_created") => Some("cloud.access.willCreate"),
        ("connected" | "testing", "exists") => Some("cloud.access.unconfirmed"),
        _ => None,
    }) {
        detail.push(t.s(k));
    }
    if state == "connected" {
        if let Some(ch) = c.and_then(|c| c.at("checked_unix").as_i64()) {
            detail.push(t.t("cloud.verifiedAt", &[("time", crate::dates::date_time(ch * 1000, t.locale).into())]));
        }
    }
    if let Some(total) = c.and_then(|c| c.at("quota/total").as_u64()).filter(|n| *n > 0) {
        detail.push(t.t("cloud.quota", &[("used", t.bytes(c.and_then(|c| c.at("quota/used").as_u64()).unwrap_or(0)).into()), ("total", t.bytes(total).into())]));
    }
    let verified = c.and_then(|c| c.at("verified_unix").as_i64()).or(d.at("verified_unix").as_i64());
    let why = match state.as_str() {
        "unverified" => Some(match verified {
            Some(v) => t.t("cloud.previously", &[("time", crate::dates::date_time(v * 1000, t.locale).into())]),
            None => t.s("cloud.verifiedNever"),
        }),
        "limited" => c.map(|c| if c.st("access/kind") == "unavailable" { c.st("access/reason").to_string() } else { c.st("error/message").to_string() }),
        "offline" => Some(t.s("cloud.test.offline")),
        "failed" => c.map(|c| c.st("error/message").to_string()),
        _ => None,
    }
    .filter(|s| !s.is_empty());
    if let Some(w) = &why {
        detail.push(w.clone());
    }
    let mut line = vec![text(d.st("label")).weight(400), text(muted).tone(1).fr(1.0)];
    line.push(text(t.s(&format!("cloud.status.{state}"))).weight(600).tone(match status_tone(&state) {
        1 => 3,
        3 => 4,
        4 => 5,
        _ => 1,
    }).gap(8.0));
    if d.st("attention") == "storage_full" {
        line.push(text(t.s("cloud.attention.full")).tone(4).gap(8.0));
    }
    if again {
        line.push(text(t.s("cloud.attention.signIn")).tone(4).gap(8.0));
    }
    let dis = busy || state == "disconnecting";
    let mut acts = if state == "testing" { vec![button(&format!("dest.cancelTest:{id}"), &t.s("common.cancel")).small()] } else { vec![button(&format!("dest.test:{id}"), &t.s("cloud.test")).small().on(!dis)] };
    if again {
        acts.push(button(&format!("dest.reconnect:{id}"), &t.s(if signs_in_on_its_page(pv) { "cloud.reconnect" } else { "cloud.list.newKeys" })).small().primary().on(!busy));
    }
    if pv == "nextcloud" || pv == "webdav" {
        acts.push(button(&format!("dest.browse:{id}"), &t.s("explorer.browse")).small().primary().icon("folder-open").on(state != "disconnecting"));
    }
    acts.push(button(&format!("dest.edit:{id}"), &t.s("common.edit")).small().on(!dis));
    acts.push(icon_button(&format!("dest.remove:{id}"), "trash", &t.s("cloud.remove")).on(!dis));
    // AutoSend (GUI-108)
    let rules = cx.data("destRules").and_then(|m| m.get(id.to_string())).and_then(Value::as_array).cloned();
    if let Some(rules) = rules {
        let on_: Vec<&str> = rules.iter().filter(|r| r.bo("enabled")).map(|r| r.st("name")).collect();
        if !on_.is_empty() {
            line.push(text(t.t("cloud.auto.on", &[("names", on_.join(", ").into())])).tone(1).gap(8.0));
            line.push(button("dest.openRules", &t.s("cloud.auto.openRules")).small().ghost().gap(4.0));
        } else if cx.form(&format!("auto:{id}")).is_some() {
            let cats = cx.snap.arr("categories");
            let mut o = vec![t.s("cloud.auto.all")];
            o.extend(cats.iter().map(|x| category_label(x, t)));
            let cur = cx.form(&format!("auto:{id}")).and_then(Value::as_u64).unwrap_or(0) as usize;
            line.push(select(&format!("dest.autoCat:{id}"), &t.s("cloud.auto.category"), o, cur).narrow().gap(8.0));
            line.push(button(&format!("dest.autoSave:{id}"), &t.s("common.save")).small().primary().on(!cats.is_empty()).gap(4.0));
            line.push(button(&format!("dest.autoCancel:{id}"), &t.s("common.cancel")).small().ghost().gap(4.0));
        } else {
            line.push(button(&format!("dest.auto:{id}"), &t.s("cloud.auto.set")).small().ghost().gap(8.0));
        }
    }
    line.extend(spaced(acts, 8.0).into_iter().enumerate().map(|(i, c)| if i == 0 { OptCtl { gap: 8.0, ..c } } else { c }));
    // .cloud-row: 4 px above and below, a line under it
    p.g(if p.rows.last().is_some_and(|r| r.kind == 12) { 0.0 } else { STACK }).event_item(false, "", 0, line);
    if !detail.is_empty() {
        p.g(0.0).para(&detail.join("   "), 1, true);
    }
}

/// The address a connection test used in place of the one typed, put into the form's own field
/// (`server` for Nextcloud, `endpoint` for WebDAV); other providers have none to change.
fn adopt_endpoint(f: &mut Value, address: &str) {
    let k = match f.at("target").st("provider") {
        "nextcloud" => "server",
        "webdav" => "endpoint",
        _ => return,
    };
    f["target"][k] = address.into();
}

/// The upload limit typed, in KB/s: a number (0, or the empty box of the reference's number input, is no
/// limit); None for anything else.
fn limit_kb_of(text: &str) -> Option<f64> {
    let s = text.trim();
    if s.is_empty() {
        return Some(0.0);
    }
    s.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn edit_flow(c: &Rc<Ctl>, f: impl FnOnce(&mut Value)) {
    let existing = c.st.borrow().forms.get("g:cloud").cloned();
    let Some(mut d) = existing else { return };
    f(&mut d);
    c.st.borrow_mut().forms.insert("g:cloud".into(), d);
    forget_test(c);
    c.refresh();
}

/// Round 98 (O1): a test speaks for the form as it was; any change, and it no longer does (the reference's
/// `setTested(null)`, which holds the test's result and the handle Finish saves by in one record). Here they
/// are two entries and only the result line was dropped: Finish went on sending the old handle, so the Core
/// saved the credentials of the first test in place of a key or secret corrected after it, without a word,
/// and a second connection in the same Options session was refused as "that test has expired" untested.
fn forget_test(c: &Ctl) {
    let mut data = c.data.borrow_mut();
    data.remove("cloudTested");
    data.remove("cloudTestHandle");
}

/// A key, secret, token, name, address or code was typed into the form.
fn retyped(c: &Rc<Ctl>) {
    forget_test(c);
    c.refresh();
}

/// `forgetTyped`: every key, token, password and code that was typed.
fn forget_typed(c: &Rc<Ctl>) {
    c.st.borrow_mut().drafts.retain(|k, _| !matches!(k.as_str(), "cl.keyId" | "cl.secret" | "cl.session" | "cl.user" | "cl.email" | "cl.code"));
    forget_test(c);
    if let Some(f) = c.st.borrow_mut().forms.get_mut("g:cloud") {
        f["refused"] = Value::Null;
    }
}

fn close_flow(c: &Rc<Ctl>) {
    let handle = c.st.borrow().forms.get("g:cloud").and_then(|f| f.at("signIn/handle").as_u64());
    if let Some(h) = handle {
        let core = app::core();
        app::spawn(async move { core.cancel_cloud_sign_in(h as u32).await }, |_| {});
    }
    forget_typed(c);
    c.st.borrow_mut().forms.remove("g:cloud");
    c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("cl."));
    c.refresh();
}

/// `choose`: a service picked (a card's button, step 1), or a place to sign in again or change.
fn choose(c: &Rc<Ctl>, pv: &str, again: Option<&Value>, edit: bool) {
    forget_typed(c);
    let snap = c.snap.borrow().clone();
    let presets: Vec<Value> = c.data.borrow().get("cloudProviders").and_then(|l| l.as_array().and_then(|l| l.iter().find(|x| x.st("provider") == "s3").map(|x| x.arr("presets").to_vec()))).unwrap_or_default();
    let _ = snap;
    let f = match again {
        Some(d) => json!({ "step": if edit { 2 } else { 3 }, "provider": pv, "reconnect": if edit { Value::Null } else { d.at("id").clone() }, "edit": if edit { d.at("id").clone() } else { Value::Null }, "label": d.st("label"), "target": d.at("target"), "conflict": d.st("conflict"), "preset": null, "account": "" }),
        None => {
            let mut target = blank_target(pv);
            let mut preset = Value::Null;
            if pv == "s3" {
                if let Some(first) = presets.first() {
                    preset = first.at("id").clone();
                    target["region"] = first.at("region").clone();
                    target["path_style"] = first.at("path_style").clone();
                }
            }
            json!({ "step": 2, "provider": pv, "reconnect": null, "edit": null, "label": "", "target": target, "conflict": "keep_both", "preset": preset, "account": "" })
        }
    };
    c.st.borrow_mut().forms.insert("g:cloud".into(), f);
    c.refresh();
}

fn cx_of<'a>(c: &'a Ctl, f: impl FnOnce(&Cx) -> Value) -> Value {
    let snap = c.snap.borrow();
    let prefs = super::read_prefs(app::prefs());
    let data = c.data.borrow();
    let st = c.st.borrow();
    let t = app::lang();
    let cx = Cx { t: &t, snap: &snap, s: snap.at("settings"), prefs: &prefs, level: 1, data: &data, st: &st, busy: false, page: "cloud" };
    f(&cx)
}

/// A device or browser sign-in finishes on the provider's page: ask the Core how it went until it is over.
fn poll_sign_in(c: &Rc<Ctl>, handle: u32, name: String) {
    let me = Rc::downgrade(c);
    let timer = Rc::new(slint::Timer::default());
    let keep = timer.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(2), move || {
        let Some(c) = me.upgrade() else { return };
        let still = c.st.borrow().forms.get("g:cloud").and_then(|f| f.at("signIn/handle").as_u64()) == Some(handle as u64);
        if !still {
            keep.stop();
            return;
        }
        let core = app::core();
        let me2 = Rc::downgrade(&c);
        let keep2 = keep.clone();
        let name = name.clone();
        app::spawn(async move { serde_json::to_value(core.cloud_sign_in_state(handle).await).unwrap_or_default() }, move |s| {
            let Some(c) = me2.upgrade() else { return };
            if s.is_null() || s.st("state") == "waiting" {
                return;
            }
            keep2.stop();
            let t = app::lang();
            if s.st("state") == "connected" {
                finished(&c, name);
            } else {
                c.toast(if s.st("state") == "failed" { s.st("message").to_string() } else { t.s(if s.st("state") == "denied" { "cloud.denied" } else { "cloud.expired" }) }, 2);
                edit_flow(&c, |f| f["signIn"] = Value::Null);
            }
        });
    });
    std::mem::forget(timer);
}

fn finished(c: &Rc<Ctl>, name: String) {
    forget_typed(c);
    c.toast(app::lang().s("cloud.connected"), 0);
    edit_flow(c, |f| {
        f["step"] = 4.into();
        f["done"] = name.into();
        f["signIn"] = Value::Null;
    });
    c.reload();
    c.load("cloud");
}

fn open_sign_in_page(handle: u32) {
    let core = app::core();
    app::spawn(async move { core.cloud_sign_in_page(handle).await }, |url| {
        if let Some(u) = url {
            crate::shellops::open_url(&u);
        }
    });
}

pub fn act(c: &Rc<Ctl>, id: &str, v: &str) -> bool {
    let core = app::core();
    let t = app::lang();
    // ── integrations ──
    match id {
        "debrid.token" => return true,
        "debrid.connect" => {
            let token = c.st.borrow().drafts.get("debrid.token").cloned().unwrap_or_default().trim().to_string();
            c.run(async move { core.connect_debrid(from_json(json!("real_debrid"))?, token).await.map(|_| ()).map_err(Into::into) }, |c, _| {
                c.st.borrow_mut().drafts.remove("debrid.token");
                c.toast(app::lang().s("options.debrid.saved"), 0);
            });
            return true;
        }
        "debrid.verify" => {
            c.run(async move { core.verify_debrid().await.map(|_| ()).map_err(Into::into) }, |c, _| c.toast(app::lang().s("options.debrid.verified"), 0));
            return true;
        }
        "debrid.disconnect" => {
            let me = Rc::downgrade(c);
            c.ask(
                Ask { title: t.s("options.debrid.disconnect"), body: t.s("options.debrid.disconnectBody"), tone: 1, buttons: vec![(t.s("common.cancel"), 0), (t.s("options.debrid.disconnect"), 3)], cancel: 0, ..Default::default() },
                Box::new(move |i| {
                    if let (1, Some(c)) = (i, me.upgrade()) {
                        let core = app::core();
                        c.run(async move { core.disconnect_debrid().await.map_err(Into::into) }, |c, _| c.toast(app::lang().s("options.debrid.removed"), 0));
                    }
                }),
            );
            return true;
        }
        "debrid.use" => {
            let want = on(v);
            c.run(async move { core.set_debrid_enabled(want).await.map_err(Into::into) }, |_, _| {});
            return true;
        }
        // ── providers ──
        "providers.folder" => {
            let dir = core.providers_folder();
            if let Err(e) = std::fs::create_dir_all(&dir).map_err(io_error) {
                c.toast(super::command_error(&t, &e), 2);
            } else {
                crate::shellops::open_folder(&dir.to_string_lossy());
            }
            return true;
        }
        "providers.refresh" => {
            c.load("providers");
            return true;
        }
        _ => {}
    }
    if let Some(pid) = id.strip_prefix("provider.on:") {
        let (pid, want) = (pid.to_string(), on(v));
        c.run(async move { core.set_provider_enabled(&pid, want).await.map_err(Into::into) }, |c, _| c.load("providers"));
        return true;
    }
    // ── cloud ──
    if let Some(pv) = id.strip_prefix("cloud.choose:") {
        choose(c, pv, None, false);
        return true;
    }
    if let Some(k) = id.strip_prefix("cl.t:") {
        let Some(x) = after(v, "edit:") else { return true };
        let (k, x) = (k.to_string(), x.to_string());
        c.st.borrow_mut().drafts.remove(id);
        edit_flow(c, move |f| {
            f["target"][k.as_str()] = if k == "api_base" && x.trim().is_empty() { Value::Null } else { x.into() };
            f["issue"] = Value::Null;
        });
        return true;
    }
    for (prefix, what) in [("dest.test:", 0), ("dest.cancelTest:", 1), ("dest.reconnect:", 2), ("dest.edit:", 3), ("dest.remove:", 4), ("dest.browse:", 5), ("dest.auto:", 6), ("dest.autoCancel:", 7), ("dest.autoSave:", 8), ("dest.autoCat:", 9)] {
        let Some(did) = id.strip_prefix(prefix) else { continue };
        let did: u32 = did.parse().unwrap_or(0);
        let d = c.snap.borrow().at("settings/cloud").arr("destinations").iter().find(|x| x.un("id") == Some(did as u64)).cloned();
        let Some(d) = d else { return true };
        match what {
            0 => c.run(async move { core.test_cloud_destination(did).await.map(|_| ()).map_err(Into::into) }, |c, _| c.load("cloud")),
            1 => {
                app::spawn(async move { core.cancel_cloud_test(did).await }, |_| {});
            }
            2 => choose(c, d.st("target/provider"), Some(&d), false),
            3 => choose(c, d.st("target/provider"), Some(&d), true),
            4 => {
                // what else it changes, said before it does (GUI-104, GUI-110)
                let me = Rc::downgrade(c);
                let on_remove = c.data.borrow().get("cloudProviders").and_then(|l| l.as_array().and_then(|l| l.iter().find(|x| x.st("provider") == d.st("target/provider")).map(|x| x.st("facts/on_remove").to_string()))).unwrap_or_default();
                app::spawn(async move { core.cloud_destination_rules(did).await }, move |rules| {
                    let Some(c) = me.upgrade() else { return };
                    let t = app::lang();
                    let mut detail = Vec::new();
                    if !rules.is_empty() {
                        detail.push(t.t("cloud.removeRules", &[("names", rules.iter().map(|r| r.name.clone()).collect::<Vec<_>>().join(", ").into())]));
                    }
                    if !on_remove.is_empty() {
                        detail.push(t.t(&format!("cloud.onRemove.{on_remove}"), &[("provider", provider_name(&t, d.st("target/provider")).into())]));
                    }
                    let me = Rc::downgrade(&c);
                    c.ask(
                        Ask { title: t.s("cloud.remove"), body: t.t("cloud.removeBody", &[("name", d.st("label").into())]), detail: detail.join(" "), tone: 1, buttons: vec![(t.s("common.cancel"), 0), (t.s("cloud.remove"), 3)], cancel: 0 },
                        Box::new(move |i| {
                            if let (1, Some(c)) = (i, me.upgrade()) {
                                let core = app::core();
                                c.run(async move { core.remove_cloud_destination(did).await.map_err(Into::into) }, |c, _| c.load("cloud"));
                            }
                        }),
                    );
                });
            }
            5 => crate::windows::open_tool(&format!("cloud_explorer:{did}"), None),
            6 => {
                c.st.borrow_mut().forms.insert(format!("auto:{did}"), 0.into());
                c.refresh();
            }
            7 => {
                c.st.borrow_mut().forms.remove(&format!("auto:{did}"));
                c.refresh();
            }
            8 => {
                let cats: Vec<String> = c.snap.borrow().arr("categories").iter().map(|x| x.st("id").to_string()).collect();
                let pick = c.st.borrow().forms.get(&format!("auto:{did}")).and_then(Value::as_u64).unwrap_or(0) as usize;
                let chosen = if pick == 0 { cats } else { cats.get(pick - 1).cloned().into_iter().collect() };
                let label = d.st("label").to_string();
                let rule = json!({ "name": t.t("cloud.auto.ruleName", &[("name", label.clone().into())]), "enabled": true, "priority": 100, "match_all": false, "conditions": chosen.iter().map(|v| json!({ "kind": "category", "value": v })).collect::<Vec<_>>(), "actions": [{ "kind": "export_to", "destination": did, "delete_local": false }], "stop": false });
                c.run(async move { core.add_rule(from_json(rule)?).await.map(|_| ()).map_err(Into::into) }, move |c, _| {
                    c.st.borrow_mut().forms.remove(&format!("auto:{did}"));
                    c.toast(app::lang().t("cloud.auto.saved", &[("name", label.into())]), 0);
                    c.load("cloud");
                });
            }
            _ => {
                c.st.borrow_mut().forms.insert(format!("auto:{did}"), v.parse::<u64>().unwrap_or(0).into());
                c.refresh();
            }
        }
        return true;
    }
    match id {
        "dest.openRules" => super::open(Some("rules")),
        "cloud.start" => {
            c.st.borrow_mut().forms.insert("g:cloud".into(), json!({ "step": 1, "provider": null, "reconnect": null, "edit": null }));
            c.refresh();
        }
        "cloud.close" => close_flow(c),
        "cloud.back1" => edit_flow(c, |f| {
            f["step"] = 1.into();
            f["provider"] = Value::Null;
        }),
        "cloud.back2" => {
            forget_typed(c);
            edit_flow(c, |f| f["step"] = 2.into());
        }
        "cl.label" | "cl.account" => {
            let Some(x) = after(v, "edit:") else { return true };
            let (k, x) = (if id == "cl.label" { "label" } else { "account" }, x.to_string());
            c.st.borrow_mut().drafts.remove(id);
            edit_flow(c, move |f| {
                f[k] = x.into();
                f["issue"] = Value::Null;
            });
        }
        "cl.preset" => {
            let presets: Vec<Value> = c.data.borrow().get("cloudProviders").and_then(|l| l.as_array().and_then(|l| l.iter().find(|x| x.st("provider") == "s3").map(|x| x.arr("presets").to_vec()))).unwrap_or_default();
            let Some(pr) = presets.get(v.parse::<usize>().unwrap_or(0)).cloned() else { return true };
            edit_flow(c, move |f| {
                f["preset"] = pr.at("id").clone();
                f["target"]["region"] = pr.at("region").clone();
                f["target"]["path_style"] = pr.at("path_style").clone();
                if !pr.st("endpoint").is_empty() {
                    f["target"]["endpoint"] = "".into();
                }
            });
        }
        "cl.private" | "cl.pathStyle" => {
            let (k, want) = (if id == "cl.private" { "private_network" } else { "path_style" }, on(v));
            edit_flow(c, move |f| f["target"][k] = want.into());
        }
        "cl.conflict" => {
            let k = if v == "1" { "fail" } else { "keep_both" };
            edit_flow(c, move |f| f["conflict"] = k.into());
        }
        "cl.advanced" | "cl.2fa" | "cloud.how" | "cloud.exports" => {
            let now = cx_of(c, |cx| match id {
                "cloud.how" => cx.st.open.get(id).copied().unwrap_or(cx.s.at("cloud").arr("destinations").is_empty()).into(),
                _ => cx.st.open.get(id).copied().unwrap_or(false).into(),
            });
            c.st.borrow_mut().open.insert(id.to_string(), !now.as_bool().unwrap_or(false));
            c.refresh();
        }
        "cl.keyId" | "cl.secret" | "cl.session" | "cl.user" | "cl.email" | "cl.code" => {
            // a change, as the other fields of the form: leaving the box (Tab to Finish) changes nothing,
            // so the test passed still stands
            if after(v, "edit:").is_some() {
                retyped(c);
            }
        }
        "cloud.appPassword" => edit_flow(c, |f| f["appPassword"] = true.into()),
        "cloud.next" => {
            // the Core says first what it would refuse, in which field, before any service is asked (GUI-105)
            let (input, edit) = cx_of(c, |cx| {
                let f = flow(cx).cloned().unwrap_or_default();
                json!([flow_input(&f, cx), f.at("edit")])
            })
            .as_array()
            .map(|a| (a[0].clone(), a[1].as_u64()))
            .unwrap_or_default();
            let found = from_json(input.clone()).ok().and_then(|i| core.check_cloud_destination(&i));
            if let Some(issue) = found {
                let issue = serde_json::to_value(issue).unwrap_or_default();
                edit_flow(c, move |f| f["issue"] = issue);
                return true;
            }
            match edit {
                Some(did) => {
                    c.run(async move { core.update_cloud_destination(did as u32, from_json(input)?).await.map_err(Into::into) }, |c, _| {
                        c.toast(app::lang().s("cloud.saved"), 0);
                        close_flow(c);
                    });
                }
                None => edit_flow(c, |f| f["step"] = 3.into()),
            }
        }
        "cloud.test" => {
            let (input, secret) = cx_of(c, |cx| {
                let f = flow(cx).cloned().unwrap_or_default();
                json!([flow_input(&f, cx), typed_secret(cx, &f)])
            })
            .as_array()
            .map(|a| (a[0].clone(), a[1].clone()))
            .unwrap_or_default();
            if secret.is_null() {
                return true;
            }
            c.data.borrow_mut().insert("cloudTesting", true.into());
            forget_test(c);
            c.data.borrow_mut().remove("cloudAdopted");
            edit_flow(c, |f| f["refused"] = Value::Null);
            let me = Rc::downgrade(c);
            app::spawn(
                async move { core.test_cloud_connection(from_json(input)?, from_json(secret)?).await.map_err(UiError::from) },
                move |r| {
                    let Some(c) = me.upgrade() else { return };
                    c.data.borrow_mut().remove("cloudTesting");
                    match r {
                        Ok(r) => {
                            let r = serde_json::to_value(r).unwrap_or_default();
                            c.data.borrow_mut().insert("cloudTested", r.at("connection").clone());
                            c.data.borrow_mut().insert("cloudTestHandle", r.at("handle").clone());
                            // the Core tested another address than the one typed (RC2 issue 08): the form
                            // takes it, so what is saved is what was tested, and the notice names it
                            if let Some(a) = r.at("endpoint").as_str().filter(|a| !a.is_empty()) {
                                if let Some(f) = c.st.borrow_mut().forms.get_mut("g:cloud") {
                                    adopt_endpoint(f, a);
                                }
                                c.data.borrow_mut().insert("cloudAdopted", a.into());
                            }
                        }
                        Err(e) => {
                            let t = app::lang();
                            let text_ = super::command_error(&t, &e);
                            if let Some(f) = c.st.borrow_mut().forms.get_mut("g:cloud") {
                                f["refused"] = json!({ "text": text_, "detail": e.message });
                            }
                        }
                    }
                    c.refresh();
                },
            );
        }
        "cloud.connect" => {
            let (input, secret, reconnect, name, kind) = cx_of(c, |cx| {
                let f = flow(cx).cloned().unwrap_or_default();
                let name = flow_input(&f, cx).st("label").to_string();
                json!([flow_input(&f, cx), typed_secret(cx, &f), f.at("reconnect"), name, sign_in_kind(cx, &f)])
            })
            .as_array()
            .map(|a| (a[0].clone(), a[1].clone(), a[2].as_u64().map(|n| n as u32), a[3].as_str().unwrap_or("").to_string(), a[4].as_str().unwrap_or("").to_string()))
            .unwrap_or_default();
            let _ = kind;
            if !secret.is_null() {
                // what a test verified is saved as it was verified
                let tested = c.data.borrow().get("cloudTestHandle").and_then(Value::as_u64);
                let secret = match tested {
                    Some(h) => json!({ "kind": "tested", "handle": h }),
                    None => secret,
                };
                c.data.borrow_mut().insert("cloudConnecting", true.into());
                c.refresh();
                let me = Rc::downgrade(c);
                app::spawn(
                    async move { core.connect_cloud_destination(reconnect, from_json(input)?, from_json(secret)?).await.map_err(UiError::from) },
                    move |r| {
                        let Some(c) = me.upgrade() else { return };
                        c.data.borrow_mut().remove("cloudConnecting");
                        match r {
                            Ok(saved) => {
                                finished(&c, name);
                                // Finish found the server's own address in place of the one typed, as a
                                // test would have (RC2 issue 08): the done step names it
                                if let Some(a) = saved.endpoint.filter(|a| !a.is_empty()) {
                                    edit_flow(&c, |f| f["adopted"] = a.into());
                                }
                            }
                            Err(e) => {
                                // the refusal stays under the fields; only the secret is cleared (GUI-095)
                                let t = app::lang();
                                let text_ = super::command_error(&t, &e);
                                c.st.borrow_mut().drafts.retain(|k, _| k != "cl.secret" && k != "cl.session");
                                // the Core takes a test's handle whether it then connects or refuses: it
                                // cannot be sent a second time (the reference's forgetTyped on a refusal)
                                forget_test(&c);
                                if let Some(f) = c.st.borrow_mut().forms.get_mut("g:cloud") {
                                    f["refused"] = json!({ "text": text_, "detail": e.message });
                                }
                                c.refresh();
                            }
                        }
                    },
                );
                return true;
            }
            c.run(async move { core.begin_cloud_sign_in(from_json(input)?, reconnect).await.map_err(Into::into) }, move |c, start| {
                let start = serde_json::to_value(start).unwrap_or_default();
                let handle = start.un("handle").unwrap_or(0) as u32;
                let kind = start.st("kind").to_string();
                edit_flow(c, |f| f["signIn"] = start);
                open_sign_in_page(handle);
                if kind == "device" || kind == "browser" {
                    poll_sign_in(c, handle, name);
                }
            });
        }
        "cloud.openPage" => {
            if let Some(h) = c.st.borrow().forms.get("g:cloud").and_then(|f| f.at("signIn/handle").as_u64()) {
                open_sign_in_page(h as u32);
            }
        }
        "cloud.finishCode" => {
            let (handle, code, name) = cx_of(c, |cx| {
                let f = flow(cx).cloned().unwrap_or_default();
                json!([f.at("signIn/handle"), cx.draft("cl.code", "").trim(), flow_input(&f, cx).st("label")])
            })
            .as_array()
            .map(|a| (a[0].as_u64().unwrap_or(0) as u32, a[1].as_str().unwrap_or("").to_string(), a[2].as_str().unwrap_or("").to_string()))
            .unwrap_or_default();
            let me = Rc::downgrade(c);
            app::spawn(async move { core.finish_cloud_sign_in(handle, &code).await.map_err(UiError::from) }, move |r| {
                let Some(c) = me.upgrade() else { return };
                match r {
                    Ok(_) => finished(&c, name),
                    Err(e) => {
                        c.toast(super::command_error(&app::lang(), &e), 2);
                        c.st.borrow_mut().drafts.remove("cl.code");
                        c.refresh();
                    }
                }
            });
        }
        "cloud.concurrent" => {
            let n = v.parse::<u8>().unwrap_or(1) + 1;
            let limit = c.snap.borrow().at("settings/cloud/upload_limit_bps").as_u64();
            c.run(async move { core.set_cloud_settings(Some(n), limit).await.map_err(Into::into) }, |_, _| {});
        }
        "cloud.limit" => {
            let Some(x) = after(v, "blur:") else { return true };
            // nothing was typed: nothing to save (every blur sent the stored value again)
            if !c.st.borrow().drafts.contains_key("cloud.limit") {
                return true;
            }
            // round 98 (O14): "500k" is not a limit of zero: the box says so and keeps what was typed
            let Some(kb) = limit_kb_of(x) else {
                c.refresh();
                return true;
            };
            let conc = c.snap.borrow().at("settings/cloud/max_concurrent").as_u64().map(|n| n as u8);
            c.run(async move { core.set_cloud_settings(conc, if kb > 0.0 { Some((kb * 1024.0) as u64) } else { None }).await.map_err(Into::into) }, |c, _| {
                c.st.borrow_mut().drafts.remove("cloud.limit");
            });
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tested_address_replaces_only_the_address_field_of_a_server_form() {
        let mut f = json!({ "provider": "webdav", "target": { "provider": "webdav", "endpoint": "https://nc.example", "folder": "VoltGet", "private_network": false } });
        adopt_endpoint(&mut f, "https://nc.example/remote.php/dav/files/ana/");
        assert_eq!(f["target"], json!({ "provider": "webdav", "endpoint": "https://nc.example/remote.php/dav/files/ana/", "folder": "VoltGet", "private_network": false }));
        let mut n = json!({ "target": { "provider": "nextcloud", "server": "https://h/nc/index.php/apps/files/?dir=/", "folder": "" } });
        adopt_endpoint(&mut n, "https://h/nc");
        assert_eq!(n["target"]["server"], "https://h/nc");
        let mut s3 = json!({ "target": { "provider": "s3", "endpoint": "https://s3.example" } });
        adopt_endpoint(&mut s3, "https://elsewhere.example");
        assert_eq!(s3["target"]["endpoint"], "https://s3.example", "no other provider's address is ever changed");
    }

    /// RC2 issue 08 (review, batch 2): Finish without a test that saved
    /// another address than the one typed says so on the done step, in every
    /// language, with the address kept left to right.
    #[test]
    fn the_done_step_names_the_address_finish_adopted() {
        for &code in crate::i18n::SUPPORTED {
            let t = Lang::new(code);
            let plain = done_lines(&t, &json!({ "step": 4, "done": "NAS" }));
            assert_eq!(plain, vec![t.s("cloud.flow.doneHint")], "{code}");
            let lines = done_lines(&t, &json!({ "step": 4, "done": "NAS", "adopted": "https://nc.example/remote.php/dav/files/ana/" }));
            assert_eq!(lines.len(), 2, "{code}");
            assert!(lines[0].contains(&t.ltr("https://nc.example/remote.php/dav/files/ana/")), "{code}: {}", lines[0]);
            assert!(!lines[0].contains("{address}") && lines[0] != "cloud.flow.adopted", "{code}: {}", lines[0]);
        }
        // owner review: it says what happened (the server pointed there; that was
        // saved), never that VoltGet found the account's address (a plain redirect)
        let en = Lang::new("en").s("cloud.flow.adopted");
        assert!(en.starts_with("The server pointed to this address") && !en.contains("found"), "{en}");
    }

    /// Round 98 (O1): a test's handle goes with its result. A key retyped, a field of the form changed, a
    /// second test started, the form closed or another service chosen: Finish no longer saves by the old
    /// test. Before, only the result line went; Finish still sent the handle, so the Core stored the first
    /// test's credentials in place of the corrected ones.
    #[test]
    fn a_changed_or_closed_form_forgets_the_test_it_passed() {
        let (c, _a) = crate::options::tests::test_ctl("cloud");
        let form = json!({ "step": 3, "provider": "s3", "reconnect": null, "edit": null, "label": "Backups", "target": { "provider": "s3", "bucket": "b" }, "conflict": "keep_both" });
        let tested = |c: &Rc<Ctl>| {
            c.st.borrow_mut().forms.insert("g:cloud".into(), form.clone());
            c.data.borrow_mut().insert("cloudTested", json!({ "state": "connected" }));
            c.data.borrow_mut().insert("cloudTestHandle", json!(7));
        };
        let handle = |c: &Rc<Ctl>| c.data.borrow().get("cloudTestHandle").and_then(Value::as_u64);
        let line = |c: &Rc<Ctl>| c.data.borrow().contains_key("cloudTested");

        tested(&c);
        assert_eq!(handle(&c), Some(7), "the test stands until something changes");
        // the secret corrected after the test
        retyped(&c);
        assert_eq!((handle(&c), line(&c)), (None, false), "a retyped key");
        // a field of the form (the label, the bucket, the conflict rule)
        tested(&c);
        edit_flow(&c, |f| f["label"] = "Other".into());
        assert_eq!((handle(&c), line(&c)), (None, false), "an edited field");
        // Back, Close, another service: everything typed is forgotten
        tested(&c);
        forget_typed(&c);
        assert_eq!((handle(&c), line(&c)), (None, false), "the typed keys forgotten");
        // a second test, whatever comes of it
        tested(&c);
        forget_test(&c);
        assert_eq!((handle(&c), line(&c)), (None, false));
        // the form closed (no sign-in under way: nothing to cancel at the Core)
        tested(&c);
        close_flow(&c);
        assert_eq!((handle(&c), line(&c)), (None, false), "the form closed");
        assert!(!c.st.borrow().forms.contains_key("g:cloud"));
    }

    /// The paths that drop a test are the ones the handlers take: a typed key (and only a typed one: leaving
    /// the box changes nothing), a new test, a refused Finish.
    #[test]
    fn the_cloud_handlers_drop_a_test_where_the_form_changes() {
        let src = include_str!("pages_services.rs").replace("\r\n", "\n");
        let act = &src[src.find("\npub fn act(").expect("act")..src.find("\n#[cfg(test)]").expect("the tests")];
        let keys = &act[act.find("\"cl.keyId\" | \"cl.secret\"").expect("the keys' arm")..];
        let keys = &keys[..keys.find("\"cloud.appPassword\"").expect("the next arm")];
        assert!(keys.contains("after(v, \"edit:\").is_some()") && keys.contains("retyped(c)"), "{keys}");
        let test = &act[act.find("\"cloud.test\" =>").expect("the test's arm")..act.find("\"cloud.connect\" =>").expect("the next arm")];
        assert!(test.contains("forget_test(c)"), "a test started takes the place of the one before");
        let connect = &act[act.find("\"cloud.connect\" =>").expect("Finish")..act.find("\"cloud.openPage\" =>").expect("the next arm")];
        assert!(connect.contains("forget_test(&c)"), "a refused Finish has used its handle up");
        // nothing drops the result line alone any more
        assert!(!act.contains("remove(\"cloudTested\")"));
    }

    /// Round 98 (O14): an upload limit that is not a number is not "no limit".
    #[test]
    fn an_upload_limit_that_is_not_a_number_is_not_saved_as_unlimited() {
        assert_eq!(limit_kb_of("500"), Some(500.0));
        assert_eq!(limit_kb_of(" 2.5 "), Some(2.5));
        assert_eq!(limit_kb_of("0"), Some(0.0), "0 means no limit, as the page says");
        assert_eq!(limit_kb_of(""), Some(0.0), "an emptied box is the reference's 0");
        for bad in ["500k", "five", "1,5", "NaN", "inf", "--"] {
            assert_eq!(limit_kb_of(bad), None, "{bad}");
        }
        let src = include_str!("pages_services.rs").replace("\r\n", "\n");
        let arm = &src[src.find("\"cloud.limit\" =>").expect("the arm")..];
        let arm = &arm[..arm.find("_ => return false").expect("the arm's end")];
        assert!(arm.contains("limit_kb_of(x)") && !arm.contains("unwrap_or(0.0)"), "{arm}");
    }
}
