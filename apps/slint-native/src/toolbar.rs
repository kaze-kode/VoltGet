// SPDX-License-Identifier: AGPL-3.0-only
//! E12: the toolbar's buttons and Customize Toolbar (main/Toolbar.tsx
//! `TOOLBAR_ITEMS`, `DEFAULT_TOOLBAR`, `separatorBefore`, `CustomizeToolbar`).
//! The chosen buttons are kept in `toolbar.json` beside the window state (the
//! WebView2 build keeps them in its own storage, `voltget.toolbar.v5`).
//!
//! What the native v1.0.0 offers is the reference's list less the windows it
//! does not have (Scheduler, Queues, Insights, Network: V1-NATIVE-GUI-PLAN §2),
//! so no customizing can bring back a button that would do nothing. Add
//! Download is the split button at the toolbar's start: it can be shown or
//! hidden, and stays first.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use slint::{Model, ModelRc, VecModel};

use crate::app;

/// A button: id, group (a separator falls between groups), caption, tooltip,
/// icon (`Icons.tb`).
pub struct Item {
    pub id: &'static str,
    pub group: &'static str,
    pub label: &'static str,
    pub tip: &'static str,
    pub icon: i32,
}

const fn it(id: &'static str, group: &'static str, label: &'static str, tip: &'static str, icon: i32) -> Item {
    Item { id, group, label, tip, icon }
}

/// `TOOLBAR_ITEMS`, in their order.
pub const ITEMS: [Item; 17] = [
    it("add", "add", "toolbar.add", "toolbar.addTip", 0),
    it("batch", "add", "toolbar.batch", "toolbar.batchTip", 16),
    it("resume", "transfer", "toolbar.resume", "toolbar.resumeTip", 1),
    it("pause", "transfer", "toolbar.pause", "toolbar.pauseTip", 2),
    it("pauseAll", "transfer", "toolbar.pauseAll", "toolbar.pauseAllTip", 3),
    it("resumeAll", "transfer", "toolbar.resumeAll", "toolbar.resumeAllTip", 14),
    it("remove", "list", "toolbar.remove", "toolbar.removeTip", 4),
    it("removeCompleted", "list", "toolbar.clearCompleted", "toolbar.clearCompletedTip", 5),
    it("openFolder", "list", "toolbar.openFolder", "toolbar.openFolderTip", 15),
    it("scheduler", "plan", "toolbar.scheduler", "toolbar.schedulerTip", 6),
    it("queues", "plan", "toolbar.queues", "toolbar.queuesTip", 7),
    it("torrentSettings", "exchange", "toolbar.torrent", "toolbar.torrentTip", 8),
    it("cloud", "exchange", "cloud.toolbar", "cloud.toolbarTip", 9),
    it("insights", "tools", "toolbar.insights", "toolbar.insightsTip", 10),
    it("network", "tools", "toolbar.network", "toolbar.networkTip", 11),
    it("browser", "tools", "toolbar.browser", "toolbar.browserTip", 12),
    it("options", "settings", "toolbar.options", "toolbar.optionsTip", 13),
];

pub fn item(id: &str) -> Option<&'static Item> {
    ITEMS.iter().find(|i| i.id == id)
}

/// What this build can put on the toolbar: every button but the windows v1.0.0 does not have.
pub fn offered() -> impl Iterator<Item = &'static Item> {
    ITEMS.iter().filter(|i| !crate::routes::HIDDEN.contains(&i.id))
}

fn is_offered(id: &str) -> bool {
    offered().any(|i| i.id == id)
}

/// `DEFAULT_TOOLBAR`, less what this build does not offer.
pub fn default_items() -> Vec<&'static str> {
    ["add", "resume", "pause", "pauseAll", "remove", "removeCompleted", "scheduler", "queues", "torrentSettings", "cloud", "insights", "network", "browser", "options"]
        .into_iter()
        .filter(|id| is_offered(id))
        .collect()
}

/// `separatorBefore`: between two neighbours of different groups, only between two buttons shown.
pub fn separator_before(items: &[&str], i: usize) -> bool {
    if i == 0 || i >= items.len() {
        return false;
    }
    let group = |id: &str| item(id).map(|x| x.group);
    group(items[i - 1]) != group(items[i])
}

/// A saved list: what is offered, each once, Add first when it is there.
pub fn cleaned(raw: &[String]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for id in raw {
        if let Some(x) = offered().find(|i| i.id == id.as_str()) {
            if !out.contains(&x.id) {
                out.push(x.id);
            }
        }
    }
    if let Some(at) = out.iter().position(|x| *x == "add") {
        out.remove(at);
        out.insert(0, "add");
    }
    out
}

fn path(dir: &Path) -> PathBuf {
    dir.join("toolbar.json")
}

pub fn load(dir: &Path) -> Vec<&'static str> {
    match std::fs::read(path(dir)).ok().and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok()) {
        Some(raw) => cleaned(&raw),
        None => default_items(),
    }
}

pub fn save(dir: &Path, items: &[&str]) {
    if let Ok(b) = serde_json::to_vec_pretty(items) {
        // Whole or not at all, as the table layout: a stop half way leaves the last one saved.
        let new = path(dir).with_extension("json.new");
        if let Err(e) = std::fs::write(&new, b).and_then(|()| std::fs::rename(&new, path(dir))) {
            tracing::warn!(error = %e, "the toolbar could not be saved");
        }
    }
}

// ── Customize Toolbar ──

/// The dialog's list: the shown buttons in their order, then the others.
pub fn dialog_list(items: &[&'static str]) -> Vec<&'static str> {
    let mut list: Vec<&'static str> = items.to_vec();
    list.extend(offered().map(|i| i.id).filter(|id| !items.contains(id)));
    list
}

/// Move Up / Move Down: `list[i]` swapped with its neighbour; Add stays first.
pub fn moved(list: &[&'static str], i: usize, up: bool) -> Option<(Vec<&'static str>, usize)> {
    let j = if up { i.checked_sub(1)? } else { i + 1 };
    if j >= list.len() || list[i] == "add" || list[j] == "add" {
        return None;
    }
    let mut next = list.to_vec();
    next.swap(i, j);
    Some((next, j))
}

/// Save: the ticked ones, in the list's order.
pub fn chosen(list: &[&'static str], on: &BTreeSet<&'static str>) -> Vec<&'static str> {
    list.iter().copied().filter(|id| on.contains(id)).collect()
}

struct Open {
    // the dialog's rows, updated in place: a new model would make new rows and lose the keyboard's place
    model: std::rc::Rc<VecModel<crate::TbCheck>>,
    list: Vec<&'static str>,
    on: BTreeSet<&'static str>,
    focus: Option<usize>,
    save: Box<dyn Fn(Vec<&'static str>)>,
}

thread_local! {
    static OPEN: RefCell<Option<Open>> = const { RefCell::new(None) };
}

fn view(o: &Open) -> crate::ToolbarView {
    let t = app::lang();
    let rows: Vec<crate::TbCheck> = o
        .list
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let x = item(id).expect("an offered button");
            crate::TbCheck { label: t.s(x.label).into(), icon: x.icon, on: o.on.contains(id), focused: o.focus == Some(i) }
        })
        .collect();
    if o.model.row_count() == rows.len() {
        for (i, r) in rows.into_iter().enumerate() {
            o.model.set_row_data(i, r);
        }
    } else {
        o.model.set_vec(rows);
    }
    let can = |up| o.focus.and_then(|i| moved(&o.list, i, up)).is_some();
    crate::ToolbarView {
        shown: true,
        // round 98 (V4): the menu entry's words without its "…" (which says a dialog follows; this is it)
        title: dialog_title(&t.s("toolbar.customize")).into(),
        rows: ModelRc::from(o.model.clone()),
        can_up: can(true),
        can_down: can(false),
        up: t.s("common.moveUp").into(),
        down: t.s("common.moveDown").into(),
        reset: t.s("common.resetDefaults").into(),
        cancel: t.s("common.cancel").into(),
        save: t.s("common.save").into(),
    }
}

fn render(o: &Open) {
    if let Some(m) = crate::windows::main() {
        m.win.set_tbc(view(o));
    }
}

/// Opens the dialog over the main window with the toolbar's buttons; `save`
/// gets the chosen ones.
pub fn open(items: &[&'static str], save: impl Fn(Vec<&'static str>) + 'static) {
    let o = Open { model: std::rc::Rc::new(VecModel::default()), list: dialog_list(items), on: items.iter().copied().collect(), focus: Some(0), save: Box::new(save) };
    render(&o);
    OPEN.with(|x| *x.borrow_mut() = Some(o));
}

fn with(f: impl FnOnce(&mut Open)) {
    OPEN.with(|x| {
        if let Some(o) = x.borrow_mut().as_mut() {
            f(o);
            render(o);
        }
    });
}

/// A row's box clicked (or Space on it): ticked or not; it is the row Move Up/Down moves.
pub fn toggle(i: i32) {
    with(|o| {
        if let Some(id) = o.list.get(i as usize).copied() {
            if !o.on.remove(id) {
                o.on.insert(id);
            }
            o.focus = Some(i as usize);
        }
    });
}

/// A row took the keyboard or was clicked.
pub fn focus(i: i32) {
    with(|o| {
        if (i as usize) < o.list.len() {
            o.focus = Some(i as usize);
        }
    });
}

/// "up", "down", "reset", "save", "cancel" (Escape, the backdrop).
pub fn answer(a: &str) {
    match a {
        "up" | "down" => with(|o| {
            if let Some((next, j)) = o.focus.and_then(|i| moved(&o.list, i, a == "up")) {
                o.list = next;
                o.focus = Some(j);
            }
        }),
        "reset" => with(|o| {
            let d = default_items();
            o.list = dialog_list(&d);
            o.on = d.into_iter().collect();
        }),
        _ => {
            if let Some(m) = crate::windows::main() {
                m.win.set_tbc(Default::default());
            }
            if let Some(o) = OPEN.with(|x| x.borrow_mut().take()) {
                if a == "save" {
                    (o.save)(chosen(&o.list, &o.on));
                }
            }
        }
    }
}

/// A menu entry's label as the title of the dialog it opens: without the
/// ellipsis at its end.
pub fn dialog_title(label: &str) -> String {
    label.trim_end_matches(|ch: char| ch == '\u{2026}' || ch == '.' || ch.is_whitespace()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hidden_windows_are_never_offered_and_the_default_follows() {
        let ids: Vec<&str> = offered().map(|i| i.id).collect();
        for h in ["scheduler", "queues", "insights", "network"] {
            assert!(!ids.contains(&h), "{h}");
        }
        assert_eq!(ids.len(), 13);
        assert_eq!(default_items(), ["add", "resume", "pause", "pauseAll", "remove", "removeCompleted", "torrentSettings", "cloud", "browser", "options"]);
        // what the toolbar showed before E12, Add being the split button
        assert_eq!(&default_items()[1..], ["resume", "pause", "pauseAll", "remove", "removeCompleted", "torrentSettings", "cloud", "browser", "options"]);
    }

    #[test]
    fn separators_fall_between_groups() {
        let d = default_items();
        let seps: Vec<usize> = (0..d.len()).filter(|i| separator_before(&d, *i)).collect();
        // Add | Resume Pause Pause All | Remove Clear Completed | Torrent Cloud | Browser | Options
        assert_eq!(seps, [1, 4, 6, 8, 9]);
        assert!(!separator_before(&d, 0) && !separator_before(&d, d.len()));
    }

    #[test]
    fn a_saved_list_is_cleaned() {
        let raw: Vec<String> = ["options", "scheduler", "bogus", "add", "options", "batch"].iter().map(|s| s.to_string()).collect();
        assert_eq!(cleaned(&raw), ["add", "options", "batch"]);
        assert!(cleaned(&[]).is_empty());
    }

    #[test]
    fn rows_move_but_add_stays_first() {
        let list = dialog_list(&default_items());
        assert_eq!(list.len(), 13);
        assert_eq!(&list[10..], ["batch", "resumeAll", "openFolder"]);
        assert_eq!(moved(&list, 2, true).map(|x| x.0[1]), Some("pause"));
        assert_eq!(moved(&list, 2, true).map(|x| x.1), Some(1));
        assert!(moved(&list, 1, true).is_none(), "nothing goes above Add");
        assert!(moved(&list, 0, false).is_none(), "Add does not move");
        assert!(moved(&list, 12, false).is_none());
        let on: BTreeSet<&str> = ["options", "add", "batch"].into_iter().collect();
        assert_eq!(chosen(&list, &on), ["add", "options", "batch"]);
    }

    #[test]
    fn every_offered_button_has_its_texts() {
        for loc in ["en", "ar", "fa"] {
            let t = crate::i18n::I18n::new(loc);
            for i in offered() {
                assert!(t.has(i.label) && t.has(i.tip), "{loc} {}", i.id);
            }
            for k in ["toolbar.customize", "common.moveUp", "common.moveDown", "common.resetDefaults"] {
                assert!(t.has(k), "{loc} {k}");
            }
        }
    }

    /// Round 98 (V4): the dialog's title is the entry's words, without the ellipsis that announces a dialog.
    #[test]
    fn the_dialog_title_has_no_ellipsis() {
        assert_eq!(dialog_title("Customize Toolbar\u{2026}"), "Customize Toolbar");
        assert_eq!(dialog_title("Customize Toolbar..."), "Customize Toolbar");
        assert_eq!(dialog_title("Customize Toolbar"), "Customize Toolbar");
        for lang in ["en", "ar", "de", "ja"] {
            let t = crate::i18n::I18n::new(lang);
            let title = dialog_title(&t.s("toolbar.customize"));
            assert!(!title.is_empty() && !title.ends_with('\u{2026}') && !title.ends_with('.'), "{lang}: {title:?}");
        }
    }
}
