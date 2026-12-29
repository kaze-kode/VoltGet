// SPDX-License-Identifier: AGPL-3.0-only
//! E5: the VoltGet Guide (windows/HelpWindow.tsx, help/articles.ts,
//! help/ThirdPartyNotices.tsx): getting started, how VoltGet works, each
//! feature and troubleshooting, bundled, translated and searchable offline.
//! Opened by Help › VoltGet Guide (F1), the Help menu's topics (`help:<id>`)
//! and About › Legal notices › View notices (`help:legal`).
//!
//! An article is two messages, `help.<id>.title` and `help.<id>.body`, in
//! the same locale files the WebView2 renderer ships. A body is plain text:
//! a blank line starts a paragraph, "§ Heading" is a small heading, "- item"
//! a bulleted list and "1. step" a numbered one (`blocks`).

use std::cell::RefCell;
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::app;
use crate::frame::FrameSpec;
use crate::i18n::I18n;
use crate::{HelpBlock, HelpNav, HelpNotice, HelpWindow};

/// `HELP_SECTIONS`: the list's groups and their articles, in order.
pub const SECTIONS: &[(&str, &str, &[&str])] = &[
    ("start", "help.section.start", &["gettingStarted", "howItWorks"]),
    ("features", "help.section.features", &["browser", "boost", "queues", "torrent", "organize", "insights", "security", "proxy", "backup", "cloud"]),
    ("trouble", "help.section.trouble", &["tStart", "tResume", "tBrowser", "tSpeed", "tProxy", "tDrive", "tPeers", "tScan"]),
    // the copyright line and every open-source component's notice (About › Legal notices opens it)
    ("legal", "help.section.legal", &["legal"]),
];

/// `ALL_ARTICLES`.
pub fn all() -> impl Iterator<Item = &'static str> {
    SECTIONS.iter().flat_map(|s| s.2.iter().copied())
}

#[cfg(test)]
pub fn is_article(id: &str) -> bool {
    all().any(|a| a == id)
}

fn title_key(id: &str) -> String {
    format!("help.{id}.title")
}

fn body_key(id: &str) -> String {
    format!("help.{id}.body")
}

/// Where an article's button goes: a window `windows::open_tool` opens, or
/// an Options page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Go {
    Tool(&'static str),
    Options(&'static str),
}

/// `ARTICLE_ACTIONS`, as far as the native v1.0.0 has the window: Queues,
/// Network and Insights are not in it (V1-NATIVE-GUI-PLAN §2: A1, A3, A4),
/// so the articles about them offer no button rather than one that does
/// nothing. The button's name, as `help.open` says it.
pub fn action(id: &str) -> Option<(Go, &'static str)> {
    match id {
        "browser" | "tBrowser" => Some((Go::Tool("browser"), "window.browser")),
        "organize" => Some((Go::Options("rules"), "options.page.rules")),
        "proxy" | "tProxy" => Some((Go::Options("proxy"), "options.page.proxy")),
        "backup" => Some((Go::Options("data"), "options.page.data")),
        "cloud" => Some((Go::Options("cloud"), "options.page.cloud")),
        _ => None,
    }
}

/// One block of an article body.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Block {
    P(String),
    H(String),
    Ul(Vec<String>),
    Ol(Vec<String>),
}

fn bullet(line: &str) -> Option<&str> {
    // ^[-•]\s+(.*)$
    let rest = line.strip_prefix('-').or_else(|| line.strip_prefix('•'))?;
    let text = rest.trim_start();
    (text.len() < rest.len()).then_some(text)
}

fn step(line: &str) -> Option<&str> {
    // ^\d+[.)]\s+(.*)$
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let rest = line[digits..].strip_prefix('.').or_else(|| line[digits..].strip_prefix(')'))?;
    let text = rest.trim_start();
    (text.len() < rest.len()).then_some(text)
}

/// `blocks`: a body by the conventions above. Lines of a list run until a
/// blank line or another kind of line.
pub fn blocks(body: &str) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    fn flush(out: &mut Vec<Block>, para: &mut Vec<&str>) {
        if !para.is_empty() {
            out.push(Block::P(para.join(" ")));
            para.clear();
        }
    }
    for raw in body.split('\n') {
        let line = raw.trim();
        if line.is_empty() {
            flush(&mut out, &mut para);
            continue;
        }
        if let Some(h) = line.strip_prefix('§') {
            flush(&mut out, &mut para);
            out.push(Block::H(h.trim_start().to_string()));
        } else if let Some(item) = bullet(line) {
            flush(&mut out, &mut para);
            match out.last_mut() {
                Some(Block::Ul(v)) => v.push(item.to_string()),
                _ => out.push(Block::Ul(vec![item.to_string()])),
            }
        } else if let Some(item) = step(line) {
            flush(&mut out, &mut para);
            match out.last_mut() {
                Some(Block::Ol(v)) => v.push(item.to_string()),
                _ => out.push(Block::Ol(vec![item.to_string()])),
            }
        } else {
            para.push(line);
        }
    }
    flush(&mut out, &mut para);
    out
}

/// `fold`: lower case, compatibility-decomposed, marks taken off.
pub fn fold(s: &str) -> String {
    let lower = s.to_lowercase();
    let nfkd = icu_normalizer::DecomposingNormalizerBorrowed::new_nfkd().normalize(&lower).into_owned();
    let gc = icu_properties::CodePointMapData::<icu_properties::props::GeneralCategory>::new();
    nfkd.chars().filter(|c| !icu_properties::props::GeneralCategoryGroup::Mark.contains(gc.get(*c))).collect()
}

/// `searchArticles`: every word must appear in the title or the body; a
/// match in the title ranks above one only in the body (a stable sort).
pub fn search(query: &str, t: &I18n) -> Vec<&'static str> {
    let folded = fold(query);
    let words: Vec<&str> = folded.split_whitespace().collect();
    if words.is_empty() {
        return all().collect();
    }
    let mut scored: Vec<(&'static str, usize)> = Vec::new();
    for id in all() {
        let title = fold(&t.s(&title_key(id)));
        let body = fold(&t.s(&body_key(id)));
        if !words.iter().all(|w| title.contains(w) || body.contains(w)) {
            continue;
        }
        scored.push((id, words.iter().filter(|w| title.contains(**w)).count()));
    }
    scored.sort_by(|a, b| b.1.cmp(&a.1));
    scored.into_iter().map(|s| s.0).collect()
}

/// The blocks as the article lays them out, one row each (a list item is a
/// row), with the space above each that the CSS gives it: `.help-article`
/// is a column 12 px apart, the title has 4 px under it, a heading 8 px
/// above and below, a list's items 3 px apart. Kinds: 0 p, 1 h2, 2 bullet, 3 step.
pub fn rows(blocks: &[Block]) -> Vec<(i32, String, String, f32)> {
    let mut out = Vec::new();
    let mut below = 4.0; // h1.help-title's margin-bottom
    for b in blocks {
        let (kind, items, top, bottom): (i32, Vec<String>, f32, f32) = match b {
            Block::P(t) => (0, vec![t.clone()], 0.0, 0.0),
            Block::H(t) => (1, vec![t.clone()], 8.0, 8.0),
            Block::Ul(v) => (2, v.clone(), 0.0, 0.0),
            Block::Ol(v) => (3, v.clone(), 0.0, 0.0),
        };
        for (i, text) in items.into_iter().enumerate() {
            let above = if i == 0 { below + 12.0 + top } else { 3.0 };
            let marker = match kind {
                2 => "\u{2022}".to_string(),
                3 => format!("{}.", i + 1),
                _ => String::new(),
            };
            out.push((kind, text, marker, above));
        }
        below = bottom;
    }
    out
}

// ── the third-party notices (help/ThirdPartyNotices.tsx) ──

/// `legal/third-party-notices.json`, generated from what this native build
/// ships (`node scripts/third-party-notices.mjs --app native`: its Rust graph
/// with the vendored Slint patches, the Inter fonts and Lucide icons it
/// embeds, libtorrent/OpenSSL/Boost, and the CLI and browser host beside it)
/// and bundled with the app: nothing is fetched from anywhere else. Not the
/// WebView2 build's list, which names Tauri and React and no Slint.
#[cfg(not(target_os = "linux"))]
const NOTICES_JSON: &str = include_str!("../legal/third-party-notices.json");
/// The Linux package's own list (`--target linux`): what that build links,
/// without the installer and without OpenSSL, which is the system's there.
#[cfg(target_os = "linux")]
const NOTICES_JSON: &str = include_str!("../legal/linux/third-party-notices.json");

#[derive(serde::Deserialize)]
pub struct Notices {
    pub components: Vec<Component>,
    pub texts: Vec<String>,
}

#[derive(serde::Deserialize)]
pub struct Component {
    pub name: String,
    pub version: String,
    pub license: String,
    pub url: String,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub texts: Vec<usize>,
}

pub fn notices() -> Option<Notices> {
    serde_json::from_str(NOTICES_JSON).ok()
}

// ── the window ──

struct Ctl {
    win: HelpWindow,
    article: RefCell<&'static str>,
    query: RefCell<String>,
    notices: RefCell<Option<Rc<Notices>>>,
    opened: RefCell<std::collections::BTreeSet<usize>>,
}

thread_local! {
    static OPEN: RefCell<Option<Rc<Ctl>>> = const { RefCell::new(None) };
}

fn nav(c: &Ctl, t: &I18n) -> Vec<HelpNav> {
    let article = *c.article.borrow();
    let query = c.query.borrow();
    let entry = |id: &'static str| HelpNav { kind: 0, id: id.into(), label: t.s(&title_key(id)).into(), active: id == article };
    let mut out = Vec::new();
    if query.trim().is_empty() {
        for (_, label, articles) in SECTIONS {
            // .page-group-title is text-transform: uppercase
            out.push(HelpNav { kind: 1, id: "".into(), label: t.s(label).to_uppercase().into(), active: false });
            out.extend(articles.iter().map(|a| entry(a)));
        }
    } else {
        let found = search(&query, t);
        let head = if found.is_empty() { t.s("help.noResults") } else { t.t("help.resultsCount", &[("count", found.len().into())]) };
        out.push(HelpNav { kind: 1, id: "".into(), label: head.to_uppercase().into(), active: false });
        out.extend(found.into_iter().map(entry));
    }
    out
}

fn notice_rows(c: &Ctl) -> Vec<HelpNotice> {
    let Some(n) = c.notices.borrow().clone() else { return Vec::new() };
    let opened = c.opened.borrow();
    n.components
        .iter()
        .enumerate()
        .map(|(i, x)| {
            let open = opened.contains(&i);
            HelpNotice {
                name: x.name.clone().into(),
                version: x.version.clone().into(),
                license: x.license.clone().into(),
                open,
                url: if open { x.url.clone().into() } else { "".into() },
                authors: if open { x.authors.join(", ").into() } else { "".into() },
                texts: ModelRc::new(VecModel::from(if open { x.texts.iter().filter_map(|k| n.texts.get(*k)).map(|s| s.as_str().into()).collect::<Vec<slint::SharedString>>() } else { Vec::new() })),
            }
        })
        .collect()
}

fn render(c: &Ctl) {
    let t = app::lang();
    let article = *c.article.borrow();
    let w = &c.win;
    // round 98 (M7): the list's rows are changed in place when it is the same list (another article chosen).
    // Made again, the row that had the keyboard was gone: Enter on an article left nothing with the keyboard,
    // so Escape did not close the window and the arrows did not scroll until Tab was pressed.
    let items = nav(c, &t);
    let list = w.get_nav();
    if list.row_count() == items.len() && !items.is_empty() {
        for (i, r) in items.into_iter().enumerate() {
            list.set_row_data(i, r);
        }
    } else {
        w.set_nav(ModelRc::new(VecModel::from(items)));
    }
    w.set_title_text(t.s(&title_key(article)).into());
    // an RTL list's marker is laid out right to left, as Chromium's ::marker is (".1"): it has no strong
    // character of its own, so a right-to-left mark leads it
    let mark = if t.rtl() { "\u{200F}" } else { "" };
    let rows: Vec<HelpBlock> = rows(&blocks(&t.s(&body_key(article))))
        .into_iter()
        .map(|(kind, text, marker, above)| HelpBlock { kind, text: text.into(), marker: if marker.is_empty() { marker.into() } else { format!("{mark}{marker}").into() }, above })
        .collect();
    w.set_blocks(ModelRc::new(VecModel::from(rows)));
    let legal = article == "legal";
    if legal && c.notices.borrow().is_none() {
        *c.notices.borrow_mut() = notices().map(Rc::new);
    }
    w.set_legal(legal);
    w.set_notices_failed(legal && c.notices.borrow().is_none());
    let count = c.notices.borrow().as_ref().map(|n| n.components.len()).unwrap_or(0);
    w.set_notices_title(t.t("help.legal.components", &[("count", count.into())]).into());
    w.set_notices(ModelRc::new(VecModel::from(if legal { notice_rows(c) } else { Vec::new() })));
    w.set_action(action(article).map(|(_, name)| t.t("help.open", &[("name", t.s(name).into())])).unwrap_or_default().into());
    w.set_support(SECTIONS.iter().any(|s| s.0 == "trouble" && s.2.contains(&article)));
}

/// Open the Guide, at `article` when one is named (`help:<id>`), else where
/// it was (the Getting started article the first time). Asked again with an
/// article while it is open: that article, the search cleared.
pub fn open(article: Option<&str>) {
    let article = article.and_then(|a| all().find(|x| *x == a));
    if let Some(c) = OPEN.with(|o| o.borrow().clone()) {
        if let Some(a) = article {
            c.query.borrow_mut().clear();
            c.win.set_search("".into());
            go(&c, a);
        }
        let _ = c.win.show();
        crate::windows::bring_forward(c.win.window());
        return;
    }
    let win = HelpWindow::new().expect("the Help window");
    crate::globals!(win);
    let c = Rc::new(Ctl {
        win,
        article: RefCell::new(article.unwrap_or("gettingStarted")),
        query: RefCell::new(String::new()),
        notices: RefCell::new(None),
        opened: RefCell::default(),
    });
    let w = &c.win;
    let me = Rc::downgrade(&c);
    w.on_page({
        let me = me.clone();
        move |id| {
            if let (Some(c), Some(a)) = (me.upgrade(), all().find(|x| *x == id.as_str())) {
                go(&c, a);
            }
        }
    });
    w.on_searched({
        let me = me.clone();
        move |q| {
            if let Some(c) = me.upgrade() {
                *c.query.borrow_mut() = q.to_string();
                render(&c);
            }
        }
    });
    w.on_toggle_notice({
        let me = me.clone();
        move |i| {
            let Some(c) = me.upgrade() else { return };
            {
                let mut o = c.opened.borrow_mut();
                if !o.remove(&(i as usize)) {
                    o.insert(i as usize);
                }
            }
            // only that row changes: the list keeps its place
            let rows = notice_rows(&c);
            let model = c.win.get_notices();
            if let Some(r) = rows.into_iter().nth(i as usize) {
                model.set_row_data(i as usize, r);
            }
        }
    });
    w.on_act(|| {
        let Some(c) = OPEN.with(|o| o.borrow().clone()) else { return };
        let article = *c.article.borrow();
        match action(article) {
            Some((Go::Tool(id), _)) => crate::windows::open_tool(id, None),
            Some((Go::Options(page), _)) => crate::options::open(Some(page)),
            None => {}
        }
    });
    w.on_copy_support(crate::support::copy);
    w.on_close_request(close);
    w.window().on_close_requested(|| {
        close();
        slint::CloseRequestResponse::HideWindow
    });
    w.on_minimize({
        let ww = w.as_weak();
        move || {
            if let Some(w) = ww.upgrade() {
                w.window().set_minimized(true);
            }
        }
    });
    w.on_toggle_maximize({
        let ww = w.as_weak();
        move || {
            if let Some(w) = ww.upgrade() {
                let m = w.window().is_maximized();
                w.window().set_maximized(!m);
            }
        }
    });
    render(&c);
    if let Some(m) = crate::windows::main() {
        crate::windows::center_on(w.window(), m.win.window(), (834.0, 614.0));
    }
    let _ = w.show();
    let ww = w.as_weak();
    crate::frame::attach(w, FrameSpec { caption: 34.0, buttons: 3, max_index: Some(1), resizable: true, start_hole: 0.0 }, app::dark(), move |s| {
        if let Some(w) = ww.upgrade() {
            w.set_inactive(!s.active);
            w.set_is_max(s.maximized);
            w.set_max_hot(s.max_hot);
            w.set_max_down(s.max_down);
        }
    });
    w.invoke_focus_search();
    OPEN.with(|o| *o.borrow_mut() = Some(c));
}

/// Another article: shown from its top.
fn go(c: &Ctl, a: &'static str) {
    *c.article.borrow_mut() = a;
    render(c);
    c.win.set_scroll(0.0);
}

fn close() {
    if let Some(c) = OPEN.with(|o| o.borrow_mut().take()) {
        let _ = c.win.hide();
    }
}

/// The language or the theme changed: the open Guide follows.
pub fn refresh_look() {
    if let Some(c) = OPEN.with(|o| o.borrow().clone()) {
        crate::globals!(c.win);
        render(&c);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_reads_as_paragraphs_headings_and_lists() {
        let b = blocks("One line\nand its next.\n\n§ Heading\n- a\n- b\n1. first\n2) second\nAfter\r\n\n• dot");
        assert_eq!(
            b,
            [
                Block::P("One line and its next.".into()),
                Block::H("Heading".into()),
                Block::Ul(vec!["a".into(), "b".into()]),
                Block::Ol(vec!["first".into(), "second".into()]),
                Block::P("After".into()),
                Block::Ul(vec!["dot".into()]),
            ]
        );
        // "-x" or "1.5 GB" is not a list item: the marker needs a space after it
        assert_eq!(blocks("-x\n1.5 GB"), [Block::P("-x 1.5 GB".into())]);
    }

    #[test]
    fn rows_carry_the_css_spacing() {
        let r = rows(&blocks("p\n\n§ H\n1. a\n2. b\n\n- c"));
        let above: Vec<f32> = r.iter().map(|x| x.3).collect();
        assert_eq!(above, [16.0, 20.0, 20.0, 3.0, 12.0]);
        assert_eq!((r[2].2.as_str(), r[3].2.as_str(), r[4].2.as_str()), ("1.", "2.", "\u{2022}"));
        assert_eq!(rows(&blocks("§ First"))[0].3, 24.0);
    }

    #[test]
    fn every_article_exists_in_every_shipped_language_and_parses() {
        for loc in ["en", "ar", "fa", "de"] {
            let t = I18n::new(loc);
            for id in all() {
                assert!(t.has(&title_key(id)) && t.has(&body_key(id)), "{loc} {id}");
                assert!(!blocks(&t.s(&body_key(id))).is_empty(), "{loc} {id}");
            }
            for k in ["help.search", "help.resultsCount", "help.noResults", "help.open", "help.support.title", "help.support.body", "help.support.copy", "help.legal.noText", "help.legal.unavailable", "window.help"] {
                assert!(t.has(k), "{loc} {k}");
            }
        }
        assert_eq!(all().count(), 21);
        assert!(is_article("legal") && is_article("tScan") && !is_article("nope"));
    }

    #[test]
    fn search_folds_case_and_marks_and_ranks_title_matches_first() {
        assert_eq!(fold("Éàü ÅB"), "eau ab");
        assert_eq!(fold("ﬁle"), "file");
        let t = I18n::new("en");
        assert_eq!(search("  ", &t).len(), 21);
        let proxy = search("proxy", &t);
        assert!(proxy.len() >= 2 && proxy.iter().take(2).all(|a| ["proxy", "tProxy"].contains(a)), "{proxy:?}");
        assert!(search("PROXY sign", &t).contains(&"tProxy"));
        assert!(search("zzzz-not-a-word", &t).is_empty());
    }

    #[test]
    fn an_article_button_never_offers_a_window_v1_does_not_have() {
        for id in all() {
            match action(id) {
                Some((Go::Tool(w), _)) => assert_eq!(crate::routes::route(w, &[]), crate::routes::Route::Window, "{id}"),
                Some((Go::Options(p), _)) => assert!(crate::options::PAGES.iter().any(|x| x.0 == p), "{id} {p}"),
                None => {}
            }
        }
        for id in ["queues", "tStart", "boost", "tSpeed", "insights", "security", "tScan"] {
            assert_eq!(action(id), None, "{id} would open a hidden window");
        }
        assert_eq!(action("tProxy"), Some((Go::Options("proxy"), "options.page.proxy")));
    }

    #[test]
    fn the_bundled_notices_read() {
        let n = notices().expect("the notices parse");
        assert!(n.components.len() > 100);
        assert!(n.components.iter().all(|c| c.texts.iter().all(|k| *k < n.texts.len())));
        // the native exe's own list: VoltGet itself first, Slint under the GPL, the fonts and icons it embeds; no WebView2 stack
        let has = |name: &str| n.components.iter().find(|c| c.name == name);
        assert!(n.components[0].name == "VoltGet" && n.components[0].license == "AGPL-3.0-only");
        assert!(n.texts[n.components[0].texts[0]].contains("GNU AFFERO GENERAL PUBLIC LICENSE"));
        let slint = has("slint").expect("Slint is listed");
        assert!(slint.license.starts_with("GPL-3.0-only"), "{}", slint.license);
        assert!(n.texts[slint.texts[0]].contains("GNU GENERAL PUBLIC LICENSE"));
        // the app's vendored, patched core (the setup links the published one beside it)
        assert!(n.components.iter().any(|c| c.name == "i-slint-core" && c.version.ends_with("+voltget-patch")));
        for name in ["Inter Variable", "Inter Options", "Inter Article", "Lucide icons", "libtorrent (Rasterbar)"] {
            assert!(has(name).is_some_and(|c| !c.texts.is_empty()), "{name} with its licence text");
        }
        // OpenSSL is in the Windows program; on Linux it is the system's own, not shipped
        if cfg!(windows) {
            assert!(has("OpenSSL").is_some_and(|c| !c.texts.is_empty()), "OpenSSL with its licence text");
        } else {
            assert!(has("OpenSSL").is_none(), "listed though it is not shipped");
        }
        // every component carries its licence text: from its own archive, or recorded from upstream (legal/upstream)
        let bare: Vec<_> = n.components.iter().filter(|c| c.texts.is_empty()).map(|c| format!("{} {}", c.name, c.version)).collect();
        assert!(bare.is_empty(), "listed without a licence text: {bare:?}");
        for name in ["tauri", "wry", "webview2-com", "react", "lucide-react", "skia-safe"] {
            assert!(has(name).is_none(), "{name} is not in the native exe");
        }
    }

    /// Round 94: the Slint badge sits with the notices, painted in the app's
    /// theme (the std palette follows it, not the system's scheme).
    #[test]
    fn the_slint_badge_is_with_the_notices_in_the_apps_theme() {
        let ui = include_str!("../ui/help.slint").replace("\r\n", "\n");
        assert!(ui.contains("AboutSlint { }"));
        assert!(ui.contains("property <bool> dark-theme: Theme.dark;"));
        assert!(ui.contains("init => { Palette.color-scheme = self.dark-theme ? ColorScheme.dark : ColorScheme.light; }"));
        assert!(!include_str!("../ui/about.slint").contains("AboutSlint {"));
    }

    /// Round 98 (M7): choosing an article does not make the list again.
    #[test]
    fn the_help_list_keeps_its_rows() {
        let src = include_str!("help.rs").replace("\r\n", "\n");
        let f = &src[src.find("
fn render(c: &Ctl) {").expect("render")..];
        let f = &f[..f.find("\n}\n").unwrap()];
        assert!(f.contains("list.set_row_data(i, r);"), "the rows are changed in place");
        assert_eq!(f.matches("w.set_nav(").count(), 1, "a new list only when it is another list (a search)");
    }
}
