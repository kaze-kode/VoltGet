// SPDX-License-Identifier: AGPL-3.0-only
//! Categories and Archives (OptionsPanels.tsx: CategoriesPanel, ArchivesPanel).

use std::rc::Rc;

use serde_json::{json, Value};

use super::build::*;
use super::{after, from_json, on, Ask, Ctl, Cx, J};
use crate::app;

/// `categoryLabel`: a built-in category keeps its name in the reader's
/// language until the user renames it.
pub fn category_label(c: &Value, t: &crate::i18n::I18n) -> String {
    let id = c.st("id");
    let name = c.st("name");
    let builtin = match id {
        "documents" => Some(("Documents", "category.documents")),
        "video" => Some(("Video", "category.video")),
        "audio" => Some(("Audio", "category.audio")),
        "archives" => Some(("Archives", "category.archives")),
        "applications" => Some(("Applications", "category.applications")),
        "other" => Some(("Other", "category.other")),
        _ => None,
    };
    match builtin {
        Some((en, key)) if c.bo("builtin") && name == en => t.s(key),
        _ => name.to_string(),
    }
}

/// The folder a category gets automatically, as the Core defines it.
fn auto_folder(c: &Value) -> Value {
    c.at("default_folder").clone()
}

fn mode_of(c: &Value) -> &'static str {
    let folder = c.at("folder");
    if *folder == auto_folder(c) {
        "auto"
    } else if folder.is_null() {
        "main"
    } else {
        "custom"
    }
}

pub fn categories(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let organised = cx.s.bo("category_folders");
    let cats = cx.snap.arr("categories");
    let mut counts = std::collections::HashMap::<&str, usize>::new();
    for d in cx.snap.arr("downloads") {
        *counts.entry(d.st("category")).or_default() += 1;
    }
    let folder_text = |c: &Value| -> String {
        if !organised {
            return t.s("options.categories.folderMain");
        }
        match mode_of(c) {
            "main" => t.s("options.categories.folderMain"),
            "auto" => t.t("options.categories.folderAuto", &[("folder", c.st("folder").into())]),
            _ => c.st("folder").to_string(),
        }
    };
    p.section(&t.s("options.categories.title"), &t.s(if organised { "options.categories.help" } else { "options.categories.helpOff" }));
    p.table_begin();
    let head = |k: &str| text(t.s(k)).small().weight(600).tone(1).truncate();
    p.table_head(cells(vec![head("options.categories.name").fr(1.1), head("options.categories.extensions").fr(1.2), head("options.categories.folder").fr(0.9), text("")]));
    for c in cats {
        let id = c.st("id");
        let exts: Vec<&str> = c.arr("extensions").iter().filter_map(Value::as_str).collect();
        let exts = if exts.is_empty() { "—".to_string() } else { exts.join(", ") };
        let n = counts.get(id).copied().unwrap_or(0);
        let mut name = text(category_label(c, t)).truncate().fr(1.1);
        if n > 0 {
            // a bare <small>: the browser's smaller size
            name = name.sub(format!(" · {}", t.t("common.downloadsCount", &[("count", n.into())])), 1).small();
        }
        let mut row = vec![name, text(exts).tone(1).truncate().ltr().fr(1.2), text(folder_text(c)).tone(1).truncate().fr(0.9), icon_button(&format!("cat.edit:{id}"), "pencil", &t.s("common.edit"))];
        if !c.bo("builtin") {
            row.push(icon_button(&format!("cat.remove:{id}"), "trash", &t.s("common.remove")).on(!cx.busy));
        }
        p.table_row(cells(row), false);
    }
    p.table_end();
    if let Some(d) = cx.form("g:category") {
        let mode = d.st("mode");
        p.sub_begin();
        p.field(&t.s("options.categories.name"), vec![input("cat.name", &t.s("options.categories.name"), d.st("name"))], "", "");
        p.field(&t.s("options.categories.extensions"), vec![input("cat.ext", &t.s("options.categories.extensions"), d.st("extensions")).ltr()], &t.s("options.categories.extensionsHelp"), "");
        p.legend(&t.s("options.categories.folder"));
        p.g(0.0).radio("cat.mode:auto", &t.s("options.categories.modeAuto"), mode == "auto", true);
        p.g(2.0).radio("cat.mode:main", &t.s("options.categories.modeMain"), mode == "main", true);
        p.g(2.0).radio("cat.mode:custom", &t.s("options.categories.modeCustom"), mode == "custom", true);
        if mode == "custom" {
            p.g(2.0).field(&t.s("options.categories.subfolder"), vec![input("cat.custom", &t.s("options.categories.subfolder"), d.st("custom")).ltr().placeholder("Media/Movies")], &t.s("options.categories.subfolderHelp"), "");
        }
        let err = cx.err("g:category");
        if !err.is_empty() {
            p.p_plain(&err, 5);
        }
        let why = if d.st("name").trim().is_empty() {
            t.s("options.categories.needName")
        } else if mode == "custom" && d.st("custom").trim().is_empty() {
            t.s("options.categories.needFolder")
        } else {
            String::new()
        };
        p.actions(vec![button("cat.cancel", &t.s("common.cancel")), button("cat.save", &t.s("common.save")).primary().on(!cx.busy && why.is_empty())]);
        if !why.is_empty() {
            // SaveHint: why Save is not available, under it (margin 0)
            p.para(&why, 2, true);
        }
        p.sub_end();
    } else {
        p.actions_start(vec![button("cat.add", &t.s("options.categories.add")).icon("plus")]);
    }
    p.section(&t.s("options.categories.bulk"), &t.s("options.categories.bulkHelp"));
    p.actions_start(vec![button("cat.allMain", &t.s("options.categories.allInMain")).on(!cx.busy && organised), button("cat.allSub", &t.s("options.categories.allInSubfolders")).on(!cx.busy)]);
}

/// An open add or edit form is a draft the window guards (GUI-073).
pub fn dirty(cx: &Cx) -> bool {
    cx.form("g:category").is_some()
}

pub fn archives(p: &mut Page, cx: &Cx) {
    let t = cx.t;
    let a = cx.s.at("archive");
    let ok = !a.is_null();
    let dis = !cx.busy && ok;
    p.section(&t.s("options.archive.title"), &t.s("options.archive.help"));
    let pol = ["off", "ask", "auto"];
    let cur = pol.iter().position(|x| *x == a.st("policy")).unwrap_or(1);
    p.field(&t.s("options.archive.policy"), vec![select("arc.policy", &t.s("options.archive.policy"), pol.iter().map(|k| t.s(&format!("options.archive.policy.{k}"))).collect(), cur).on(dis)], &t.s("options.archive.policyHelp"), "");
    let con = ["rename", "skip", "overwrite"];
    let cur = con.iter().position(|x| *x == a.st("conflict")).unwrap_or(0);
    p.field(&t.s("options.archive.conflict"), vec![select("arc.conflict", &t.s("options.archive.conflict"), con.iter().map(|k| t.s(&format!("options.archive.conflict.{k}"))).collect(), cur).on(dis)], &t.s("options.archive.conflictHelp"), "");
    let n = a.un("concurrency").unwrap_or(1).clamp(1, 4) as usize;
    p.field(&t.s("options.archive.concurrency"), vec![select("arc.concurrency", &t.s("options.archive.concurrency"), (1..=4).map(|n| n.to_string()).collect(), n - 1).on(dis)], &t.s("options.archive.concurrencyHelp"), "");
    p.check("arc.deleteAfter", &t.s("options.archive.deleteAfter"), &t.s("options.archive.deleteAfterHelp"), a.bo("delete_after"), dis);

    p.section(&t.s("options.archive.engine"), &t.s("options.archive.engineHelp"));
    let version = a.st("engine_version");
    let status = if !version.is_empty() { t.t("options.archive.engineFound", &[("version", version.into())]) } else { t.s("options.archive.engineMissing") };
    // .field-value: as tall as a control, so facts and controls line up
    p.field(&t.s("props.status"), vec![text(status).tone(if a.st("engine_path").is_empty() { 1 } else { 3 }).value_line()], "", "");
    if !a.st("engine_path").is_empty() {
        p.field(&t.s("archive.enginePath"), vec![text(a.st("engine_path")).ltr().value_line()], "", "");
    }
    if !a.st("engine_problem").is_empty() {
        p.field(&t.s("inspector.details"), vec![text(a.st("engine_problem")).tone(4).value_line()], "", "");
    }
    if a.bo("custom_engine") {
        p.help(&t.s("options.archive.engineChosen"));
    }
    if version.is_empty() {
        p.help(&t.s("options.archive.engineGet"));
    }
    let mut b = vec![button("arc.choose", &t.s("options.archive.engineChoose")).on(dis)];
    if a.bo("custom_engine") {
        b.push(button("arc.search", &t.s("options.archive.engineSearch")).on(!cx.busy));
    }
    p.actions(b);
}

/// `.field-value`'s padding: the line as tall as a control.
trait ValueLine {
    fn value_line(self) -> crate::OptCtl;
}
impl ValueLine for crate::OptCtl {
    fn value_line(self) -> crate::OptCtl {
        crate::OptCtl { w: 0.0, rows: -1, ..self }
    }
}

fn set_archive(c: &Rc<Ctl>, change: Value) {
    let mut a = c.snap.borrow().at("settings/archive").clone();
    if a.is_null() {
        return;
    }
    if let (Some(o), Some(ch)) = (a.as_object_mut(), change.as_object()) {
        for (k, v) in ch {
            o.insert(k.clone(), v.clone());
        }
    }
    // the stored record changed a field at a time, on the last value asked for (GUI-076)
    c.snap.borrow_mut().as_object_mut().and_then(|s| s.get_mut("settings")).and_then(|s| s.as_object_mut()).map(|s| s.insert("archive".into(), a.clone()));
    let core = app::core();
    c.run(async move { core.set_archive_settings(from_json(a)?).await.map_err(Into::into) }, |_, _| {});
}

pub fn act(c: &Rc<Ctl>, id: &str, v: &str) -> bool {
    let core = app::core();
    let t = app::lang();
    // ── categories ──
    if let Some(cid) = id.strip_prefix("cat.edit:") {
        let snap = c.snap.borrow();
        if let Some(cat) = snap.arr("categories").iter().find(|x| x.st("id") == cid) {
            let mode = mode_of(cat);
            let exts: Vec<&str> = cat.arr("extensions").iter().filter_map(Value::as_str).collect();
            let d = json!({ "id": cid, "name": cat.st("name"), "extensions": exts.join(", "), "mode": mode, "custom": if mode == "custom" { cat.st("folder") } else { "" } });
            drop(snap);
            c.st.borrow_mut().forms.insert("g:category".into(), d);
            c.st.borrow_mut().errors.remove("g:category");
            c.refresh();
        }
        return true;
    }
    if let Some(cid) = id.strip_prefix("cat.remove:") {
        let name = c.snap.borrow().arr("categories").iter().find(|x| x.st("id") == cid).map(|x| x.st("name").to_string()).unwrap_or_default();
        let cid = cid.to_string();
        let me = Rc::downgrade(c);
        c.ask(
            Ask { title: t.t("options.categories.removeTitle", &[("name", name.into())]), body: t.s("options.categories.removeBody"), tone: 1, buttons: vec![(t.s("common.cancel"), 0), (t.s("common.remove"), 3)], cancel: 0, ..Default::default() },
            Box::new(move |i| {
                if let (1, Some(c)) = (i, me.upgrade()) {
                    let core = app::core();
                    c.run(async move { core.remove_category(&cid).await.map_err(Into::into) }, |_, _| {});
                }
            }),
        );
        return true;
    }
    let form = |c: &Rc<Ctl>, f: &dyn Fn(&mut Value)| {
        if let Some(d) = c.st.borrow_mut().forms.get_mut("g:category") {
            f(d);
        }
        c.refresh();
    };
    if let Some(m) = id.strip_prefix("cat.mode:") {
        let m = m.to_string();
        form(c, &move |d| d["mode"] = m.clone().into());
        return true;
    }
    match id {
        "cat.add" => {
            c.st.borrow_mut().forms.insert("g:category".into(), json!({ "id": null, "name": "", "extensions": "", "mode": "auto", "custom": "" }));
            c.st.borrow_mut().errors.remove("g:category");
            c.refresh();
        }
        "cat.name" | "cat.ext" | "cat.custom" => {
            let key = match id {
                "cat.name" => "name",
                "cat.ext" => "extensions",
                _ => "custom",
            };
            if let Some(text) = after(v, "edit:") {
                c.st.borrow_mut().drafts.remove(id);
                c.st.borrow_mut().errors.remove("g:category");
                let text = text.to_string();
                form(c, &move |d| d[key] = text.clone().into());
            }
        }
        "cat.cancel" => {
            c.st.borrow_mut().forms.remove("g:category");
            c.st.borrow_mut().errors.remove("g:category");
            c.refresh();
        }
        "cat.save" => {
            let Some(d) = c.st.borrow().forms.get("g:category").cloned() else { return true };
            let snap = c.snap.borrow();
            let cat = d.at("id").as_str().and_then(|i| snap.arr("categories").iter().find(|x| x.st("id") == i)).cloned();
            drop(snap);
            let auto = match &cat {
                Some(cat) => auto_folder(cat),
                None => Value::String(d.st("name").trim().to_string()),
            };
            let folder = match d.st("mode") {
                "main" => Value::Null,
                "auto" => auto,
                _ => Some(d.st("custom").trim().to_string()).filter(|s| !s.is_empty()).map(Value::String).unwrap_or(Value::Null),
            };
            let exts: Vec<String> = d.st("extensions").split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
            let input = json!({ "name": d.st("name").trim(), "extensions": exts, "folder": folder });
            let id = d.at("id").as_str().map(str::to_string);
            c.field_run(
                "g:category",
                async move {
                    let input = from_json(input)?;
                    match id {
                        Some(id) => core.update_category(&id, input).await.map_err(Into::into),
                        None => core.add_category(input).await.map(|_| ()).map_err(Into::into),
                    }
                },
                |c, r| {
                    if r.is_ok() {
                        c.st.borrow_mut().forms.remove("g:category");
                    }
                },
            );
        }
        "cat.allMain" => {
            c.run(async move { core.set_category_folders(false).await.map_err(Into::into) }, |_, _| {});
        }
        "cat.allSub" => {
            // the categories it changes are named first (GUI-079); then all of it or none
            let snap = c.snap.borrow();
            let changing: Vec<Value> = snap.arr("categories").iter().filter(|x| *x.at("folder") != auto_folder(x)).cloned().collect();
            drop(snap);
            let go = |c: &Rc<Ctl>| {
                let core = app::core();
                c.run(async move { core.put_categories_in_subfolders().await.map(|_| ()).map_err(Into::into) }, |_, _| {});
            };
            if changing.is_empty() {
                go(c);
                return true;
            }
            let list = changing.iter().map(|x| category_label(x, &t)).collect::<Vec<_>>().join(", ");
            let detail = changing.iter().filter(|x| mode_of(x) == "custom").map(|x| format!("{}: {}", category_label(x, &t), x.st("folder"))).collect::<Vec<_>>().join("\n");
            let me = Rc::downgrade(c);
            c.ask(
                Ask {
                    title: t.s("options.categories.allInSubfoldersTitle"),
                    body: t.t("options.categories.allInSubfoldersBody", &[("list", list.into())]),
                    detail,
                    tone: 1,
                    buttons: vec![(t.s("common.cancel"), 0), (t.s("options.categories.allInSubfolders"), 1)],
                    cancel: 0,
                },
                Box::new(move |i| {
                    if let (1, Some(c)) = (i, me.upgrade()) {
                        go(&c);
                    }
                }),
            );
        }
        // ── archives ──
        "arc.policy" => {
            let k = ["off", "ask", "auto"][v.parse::<usize>().unwrap_or(1).min(2)];
            set_archive(c, json!({ "policy": k }));
        }
        "arc.conflict" => {
            let k = ["rename", "skip", "overwrite"][v.parse::<usize>().unwrap_or(0).min(2)];
            set_archive(c, json!({ "conflict": k }));
        }
        "arc.concurrency" => set_archive(c, json!({ "concurrency": v.parse::<u64>().unwrap_or(0).min(3) + 1 })),
        "arc.deleteAfter" => set_archive(c, json!({ "delete_after": on(v) })),
        "arc.choose" => {
            // the Core checks what was picked; a file that is not a usable 7-Zip is refused there
            let current = c.snap.borrow().at("settings/archive/engine_path").as_str().map(str::to_string);
            // Linux: the console program is `7zz` (7-Zip) or `7z` (p7zip), with no extension to filter on
            #[cfg(windows)]
            let mut dialog = rfd::FileDialog::new().set_file_name("7z.exe").add_filter("7-Zip", &["exe"]);
            #[cfg(not(windows))]
            let mut dialog = rfd::FileDialog::new().set_file_name(if std::path::Path::new("/usr/bin/7zz").is_file() || !std::path::Path::new("/usr/bin/7z").is_file() { "7zz" } else { "7z" });
            if let Some(dir) = current.as_deref().map(std::path::Path::new).and_then(std::path::Path::parent).filter(|d| d.is_dir()) {
                dialog = dialog.set_directory(dir);
            } else if cfg!(not(windows)) && std::path::Path::new("/usr/bin").is_dir() {
                dialog = dialog.set_directory("/usr/bin");
            }
            c.pick(dialog, crate::aside::Ask::File, move |c, path| {
                let path = path.to_string_lossy().to_string();
                c.run(async move { core.set_archive_engine_path(Some(path)).await.map(|_| ()).map_err(Into::into) }, |_, _| {});
            });
        }
        "arc.search" => {
            c.run(async move { core.set_archive_engine_path(None).await.map(|_| ()).map_err(Into::into) }, |_, _| {});
        }
        _ => return false,
    }
    true
}
