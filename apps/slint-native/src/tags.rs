// SPDX-License-Identifier: AGPL-3.0-only
//! E2: Tags for the selected downloads (main/TagsDialog.tsx), in the main
//! window. Every tag in use is listed: ticked when every selected download
//! has it, mixed when some do. New tags are typed, several at once separated
//! by commas. Saving sends only what changed (Core `set_tags`), so a mixed
//! tag nobody touched stays as it is on each.

use std::cell::RefCell;

use slint::{ModelRc, VecModel};
use voltget_app_api::{DownloadId, DownloadSummary};

use crate::app;

/// How many of the selected downloads have a tag (`Mark`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    None,
    All,
    Some,
}

impl Mark {
    /// The dialog's int: 0 none, 1 all (ticked), 2 some (mixed).
    fn code(self) -> i32 {
        match self {
            Mark::None => 0,
            Mark::All => 1,
            Mark::Some => 2,
        }
    }
}

/// `tagKey` (model/downloads.ts): tags compare trimmed and case-folded.
pub fn tag_key(t: &str) -> String {
    t.trim().to_lowercase()
}

/// `hasTag`.
pub fn has_tag(tags: &[String], tag: &str) -> bool {
    let k = tag_key(tag);
    tags.iter().any(|t| tag_key(t) == k)
}

/// `tagsInUse`: every tag in use, each once, in the case first seen, sorted
/// (`localeCompare`: case-insensitive first, a lower-case letter before its
/// capital). `lists` are the downloads' tags in the list's order.
pub fn tags_in_use<'a>(lists: impl IntoIterator<Item = &'a [String]>) -> Vec<String> {
    let mut seen: Vec<(String, String)> = Vec::new();
    for tags in lists {
        for t in tags {
            let k = tag_key(t);
            if !seen.iter().any(|(sk, _)| *sk == k) {
                seen.push((k, t.clone()));
            }
        }
    }
    let mut out: Vec<String> = seen.into_iter().map(|(_, t)| t).collect();
    out.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a)));
    out
}

/// The dialog's starting marks: for each known tag, whether none, all or
/// some of `items` (each download's tags) have it.
pub fn initial_marks(items: &[&[String]], known: &[String]) -> Vec<Mark> {
    known
        .iter()
        .map(|tag| {
            let n = items.iter().filter(|d| has_tag(d, tag)).count();
            if n == 0 {
                Mark::None
            } else if n == items.len() {
                Mark::All
            } else {
                Mark::Some
            }
        })
        .collect()
}

/// A click on a tag: ticked becomes clear; clear or mixed becomes ticked.
pub fn toggled(m: Mark) -> Mark {
    if m == Mark::All {
        Mark::None
    } else {
        Mark::All
    }
}

/// `save`: what to add and remove. Only a tag whose mark changed is sent;
/// the typed tags (comma-separated, trimmed, empty ones dropped) are added.
pub fn edits(known: &[String], initial: &[Mark], marks: &[Mark], typed: &str) -> (Vec<String>, Vec<String>) {
    let mut add: Vec<String> = Vec::new();
    let mut remove: Vec<String> = Vec::new();
    for ((tag, m), was) in known.iter().zip(marks).zip(initial) {
        if *m == Mark::All && *was != Mark::All {
            add.push(tag.clone());
        }
        if *m == Mark::None && *was != Mark::None {
            remove.push(tag.clone());
        }
    }
    // round 98 (M6): also the comma an Arabic or Farsi keyboard types (the box's own placeholder shows it:
    // "عمل، لاحقًا"), and the full-width one of East Asian input
    add.extend(typed.split(TAG_SEPARATORS).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));
    (add, remove)
}

/// What separates the tags typed in the box.
pub const TAG_SEPARATORS: [char; 3] = [',', '\u{060C}', '\u{FF0C}'];

// ── the dialog, in the main window ──

struct Open {
    ids: Vec<DownloadId>,
    known: Vec<String>,
    initial: Vec<Mark>,
    marks: Vec<Mark>,
}

thread_local! {
    static OPEN: RefCell<Option<Open>> = const { RefCell::new(None) };
}

fn view(o: &Open) -> crate::TagsView {
    let t = app::lang();
    let tags: Vec<crate::TagMark> = o.known.iter().zip(&o.marks).map(|(text, m)| crate::TagMark { text: text.into(), mark: m.code() }).collect();
    crate::TagsView {
        shown: true,
        title: t.t("tags.title", &[("count", o.ids.len().into())]).into(),
        tags: ModelRc::new(VecModel::from(tags)),
        none_yet: t.s("tags.noneYet").into(),
        list_label: t.s("nav.tags").into(),
        add_label: t.s("tags.add").into(),
        placeholder: t.s("tags.addPlaceholder").into(),
        cancel: t.s("common.cancel").into(),
        save: t.s("common.save").into(),
    }
}

/// Opens the dialog for `sel` over the main window; `all` is every download
/// in the list's order, whose tags are the ones offered.
pub fn open(win: &crate::MainWindow, sel: &[DownloadSummary], all: &[&DownloadSummary]) {
    if sel.is_empty() {
        return;
    }
    let known = tags_in_use(all.iter().map(|d| d.tags.as_slice()));
    let items: Vec<&[String]> = sel.iter().map(|d| d.tags.as_slice()).collect();
    let initial = initial_marks(&items, &known);
    let o = Open { ids: sel.iter().map(|d| d.id).collect(), known, marks: initial.clone(), initial };
    win.set_tags(view(&o));
    OPEN.with(|x| *x.borrow_mut() = Some(o));
}

/// A tag's box was clicked (or Space on it).
pub fn toggle(win: &crate::MainWindow, i: i32) {
    OPEN.with(|x| {
        if let Some(o) = x.borrow_mut().as_mut() {
            if let Some(m) = o.marks.get_mut(i as usize) {
                *m = toggled(*m);
                // round 98 (M7): the row is changed in place. A new list made new rows, and the row that had
                // the keyboard was gone: Space worked once, then no key reached the dialog at all.
                use slint::Model;
                win.get_tags().tags.set_row_data(i as usize, crate::TagMark { text: o.known[i as usize].as_str().into(), mark: m.code() });
            }
        }
    });
}

/// Save (the button, Enter in the box) or Cancel (the button, Escape, the
/// backdrop). Saving closes the dialog first, as the reference does; a
/// refusal (more tags than one download may carry) is said as a toast.
pub fn answer(win: &crate::MainWindow, a: &str, typed: &str) {
    win.set_tags(Default::default());
    let Some(o) = OPEN.with(|x| x.borrow_mut().take()) else { return };
    if a != "save" {
        return;
    }
    // <input maxLength={400}>
    let typed: String = typed.chars().take(400).collect();
    let (add, remove) = edits(&o.known, &o.initial, &o.marks, &typed);
    let ids = o.ids;
    app::spawn(async move { app::core().set_tags(&ids, add, remove).await }, |r| {
        if let Err(e) = r {
            crate::tools::command_failed(&crate::error::UiError::from(e));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(x: &[&str]) -> Vec<String> {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_tags_in_use_are_listed_once_case_folded_and_sorted() {
        let a = v(&["work", "ISO"]);
        let b = v(&["Work ", "later", "iso"]);
        let c = v(&["Zeta", "alpha"]);
        assert_eq!(tags_in_use([a.as_slice(), b.as_slice(), c.as_slice()]), v(&["alpha", "ISO", "later", "work", "Zeta"]));
        assert!(tags_in_use(std::iter::empty::<&[String]>()).is_empty());
    }

    #[test]
    fn a_tag_is_ticked_when_all_have_it_and_mixed_when_some_do() {
        let a = v(&["work", "iso"]);
        let b = v(&["WORK"]);
        let known = v(&["iso", "later", "work"]);
        assert_eq!(initial_marks(&[&a, &b], &known), [Mark::Some, Mark::None, Mark::All]);
        assert_eq!(initial_marks(&[&a], &known), [Mark::All, Mark::None, Mark::All]);
        assert_eq!(toggled(Mark::Some), Mark::All);
        assert_eq!(toggled(Mark::All), Mark::None);
        assert_eq!(toggled(Mark::None), Mark::All);
    }

    #[test]
    fn saving_sends_only_what_changed_and_leaves_an_untouched_mixed_tag_alone() {
        let known = v(&["iso", "later", "work"]);
        let initial = [Mark::Some, Mark::None, Mark::All];
        // nothing touched, nothing typed: nothing to send
        assert_eq!(edits(&known, &initial, &initial, "  "), (vec![], vec![]));
        // the mixed tag ticked, the ticked one cleared
        assert_eq!(edits(&known, &initial, &[Mark::All, Mark::None, Mark::None], ""), (v(&["iso"]), v(&["work"])));
        // the mixed tag cleared: removed from those that have it
        assert_eq!(edits(&known, &initial, &[Mark::None, Mark::None, Mark::All], ""), (vec![], v(&["iso"])));
        // typed: several at once, trimmed, empty ones dropped
        assert_eq!(edits(&known, &initial, &initial, " big files, ,later ,"), (v(&["big files", "later"]), vec![]));
    }

    #[test]
    fn the_dialogs_texts_exist_in_every_shipped_language() {
        for loc in ["en", "ar", "fa", "de"] {
            let t = crate::i18n::I18n::new(loc);
            for k in ["tags.noneYet", "tags.add", "tags.addPlaceholder", "nav.tags", "common.save", "common.cancel"] {
                assert!(t.has(k), "{loc} {k}");
            }
            assert!(!t.t("tags.title", &[("count", 2usize.into())]).contains("tags."), "{loc}");
        }
        assert_eq!(crate::i18n::I18n::new("en").t("tags.title", &[("count", 1usize.into())]), "Tags for one download");
    }

    /// Round 98 (M6): the box's own placeholder in Arabic and Farsi shows the Arabic comma between tags;
    /// typed that way the three tags became one, commas and all.
    #[test]
    fn the_arabic_comma_separates_tags() {
        for lang in ["ar", "ar-EG", "fa"] {
            let typed = crate::i18n::I18n::new(lang).s("tags.addPlaceholder");
            let (add, _) = edits(&[], &[], &[], &typed);
            assert_eq!(add.len(), 3, "{lang}: {typed:?} -> {add:?}");
            assert!(add.iter().all(|t| !t.contains('\u{060C}') && !t.starts_with(' ')), "{add:?}");
        }
        assert_eq!(edits(&[], &[], &[], "work, later ,big files").0, v(&["work", "later", "big files"]));
        assert_eq!(edits(&[], &[], &[], "\u{5DE5}\u{4F5C}\u{FF0C}\u{7A0D}\u{540E}").0.len(), 2, "the full-width comma");
    }

    /// Round 98 (M7): Space on a tag made the whole list again, the row with the keyboard was gone, and no
    /// key reached the dialog any more. The row is changed in place.
    #[test]
    fn a_ticked_tag_keeps_its_row() {
        let src = include_str!("tags.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let f = &code[code.find("pub fn toggle(").expect("toggle")..];
        let f = &f[..f.find("\n}\n").unwrap()];
        assert!(f.contains("set_row_data(i as usize") && !f.contains("win.set_tags(view(o))"));
    }
}
