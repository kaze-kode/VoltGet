// SPDX-License-Identifier: AGPL-3.0-only
//! Rules and Tags & filters (PlatformPanels.tsx: RulesPanel, ConditionEditor,
//! ActionEditor, OrganizationPanel).

use std::rc::Rc;

use serde_json::{json, Value};

use super::build::*;
use super::pages_files::category_label;
use super::pages_network::queue_label;
use super::{after, from_json, on, Ask, Ctl, Cx, Put, J};
use crate::app;
use crate::error::UiError;
use crate::i18n::I18n as Lang;
use crate::OptCtl;

const MB: f64 = 1024.0 * 1024.0;
const CONDITION_KINDS: [&str; 15] = ["domain", "extension", "file_name", "mime", "size_at_least", "size_at_most", "route", "category", "tag", "browser", "provider", "network_type", "metered", "queue", "time_window"];
const ACTION_KINDS: [&str; 10] = ["set_category", "set_folder", "set_queue", "set_priority", "set_speed_limit", "set_acceleration", "avoid_metered", "add_tag", "dont_start", "export_to"];
const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

pub fn load_rules(_c: &Rc<Ctl>, put: &Put) {
    let core = app::core();
    let c2 = core.clone();
    app::spawn(async move { serde_json::to_value(c2.rules().await).unwrap_or_default() }, put("rules"));
    app::spawn(async move { serde_json::to_value(core.cloud_rules_without_destination().await).unwrap_or_default() }, put("orphaned"));
}

fn blank_condition(kind: &str) -> Value {
    match kind {
        "extension" => json!({ "kind": kind, "values": [] }),
        "size_at_least" | "size_at_most" => json!({ "kind": kind, "bytes": 100.0 * MB }),
        "file_name" => json!({ "kind": kind, "pattern": "" }),
        "route" => json!({ "kind": kind, "value": "https" }),
        "network_type" => json!({ "kind": kind, "value": "ethernet" }),
        "metered" => json!({ "kind": kind, "value": true }),
        "queue" => json!({ "kind": kind, "value": 1 }),
        "time_window" => json!({ "kind": kind, "from_minute": 22 * 60, "to_minute": 7 * 60, "days": [true, true, true, true, true, true, true] }),
        _ => json!({ "kind": kind, "value": "" }),
    }
}

fn blank_action(kind: &str) -> Value {
    match kind {
        "set_queue" => json!({ "kind": kind, "value": 1 }),
        "set_priority" => json!({ "kind": kind, "value": "high" }),
        "set_speed_limit" => json!({ "kind": kind, "bps": MB }),
        "set_acceleration" => json!({ "kind": kind, "single_connection": true }),
        "set_folder" => json!({ "kind": kind, "path": "" }),
        "avoid_metered" | "dont_start" => json!({ "kind": kind }),
        "export_to" => json!({ "kind": kind, "destination": 0, "delete_local": false }),
        _ => json!({ "kind": kind, "value": "" }),
    }
}

fn blank_rule() -> Value {
    json!({ "name": "", "enabled": true, "priority": 10, "match_all": true, "conditions": [blank_condition("extension")], "actions": [blank_action("set_folder")], "stop": false })
}

fn minutes_text(m: u64) -> String {
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// `ConditionEditor`: the value box a condition of this kind takes.
fn condition_editor(i: usize, c: &Value, cx: &Cx) -> Vec<OptCtl> {
    let t = cx.t;
    let id = |k: &str| format!("rule.c:{i}:{k}");
    let label = t.s("rules.value");
    match c.st("kind") {
        "extension" => {
            let v: Vec<&str> = c.arr("values").iter().filter_map(Value::as_str).collect();
            vec![input(&id("values"), &label, &v.join(", ")).ltr().placeholder("iso, zip, 7z")]
        }
        "size_at_least" | "size_at_most" => vec![input(&id("mb"), &label, &((c.fl("bytes").unwrap_or(0.0) / MB).round()).to_string()).narrow(), text("MB").tone(1).gap(8.0)],
        "file_name" => vec![input(&id("pattern"), &label, c.st("pattern")).ltr().placeholder("*.part?.rar")],
        "route" => {
            let r = ["https", "http", "ftp", "media", "torrent"];
            vec![select(&id("route"), &label, r.iter().map(|x| t.s(&format!("rules.route.{x}"))).collect(), r.iter().position(|x| *x == c.st("value")).unwrap_or(0))]
        }
        "category" => {
            let cats = cx.snap.arr("categories");
            let mut o = vec![String::new()];
            o.extend(cats.iter().map(|x| category_label(x, t)));
            vec![select(&id("category"), &label, o, cats.iter().position(|x| x.st("id") == c.st("value")).map(|p| p + 1).unwrap_or(0))]
        }
        "network_type" => {
            let n = ["ethernet", "wifi", "cellular", "other"];
            vec![select(&id("network"), &label, n.iter().map(|x| t.s(&format!("rules.network.{x}"))).collect(), n.iter().position(|x| *x == c.st("value")).unwrap_or(0))]
        }
        "metered" => vec![select(&id("metered"), &label, vec![t.s("rules.metered.yes"), t.s("rules.metered.no")], (!c.bo("value")) as usize)],
        "queue" => {
            let q = cx.snap.arr("queues");
            vec![select(&id("queue"), &label, q.iter().map(|x| queue_label(x, t)).collect(), q.iter().position(|x| x.at("id") == c.at("value")).unwrap_or(0))]
        }
        "provider" => vec![select(&id("provider"), &label, vec![t.s("rules.provider.none"), "Real-Debrid".into()], (c.st("value") == "real_debrid") as usize)],
        "time_window" => {
            let mut v = vec![
                input(&id("from"), &t.s("rules.from"), &minutes_text(c.un("from_minute").unwrap_or(0))).narrow(),
                text("–").tone(1).gap(8.0),
                input(&id("to"), &t.s("rules.to"), &minutes_text(c.un("to_minute").unwrap_or(0))).narrow().gap(8.0),
            ];
            for (d, name) in DAYS.iter().enumerate() {
                let on_ = c.arr("days").get(d).and_then(Value::as_bool).unwrap_or(false);
                v.push(checkbox(&format!("{}:{d}", id("day")), &t.s(&format!("day.{name}")), on_).small().gap(8.0));
            }
            v
        }
        k => {
            let ph = match k {
                "domain" => "example.com",
                "mime" => "video/*",
                "browser" => "*",
                _ => "",
            };
            vec![input(&id("value"), &label, c.st("value")).ltr().placeholder(ph)]
        }
    }
}

/// `ActionEditor`.
fn action_editor(i: usize, a: &Value, cx: &Cx) -> Vec<OptCtl> {
    let t = cx.t;
    let id = |k: &str| format!("rule.a:{i}:{k}");
    let label = t.s("rules.value");
    match a.st("kind") {
        "set_category" => {
            let cats = cx.snap.arr("categories");
            let mut o = vec![String::new()];
            o.extend(cats.iter().map(|x| category_label(x, t)));
            vec![select(&id("category"), &label, o, cats.iter().position(|x| x.st("id") == a.st("value")).map(|p| p + 1).unwrap_or(0))]
        }
        "set_folder" => vec![input(&id("path"), &label, a.st("path")).ltr(), icon_button(&id("browse"), "folder-open", &t.s("common.browse")).gap(8.0)],
        "set_queue" => {
            let q = cx.snap.arr("queues");
            vec![select(&id("queue"), &label, q.iter().map(|x| queue_label(x, t)).collect(), q.iter().position(|x| x.at("id") == a.at("value")).unwrap_or(0))]
        }
        "set_priority" => {
            let p = ["low", "normal", "high"];
            vec![select(&id("priority"), &label, p.iter().map(|x| t.s(&format!("priority.{x}"))).collect(), p.iter().position(|x| *x == a.st("value")).unwrap_or(2))]
        }
        "set_speed_limit" => {
            let kb = a.un("bps").map(|b| (b as f64 / 1024.0).round() as u64).unwrap_or(0);
            vec![input(&id("kbps"), &label, &kb.to_string()).narrow(), text(t.s("rules.kbps")).tone(1).gap(8.0)]
        }
        "set_acceleration" => vec![select(&id("accel"), &label, vec![t.s("rules.acceleration.auto"), t.s("rules.acceleration.one")], a.bo("single_connection") as usize)],
        "add_tag" => vec![input(&id("value"), &label, a.st("value"))],
        "export_to" => {
            let dests = cx.s.at("cloud").arr("destinations");
            let mut o = vec![String::new()];
            o.extend(dests.iter().map(|d| d.st("label").to_string()));
            vec![
                select(&id("dest"), &label, o, dests.iter().position(|d| d.at("id") == a.at("destination")).map(|p| p + 1).unwrap_or(0)),
                checkbox(&id("deleteLocal"), &t.s("rules.exportDeleteLocal"), a.bo("delete_local")).gap(8.0),
            ]
        }
        _ => vec![],
    }
}

pub fn rules(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    let list = cx.data("rules").and_then(Value::as_array).cloned();
    let orphaned: Vec<u64> = cx.data("orphaned").map(|o| o.as_array().map(|a| a.iter().filter_map(|u| u.un("rule")).collect()).unwrap_or_default()).unwrap_or_default();
    let draft = cx.form("rule");
    p.section(&t.s("rules.title"), &t.s("rules.help"));
    // .grid-vrules: 40px minmax(120px, 1.3fr) 56px minmax(140px, 1.6fr) auto
    p.table_begin();
    let head = |k: &str| text(t.s(k)).small().weight(600).tone(1).truncate();
    p.table_head(cells(vec![head("rules.enabled").width(40.0), head("rules.name").fr_min(1.3, 120.0), head("rules.order").width(56.0), head("rules.summary").fr_min(1.6, 140.0), text("")]));
    if list.as_ref().is_some_and(Vec::is_empty) {
        p.table_empty(&t.s("rules.none"));
    }
    for r in list.unwrap_or_default() {
        let id = r.un("id").unwrap_or(0);
        let dim = !r.bo("enabled");
        let mut summary = t.t("rules.shape", &[("conditions", r.arr("conditions").len().into()), ("actions", r.arr("actions").len().into())]);
        if r.bo("stop") {
            summary = format!("{summary} · {}", t.s("rules.stops"));
        }
        let mut what = text(summary).tone(if dim { 2 } else { 1 }).truncate().fr_min(1.6, 140.0);
        if orphaned.contains(&id) {
            what = what.sub(format!(" · {}", t.s("cloud.error.destination_removed")), 4);
        }
        p.table_row(
            cells(vec![
                checkbox(&format!("rule.on:{id}"), "", r.bo("enabled")).on(!busy).label(&t.s("rules.enabled")).width(40.0),
                text(r.st("name")).truncate().sub(format!(" v{}", r.un("version").unwrap_or(1)), 1).fr_min(1.3, 120.0),
                text(r.un("priority").unwrap_or(0).to_string()).tone(if dim { 2 } else { 0 }).width(56.0),
                what,
                icon_button(&format!("rule.edit:{id}"), "pencil", &t.s("common.edit")),
                icon_button(&format!("rule.remove:{id}"), "trash", &t.s("common.remove")).on(!busy),
            ]),
            dim,
        );
    }
    p.table_end();
    match draft {
        None => {
            p.actions(vec![button("rule.add", &t.s("rules.add")).icon("plus")]);
        }
        Some(d) => {
            let rule = d.at("rule");
            p.sub_begin();
            p.pair(
                (&t.s("rules.name"), vec![input("rule.name", &t.s("rules.name"), rule.st("name"))], "", ""),
                Some((&t.s("rules.order"), vec![input("rule.order", &t.s("rules.order"), &rule.at("priority").as_i64().unwrap_or(0).to_string()).narrow()], "", "")),
            );
            p.g(12.0).pair((&t.s("rules.match"), vec![select("rule.match", &t.s("rules.match"), vec![t.s("rules.matchAll"), t.s("rules.matchAny")], (!rule.bo("match_all")) as usize)], "", ""), None);
            for (part, kinds, key, add, add_label) in [("c", &CONDITION_KINDS[..], "conditions", "rule.addCondition", "rules.addCondition"), ("a", &ACTION_KINDS[..], "actions", "rule.addAction", "rules.addAction")] {
                // fieldset.rule-parts: 12 px above, its legend, the parts 8 px apart
                let list = rule.arr(key);
                p.g(8.0 + 12.0).group_begin();
                p.legend(&t.s(if part == "c" { "rules.when" } else { "rules.then" }));
                for (i, x) in list.iter().enumerate() {
                    let kind = x.st("kind");
                    let names: Vec<String> = kinds.iter().map(|k| t.s(&format!("rules.{}.{k}", if part == "c" { "cond" } else { "act" }))).collect();
                    let mut line = vec![select(&format!("rule.{part}:{i}:kind"), &t.s(if part == "c" { "rules.condition" } else { "rules.action" }), names, kinds.iter().position(|k| *k == kind).unwrap_or(0))];
                    let editor = if part == "c" { condition_editor(i, x, cx) } else { action_editor(i, x, cx) };
                    line.extend(editor.into_iter().enumerate().map(|(k, c)| if k == 0 { OptCtl { gap: 8.0, ..c } } else { c }));
                    line.push(icon_button(&format!("rule.{part}:{i}:remove"), "x", &t.s("common.remove")).on(list.len() > 1).gap(8.0));
                    p.g(if i == 0 { 0.0 } else { 8.0 }).line(line, 2);
                }
                p.line(vec![button(add, &t.s(add_label)).icon("plus").small()], 0);
                p.group_end();
            }
            p.check("rule.stop", &t.s("rules.stop"), &t.s("rules.stopHelp"), rule.bo("stop"), true);
            p.actions(vec![button("rule.cancel", &t.s("common.cancel")), button("rule.save", &t.s("common.save")).primary().on(!busy && !rule.st("name").trim().is_empty())]);
            p.sub_end();
        }
    }

    // the rule tester
    p.section(&t.s("rules.tester"), &t.s("rules.testerHelp"));
    let url = cx.draft("rule.testUrl", "");
    let valid = url.trim().split_once("://").is_some_and(|(s, _)| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_'));
    p.input_row(vec![input("rule.testUrl", &t.s("rules.testUrl"), &url).ltr().placeholder("https://"), button("rule.test", &t.s("rules.test")).on(valid)]);
    if let Some(o) = cx.data("ruleOutcome") {
        // .rule-outcome: a box 12 px below
        p.g(STACK + 12.0).sub_begin();
        let trace = o.arr("trace");
        if trace.is_empty() {
            p.p_plain(&t.s("rules.noneEnabled"), 1);
        }
        for tr in trace {
            let mut line = vec![text(t.s(if tr.bo("matched") { "rules.matched" } else { "rules.notMatched" })).tone(if tr.bo("matched") { 3 } else { 1 }), text(tr.st("name")).truncate().gap(8.0).fr(1.0)];
            if tr.bo("stopped") {
                line.push(text(t.s("rules.stopped")).small().tone(1).gap(8.0));
            }
            p.g(0.0).line(line, 2);
        }
        let mut first = true;
        let mut kv = |p: &mut Page, th: String, td: String| {
            p.g(if first { STACK } else { 0.0 }).kv(&th, vec![text(td)], first);
            first = false;
        };
        if !o.st("folder").is_empty() {
            kv(p, t.s("rules.act.set_folder"), o.st("folder").to_string());
        }
        if !o.st("category").is_empty() {
            kv(p, t.s("rules.act.set_category"), o.st("category").to_string());
        }
        if !o.st("priority").is_empty() {
            kv(p, t.s("rules.act.set_priority"), t.s(&format!("priority.{}", o.st("priority"))));
        }
        let tags: Vec<&str> = o.arr("tags").iter().filter_map(Value::as_str).collect();
        if !tags.is_empty() {
            kv(p, t.s("nav.tags"), tags.join(", "));
        }
        if o.bo("dont_start") {
            kv(p, t.s("rules.act.dont_start"), "✓".into());
        }
        if !o.arr("conflicts").is_empty() {
            p.help_tone(&t.t("rules.conflicts", &[("count", o.arr("conflicts").len().into())]), 4);
        }
        p.sub_end();
    }
}

pub fn organization(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let busy = cx.busy;
    let org = cx.data("organization");
    p.section(&t.s("org.tags"), &t.s("org.tagsHelp"));
    let tags = org.map(|o| o.arr("tags").to_vec()).unwrap_or_default();
    // ul.tag-list: rows 4 px apart, 8 px under the list
    for (i, tag) in tags.iter().enumerate() {
        let name = tag.st("name");
        let color = if tag.st("color").is_empty() { "#6b7280" } else { tag.st("color") };
        // Linux: no colour dialog to open (`pick_color`), so the colour is shown, not offered as a button
        p.g(if i == 0 { STACK } else { 4.0 }).line(vec![swatch(&format!("tag.color:{name}"), color, &t.s("org.color")).on(cfg!(windows)), text(name).truncate().gap(8.0), icon_button(&format!("tag.remove:{name}"), "trash", &t.s("common.remove")).gap(8.0)], 0);
    }
    let new_tag = cx.draft("tag.new", "");
    p.g(if tags.is_empty() { STACK + 8.0 } else { STACK + 8.0 }).input_row(vec![input("tag.new", &t.s("org.newTag"), &new_tag).placeholder(&t.s("org.newTag")), button("tag.add", &t.s("common.add")).icon("plus").on(!busy && !new_tag.trim().is_empty())]);

    p.section(&t.s("org.filters"), &t.s("org.filtersHelp"));
    let filters = org.map(|o| o.arr("filters").to_vec()).unwrap_or_default();
    // ul.event-list: 3 px above and below each, a line between
    if filters.is_empty() {
        p.event_item(false, &t.s("org.noFilters"), 1, vec![]);
    }
    for (i, f) in filters.iter().enumerate() {
        let id = f.un("id").unwrap_or(0);
        p.g(if i == 0 { STACK } else { 0.0 });
        p.event_item(i > 0, "", 0, vec![OptCtl { rows: -2, ..text(f.st("name")).truncate().fr(1.0) }, icon_button(&format!("filter.edit:{id}"), "pencil", &t.s("common.edit")).gap(8.0), icon_button(&format!("filter.remove:{id}"), "trash", &t.s("common.remove")).gap(8.0)]);
    }
    match cx.form("filter") {
        None => {
            p.actions(vec![button("filter.add", &t.s("org.addFilter")).icon("plus")]);
        }
        Some(d) => {
            p.sub_begin();
            p.field(&t.s("org.filterName"), vec![input("filter.name", &t.s("org.filterName"), d.st("name"))], "", "");
            p.pair((&t.s("org.words"), vec![input("filter.text", &t.s("org.words"), d.st("text"))], "", ""), Some((&t.s("org.domain"), vec![input("filter.domain", &t.s("org.domain"), d.st("domain")).ltr().placeholder("example.com")], "", "")));
            p.g(12.0).pair((&t.s("nav.tags"), vec![input("filter.tags", &t.s("nav.tags"), d.st("tags")).placeholder("work, later")], "", ""), None);
            p.actions(vec![button("filter.cancel", &t.s("common.cancel")), button("filter.save", &t.s("common.save")).primary().on(!busy && !d.st("name").trim().is_empty())]);
            p.sub_end();
        }
    }
}

fn edit_rule(c: &Rc<Ctl>, f: impl FnOnce(&mut Value)) {
    let mut d = c.st.borrow().forms.get("rule").cloned().unwrap_or_else(|| json!({ "id": null, "rule": blank_rule() }));
    f(&mut d["rule"]);
    c.st.borrow_mut().forms.insert("rule".into(), d);
    c.refresh();
}

/// The rule as Save sends it: an extension list without empty entries.
fn rule_input(r: &Value) -> Value {
    let mut r = r.clone();
    if let Some(cs) = r["conditions"].as_array_mut() {
        for c in cs {
            if c.st("kind") == "extension" {
                let v: Vec<Value> = c.arr("values").iter().filter(|x| x.as_str().is_some_and(|s| !s.is_empty())).cloned().collect();
                c["values"] = v.into();
            }
        }
    }
    let o = r.as_object_mut().unwrap();
    o.remove("id");
    o.remove("version");
    r
}

/// A change to condition / action `i`'s value from its editor.
fn part_change(c: &Rc<Ctl>, part: &str, i: usize, k: &str, v: &str, t: &Lang) {
    let key = if part == "c" { "conditions" } else { "actions" };
    let text_ = after(v, "edit:").map(str::to_string);
    let snap = c.snap.borrow().clone();
    let k = k.to_string();
    let v = v.to_string();
    let _ = t;
    edit_rule(c, move |r| {
        let Some(x) = r[key].get_mut(i) else { return };
        let idx = v.parse::<usize>().unwrap_or(0);
        match k.as_str() {
            "kind" => {
                let kinds: &[&str] = if key == "conditions" { &CONDITION_KINDS } else { &ACTION_KINDS };
                let kind = kinds[idx.min(kinds.len() - 1)];
                *x = if key == "conditions" { blank_condition(kind) } else { blank_action(kind) };
            }
            "values" => {
                if let Some(t) = text_ {
                    x["values"] = t.split(',').map(|s| Value::String(s.trim().to_string())).collect::<Vec<_>>().into();
                }
            }
            "mb" => {
                if let Some(t) = text_ {
                    x["bytes"] = (t.trim().parse::<f64>().unwrap_or(0.0).max(0.0) * MB).into();
                }
            }
            "pattern" | "value" | "path" => {
                if let Some(t) = text_ {
                    x[if k == "pattern" { "pattern" } else if k == "path" { "path" } else { "value" }] = t.into();
                }
            }
            "route" => x["value"] = ["https", "http", "ftp", "media", "torrent"][idx.min(4)].into(),
            "network" => x["value"] = ["ethernet", "wifi", "cellular", "other"][idx.min(3)].into(),
            "metered" => x["value"] = (idx == 0).into(),
            "provider" => x["value"] = (if idx == 1 { "real_debrid" } else { "none" }).into(),
            "category" => x["value"] = if idx == 0 { "".into() } else { snap.arr("categories").get(idx - 1).map(|c| c.st("id").to_string()).unwrap_or_default().into() },
            "queue" => x["value"] = snap.arr("queues").get(idx).map(|q| q.at("id").clone()).unwrap_or(1.into()),
            "priority" => x["value"] = ["low", "normal", "high"][idx.min(2)].into(),
            "accel" => x["single_connection"] = (idx == 1).into(),
            "kbps" => {
                if let Some(t) = text_ {
                    let n = t.trim().parse::<f64>().unwrap_or(0.0);
                    x["bps"] = if n > 0.0 { (n * 1024.0).into() } else { Value::Null };
                }
            }
            "dest" => x["destination"] = if idx == 0 { 0.into() } else { snap.at("settings/cloud").arr("destinations").get(idx - 1).map(|d| d.at("id").clone()).unwrap_or(0.into()) },
            "deleteLocal" => x["delete_local"] = (v == "1").into(),
            "from" | "to" => {
                if let Some(m) = after(&v, "blur:").or_else(|| after(&v, "accept:")).and_then(|s| {
                    // textMinutes: hours and minutes, clamped to the day
                    let (h, mi) = s.split_once(':').unwrap_or((s, "0"));
                    Some((h.trim().parse::<i64>().unwrap_or(0) * 60 + mi.trim().parse::<i64>().unwrap_or(0)).clamp(0, 24 * 60 - 1))
                }) {
                    x[if k == "from" { "from_minute" } else { "to_minute" }] = m.into();
                }
            }
            day if day.starts_with("day:") => {
                let d: usize = day[4..].parse().unwrap_or(0);
                x["days"][d] = (v == "1").into();
            }
            _ => {}
        }
    });
}

fn edit_filter(c: &Rc<Ctl>, f: impl FnOnce(&mut Value)) {
    let mut d = c.st.borrow().forms.get("filter").cloned().unwrap_or_else(|| json!({ "id": null, "name": "", "text": "", "domain": "", "tags": "", "groupBy": "" }));
    f(&mut d);
    c.st.borrow_mut().forms.insert("filter".into(), d);
    c.refresh();
}

pub fn act(c: &Rc<Ctl>, id: &str, v: &str) -> bool {
    let core = app::core();
    let t = app::lang();
    let reload_rules = |c: &Rc<Ctl>| c.load("rules");
    let reload_org = |c: &Rc<Ctl>| c.load("organization");
    if let Some(rest) = id.strip_prefix("rule.c:").map(|r| ("c", r)).or_else(|| id.strip_prefix("rule.a:").map(|r| ("a", r))) {
        let (part, rest) = rest;
        let (i, k) = rest.split_once(':').unwrap_or(("0", ""));
        let i: usize = i.parse().unwrap_or(0);
        match k {
            "remove" => {
                let key = if part == "c" { "conditions" } else { "actions" };
                edit_rule(c, move |r| {
                    if let Some(l) = r[key].as_array_mut() {
                        if l.len() > 1 && i < l.len() {
                            l.remove(i);
                        }
                    }
                });
            }
            "browse" => {
                let cur = c.st.borrow().forms.get("rule").map(|d| d.at("rule").arr("actions").get(i).map(|a| a.st("path").to_string()).unwrap_or_default()).unwrap_or_default();
                let mut d = rfd::FileDialog::new();
                if std::path::Path::new(&cur).is_dir() {
                    d = d.set_directory(&cur);
                }
                // Closed, opened for another rule, or the action removed while the
                // dialog was open: what was picked is for none of them.
                let of = c.st.borrow().forms.get("rule").map(|d| d["id"].clone());
                c.pick(d, crate::aside::Ask::Folder, move |c, f| {
                    let now = c.st.borrow().forms.get("rule").map(|d| (d["id"].clone(), d.at("rule").arr("actions").len()));
                    if of.is_some() && now.as_ref().map(|(id, _)| id) == of.as_ref() && now.is_some_and(|(_, n)| i < n) {
                        edit_rule(c, move |r| r["actions"][i]["path"] = f.to_string_lossy().to_string().into());
                    }
                });
            }
            "from" | "to" => {
                if after(v, "blur:").is_some() || after(v, "accept:").is_some() {
                    c.st.borrow_mut().drafts.remove(id);
                    part_change(c, part, i, k, v, &t);
                }
            }
            _ => {
                if after(v, "blur:").is_some() || after(v, "accept:").is_some() {
                    return true;
                }
                c.st.borrow_mut().drafts.remove(id);
                part_change(c, part, i, k, v, &t);
            }
        }
        return true;
    }
    if let Some(rid) = id.strip_prefix("rule.on:") {
        let rid: u64 = rid.parse().unwrap_or(0);
        let Some(r) = c.data.borrow().get("rules").and_then(|l| l.as_array().and_then(|l| l.iter().find(|x| x.un("id") == Some(rid)).cloned())) else { return true };
        let mut input = rule_input(&r);
        input["enabled"] = on(v).into();
        c.run(async move { core.update_rule(rid as u32, from_json(input)?).await.map_err(Into::into) }, move |c, _| reload_rules(c));
        return true;
    }
    if let Some(rid) = id.strip_prefix("rule.edit:") {
        let rid: u64 = rid.parse().unwrap_or(0);
        let Some(r) = c.data.borrow().get("rules").and_then(|l| l.as_array().and_then(|l| l.iter().find(|x| x.un("id") == Some(rid)).cloned())) else { return true };
        c.st.borrow_mut().forms.insert("rule".into(), json!({ "id": rid, "rule": r }));
        c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("rule."));
        c.refresh();
        return true;
    }
    if let Some(rid) = id.strip_prefix("rule.remove:") {
        let rid: u64 = rid.parse().unwrap_or(0);
        let name = c.data.borrow().get("rules").and_then(|l| l.as_array().and_then(|l| l.iter().find(|x| x.un("id") == Some(rid)).map(|x| x.st("name").to_string()))).unwrap_or_default();
        let me = Rc::downgrade(c);
        c.ask(
            Ask { title: t.s("rules.removeTitle"), body: name, tone: 1, buttons: vec![(t.s("common.cancel"), 0), (t.s("common.remove"), 3)], cancel: 0, ..Default::default() },
            Box::new(move |i| {
                if let (1, Some(c)) = (i, me.upgrade()) {
                    let core = app::core();
                    c.run(async move { core.remove_rule(rid as u32).await.map_err(Into::into) }, |c, _| c.load("rules"));
                }
            }),
        );
        return true;
    }
    if let Some(name) = id.strip_prefix("tag.color:") {
        let Some(tag) = c.data.borrow().get("organization").and_then(|o| o.arr("tags").iter().find(|x| x.st("name") == name).cloned()) else { return true };
        if let Some(color) = pick_color(tag.st("color")) {
            let mut info = tag.clone();
            info["color"] = color.into();
            c.run(async move { core.set_tag_info(from_json(info)?).await.map_err(Into::into) }, move |c, _| reload_org(c));
        }
        return true;
    }
    if let Some(name) = id.strip_prefix("tag.remove:") {
        let name = name.to_string();
        c.run(async move { core.remove_tag_info(&name).await.map_err(Into::into) }, move |c, _| reload_org(c));
        return true;
    }
    if let Some(fid) = id.strip_prefix("filter.edit:") {
        let fid: u64 = fid.parse().unwrap_or(0);
        let Some(f) = c.data.borrow().get("organization").and_then(|o| o.arr("filters").iter().find(|x| x.un("id") == Some(fid)).cloned()) else { return true };
        let tags: Vec<&str> = f.at("query/tags").as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        c.st.borrow_mut().forms.insert("filter".into(), json!({ "id": fid, "name": f.st("name"), "text": f.st("query/text"), "domain": f.st("query/domain"), "tags": tags.join(", "), "groupBy": f.st("group_by") }));
        c.refresh();
        return true;
    }
    if let Some(fid) = id.strip_prefix("filter.remove:") {
        let fid: u32 = fid.parse().unwrap_or(0);
        c.run(async move { core.remove_filter(fid).await.map_err(Into::into) }, move |c, _| reload_org(c));
        return true;
    }
    match id {
        "rule.add" => {
            c.st.borrow_mut().forms.insert("rule".into(), json!({ "id": null, "rule": blank_rule() }));
            c.refresh();
        }
        "rule.name" => {
            let Some(x) = after(v, "edit:") else { return true };
            let x = x.to_string();
            c.st.borrow_mut().drafts.remove(id);
            edit_rule(c, move |r| r["name"] = x.into());
        }
        "rule.order" => {
            let Some(x) = after(v, "edit:") else { return true };
            let n = x.trim().parse::<i64>().unwrap_or(0);
            edit_rule(c, move |r| r["priority"] = n.into());
        }
        "rule.match" => {
            let all = v == "0";
            edit_rule(c, move |r| r["match_all"] = all.into());
        }
        "rule.addCondition" => edit_rule(c, |r| {
            if let Some(l) = r["conditions"].as_array_mut() {
                l.push(blank_condition("domain"));
            }
        }),
        "rule.addAction" => edit_rule(c, |r| {
            if let Some(l) = r["actions"].as_array_mut() {
                l.push(blank_action("add_tag"));
            }
        }),
        "rule.stop" => {
            let want = on(v);
            edit_rule(c, move |r| r["stop"] = want.into());
        }
        "rule.cancel" => {
            c.st.borrow_mut().forms.remove("rule");
            c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("rule.") || k == "rule.testUrl");
            c.refresh();
        }
        "rule.save" => {
            let Some(d) = c.st.borrow().forms.get("rule").cloned() else { return true };
            let input = rule_input(d.at("rule"));
            let rid = d.at("id").as_u64().map(|n| n as u32);
            c.run(
                async move {
                    let input = from_json(input)?;
                    match rid {
                        Some(i) => core.update_rule(i, input).await?,
                        None => {
                            core.add_rule(input).await?;
                        }
                    }
                    Ok::<(), UiError>(())
                },
                |c, _| {
                    c.st.borrow_mut().forms.remove("rule");
                    c.st.borrow_mut().drafts.retain(|k, _| !k.starts_with("rule.") || k == "rule.testUrl");
                    c.load("rules");
                },
            );
        }
        "rule.testUrl" => {}
        "rule.test" => {
            let url = c.st.borrow().drafts.get("rule.testUrl").cloned().unwrap_or_default().trim().to_string();
            let sample = json!({ "url": url, "destination_dir": "", "file_name": null, "policy": { "limit_bps": null, "interfaces": { "allowed": [], "exclude_metered": false }, "strict_resume": null }, "start_immediately": false });
            let me = Rc::downgrade(c);
            app::spawn(
                async move {
                    let s = from_json(sample)?;
                    Ok::<_, UiError>(core.test_rules(s).await)
                },
                move |r| {
                    if let Some(c) = me.upgrade() {
                        match r {
                            Ok(o) => c.data.borrow_mut().insert("ruleOutcome", serde_json::to_value(o).unwrap_or_default()),
                            Err(_) => c.data.borrow_mut().remove("ruleOutcome"),
                        };
                        c.refresh();
                    }
                },
            );
        }
        "tag.new" => {}
        "tag.add" => {
            let name = c.st.borrow().drafts.get("tag.new").cloned().unwrap_or_default().trim().to_string();
            if name.is_empty() {
                return true;
            }
            c.run(async move { core.set_tag_info(from_json(json!({ "name": name, "color": null, "description": "" }))?).await.map_err(Into::into) }, |c, _| {
                c.st.borrow_mut().drafts.remove("tag.new");
                c.load("organization");
            });
        }
        "filter.add" => edit_filter(c, |_| {}),
        "filter.name" | "filter.text" | "filter.domain" | "filter.tags" => {
            let Some(x) = after(v, "edit:") else { return true };
            let (k, x) = (id["filter.".len()..].to_string(), x.to_string());
            c.st.borrow_mut().drafts.remove(id);
            edit_filter(c, move |d| d[k.as_str()] = x.into());
        }
        "filter.cancel" => {
            c.st.borrow_mut().forms.remove("filter");
            c.refresh();
        }
        "filter.save" => {
            let Some(d) = c.st.borrow().forms.get("filter").cloned() else { return true };
            let opt = |s: &str| if s.trim().is_empty() { Value::Null } else { Value::String(s.trim().to_string()) };
            let tags: Vec<String> = d.st("tags").split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            let query = json!({ "text": opt(d.st("text")), "domain": opt(d.st("domain")), "tags": tags });
            let fid = d.at("id").as_u64().map(|n| n as u32);
            let name = d.st("name").to_string();
            let group = if d.st("groupBy").is_empty() { Value::Null } else { d.at("groupBy").clone() };
            c.run(
                async move {
                    let g = if group.is_null() { None } else { Some(from_json(group)?) };
                    core.save_filter(fid, &name, from_json(query)?, g).await.map(|_| ()).map_err(Into::into)
                },
                |c, _| {
                    c.st.borrow_mut().forms.remove("filter");
                    c.load("organization");
                },
            );
        }
        _ => return false,
    }
    true
}

/// `<input type="color">`'s picker: Windows' colour dialog, from `#rrggbb`.
#[cfg(not(windows))]
fn pick_color(_start: &str) -> Option<String> {
    // Linux has no colour dialog of the system's to ask without a toolkit;
    // the colour is typed as `#rrggbb` in the box beside it.
    None
}

/// `<input type="color">`'s picker: Windows' colour dialog, from `#rrggbb`.
#[cfg(windows)]
fn pick_color(start: &str) -> Option<String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{ChooseColorW, CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW};
    let c = hex_color(start);
    let rgb = c.red() as u32 | (c.green() as u32) << 8 | (c.blue() as u32) << 16;
    let mut custom = [0u32; 16];
    let mut cc = CHOOSECOLORW {
        lStructSize: std::mem::size_of::<CHOOSECOLORW>() as u32,
        hwndOwner: std::ptr::null_mut(),
        hInstance: std::ptr::null_mut(),
        rgbResult: rgb,
        lpCustColors: custom.as_mut_ptr(),
        Flags: CC_RGBINIT | CC_FULLOPEN,
        lCustData: 0,
        lpfnHook: None,
        lpTemplateName: std::ptr::null(),
    };
    // SAFETY: a filled-in CHOOSECOLORW with 16 custom colours that outlive the call
    if unsafe { ChooseColorW(&mut cc) } == 0 {
        return None;
    }
    let v = cc.rgbResult;
    Some(format!("#{:02x}{:02x}{:02x}", v & 0xff, (v >> 8) & 0xff, (v >> 16) & 0xff))
}
