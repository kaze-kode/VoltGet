// SPDX-License-Identifier: AGPL-3.0-only
//! E9: Add Torrent (windows/TorrentWindow.tsx, the shell's torrent.rs,
//! model/fileTree.ts): what is in a torrent, and which of it to take.
//!
//! A `.torrent` file is read and checked here, as the WebView2 shell does: from
//! one open handle, a regular file, never more than 32 MB however it changes
//! while it is read; the Core's own parser describes it, and the bytes that
//! were checked are the bytes the download is created from. A magnet link has
//! nothing to read: the download is created at once and its files appear in
//! Properties when the swarm sends them, which the window says.
//!
//! Torrents handed over while one is on screen (a `.torrent` opened from
//! Explorer, a magnet clicked, a file dropped, Add Torrent again) wait behind
//! it in order; none replaces the one the user is looking at.

use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use voltget_app_api::{CreateDownloadRequest, QueueId, TorrentRequest};

use crate::app;
use crate::error::UiError;
use crate::frame::FrameSpec;
use crate::TorrentWindow;

/// A torrent file larger than this is not one: the largest real ones are a
/// few megabytes of piece hashes.
pub const MAX_TORRENT: u64 = 32 * 1024 * 1024;

/// `isMagnet`: `^\s*magnet:\?`, any case.
pub fn is_magnet(text: &str) -> bool {
    text.trim_start().get(..8).is_some_and(|p| p.eq_ignore_ascii_case("magnet:?"))
}

fn refuse(kind: &'static str, message: &str) -> UiError {
    UiError { kind, message: message.into() }
}

/// A `.torrent` file's bytes: from one open handle, which must be a regular
/// file, and never more than `MAX_TORRENT` of them.
pub fn load(path: &Path) -> Result<Vec<u8>, UiError> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| refuse("io", &e.to_string()))?;
    let meta = file.metadata().map_err(|e| refuse("io", &e.to_string()))?;
    if !meta.is_file() {
        return Err(refuse("invalid_request", "that is not a torrent file"));
    }
    if meta.len() > MAX_TORRENT {
        return Err(refuse("too_large", "that file is too large to be a torrent"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_TORRENT + 1).read_to_end(&mut bytes).map_err(|e| refuse("io", &e.to_string()))?;
    if bytes.len() as u64 > MAX_TORRENT {
        return Err(refuse("too_large", "that file is too large to be a torrent"));
    }
    Ok(bytes)
}

/// What a read torrent shows: its name, size and files, and the magnet link
/// the download's source will be.
#[derive(Clone, Debug, PartialEq)]
pub struct FileView {
    pub path: String,
    pub magnet: String,
    pub name: String,
    pub total: u64,
    /// index, path inside the torrent (`/` between parts), length
    pub files: Vec<(usize, String, u64)>,
}

pub fn describe(path: &Path, bytes: &[u8]) -> Result<FileView, UiError> {
    let info = voltget_app_api::TorrentMetadata::from_bytes(bytes).map_err(|e| refuse("invalid_request", &e.to_string()))?;
    Ok(FileView {
        path: path.to_string_lossy().into_owned(),
        magnet: info.magnet().to_uri(),
        name: info.name.clone(),
        total: info.total_bytes,
        files: info.files.iter().enumerate().map(|(i, f)| (i, f.display_path(), f.length)).collect(),
    })
}

pub fn read(path: &Path) -> Result<FileView, UiError> {
    describe(path, &load(path)?)
}

// ── the file tree (model/fileTree.ts) ──

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub name: String,
    /// Set for a file; folders have children instead.
    pub index: Option<usize>,
    pub length: u64,
    pub children: Vec<Node>,
}

/// `treeOf`: the tree a torrent's flat file list describes.
pub fn tree_of(files: &[(usize, String, u64)]) -> Vec<Node> {
    let mut root = Node { name: String::new(), index: None, length: 0, children: Vec::new() };
    for (index, path, length) in files {
        let parts: Vec<&str> = path.split('/').collect();
        let mut at = &mut root;
        for (i, part) in parts.iter().enumerate() {
            at.length += length;
            if i == parts.len() - 1 {
                at.children.push(Node { name: part.to_string(), index: Some(*index), length: *length, children: Vec::new() });
                break;
            }
            let pos = match at.children.iter().position(|c| c.name == *part && c.index.is_none()) {
                Some(p) => p,
                None => {
                    at.children.push(Node { name: part.to_string(), index: None, length: 0, children: Vec::new() });
                    at.children.len() - 1
                }
            };
            at = &mut at.children[pos];
        }
    }
    root.children
}

/// `indicesIn`: every file index under a node, so a folder ticks as one.
pub fn indices_in(n: &Node) -> Vec<usize> {
    match n.index {
        Some(i) => vec![i],
        None => n.children.iter().flat_map(indices_in).collect(),
    }
}

/// A row as shown: the node, its path id (folders are open unless closed), its depth.
#[derive(Clone, Debug)]
pub struct Flat {
    pub node: Node,
    pub id: String,
    pub depth: usize,
}

/// The rows as they are shown: a closed folder hides what is in it.
pub fn flat(tree: &[Node], closed: &BTreeSet<String>) -> Vec<Flat> {
    fn add(out: &mut Vec<Flat>, n: &Node, path: &str, depth: usize, closed: &BTreeSet<String>) {
        let id = format!("{path}/{}", n.name);
        out.push(Flat { node: n.clone(), id: id.clone(), depth });
        if n.index.is_none() && !closed.contains(&id) {
            for c in &n.children {
                add(out, c, &id, depth + 1, closed);
            }
        }
    }
    let mut out = Vec::new();
    for n in tree {
        add(&mut out, n, "", 0, closed);
    }
    out
}

/// A row's box: 1 every file under it chosen, 2 some, 0 none.
pub fn mark(n: &Node, chosen: &BTreeSet<usize>) -> i32 {
    let ids = indices_in(n);
    if ids.iter().all(|i| chosen.contains(i)) {
        1
    } else if ids.iter().any(|i| chosen.contains(i)) {
        2
    } else {
        0
    }
}

/// A row's box clicked: all of it chosen becomes none of it, else all of it.
pub fn toggled(n: &Node, chosen: &BTreeSet<usize>) -> BTreeSet<usize> {
    let ids = indices_in(n);
    let all = ids.iter().all(|i| chosen.contains(i));
    let mut next = chosen.clone();
    for i in ids {
        if all {
            next.remove(&i);
        } else {
            next.insert(i);
        }
    }
    next
}

/// The files to ask for: `None` when every one is chosen (the Core's "all").
pub fn files_to_ask(total: usize, chosen: &BTreeSet<usize>) -> Option<Vec<usize>> {
    if chosen.len() == total {
        None
    } else {
        Some(chosen.iter().copied().collect())
    }
}

// ── the window ──

/// What the window shows: a file to read, or a link.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    File(String),
    Magnet(String),
}

#[derive(Default)]
struct St {
    source: Option<Source>,
    file: Option<FileView>,
    tree: Vec<Node>,
    chosen: BTreeSet<usize>,
    closed: BTreeSet<String>,
    rows: Vec<Flat>,
    busy: bool,
    /// Torrents handed over while one was on screen, in order.
    given: VecDeque<Source>,
    queue_ids: Vec<QueueId>,
    category_ids: Vec<Option<String>>,
}

struct Ctl {
    win: TorrentWindow,
    st: RefCell<St>,
}

thread_local! {
    static OPEN: RefCell<Option<Rc<Ctl>>> = const { RefCell::new(None) };
}

/// Opens Add Torrent: with nothing (to pick a file or paste a link), or with a
/// torrent, which waits its turn if another is on screen.
pub fn open(source: Option<Source>) {
    if let Some(c) = OPEN.with(|o| o.borrow().clone()) {
        if let Some(s) = source {
            let showing = c.st.borrow().source.is_some();
            if showing {
                c.st.borrow_mut().given.push_back(s);
                c.render();
            } else {
                c.take(s);
            }
        }
        let _ = c.win.show();
        crate::windows::bring_forward(c.win.window());
        return;
    }
    let win = TorrentWindow::new().expect("the Add Torrent window");
    crate::globals!(win);
    let c = Rc::new(Ctl { win, st: RefCell::new(St::default()) });
    c.wire();
    c.fill_choices();
    if let Some(m) = crate::windows::main() {
        crate::windows::center_on(c.win.window(), m.win.window(), (680.0, 558.0));
    }
    let _ = c.win.show();
    let ww = c.win.as_weak();
    crate::frame::attach(&c.win, FrameSpec { caption: 34.0, buttons: 3, max_index: Some(1), resizable: true, start_hole: 0.0 }, app::dark(), move |s| {
        if let Some(w) = ww.upgrade() {
            w.set_inactive(!s.active);
            w.set_is_max(s.maximized);
            w.set_max_hot(s.max_hot);
            w.set_max_down(s.max_down);
        }
    });
    OPEN.with(|o| *o.borrow_mut() = Some(c.clone()));
    match source {
        Some(s) => c.take(s),
        None => c.render(),
    }
    // round 98 (A5): the keyboard is in the window from the start (nothing had it: Escape and Enter did
    // nothing, and Tab started from nowhere)
    c.win.invoke_focus_window();
}

/// The language or the theme changed.
pub fn refresh_look() {
    if let Some(c) = OPEN.with(|o| o.borrow().clone()) {
        crate::globals!(c.win);
        c.fill_choices();
        c.render();
    }
}

impl Ctl {
    fn wire(self: &Rc<Self>) {
        let w = &self.win;
        let me = Rc::downgrade(self);
        let on = move |f: fn(&Rc<Ctl>)| {
            let me = me.clone();
            move || {
                if let Some(c) = me.upgrade() {
                    f(&c);
                }
            }
        };
        w.on_pick(on(|c| c.pick()));
        w.on_browse(on(|c| c.browse()));
        w.on_close_request(on(|c| c.finish()));
        w.on_select_all(on(|c| {
            let all = c.st.borrow().file.as_ref().map(|f| f.files.iter().map(|x| x.0).collect()).unwrap_or_default();
            c.st.borrow_mut().chosen = all;
            c.render();
        }));
        w.on_select_none(on(|c| {
            c.st.borrow_mut().chosen.clear();
            c.render();
        }));
        w.on_invert(on(|c| {
            {
                let mut st = c.st.borrow_mut();
                let all: BTreeSet<usize> = st.file.as_ref().map(|f| f.files.iter().map(|x| x.0).collect()).unwrap_or_default();
                st.chosen = all.difference(&st.chosen).copied().collect();
            }
            c.render();
        }));
        let me = Rc::downgrade(self);
        w.on_toggle({
            let me = me.clone();
            move |i| {
                let Some(c) = me.upgrade() else { return };
                {
                    let mut st = c.st.borrow_mut();
                    if let Some(r) = st.rows.get(i as usize).cloned() {
                        st.chosen = toggled(&r.node, &st.chosen);
                    }
                }
                c.render();
            }
        });
        w.on_twisty({
            let me = me.clone();
            move |i| {
                let Some(c) = me.upgrade() else { return };
                {
                    let mut st = c.st.borrow_mut();
                    if let Some(r) = st.rows.get(i as usize).cloned() {
                        if !st.closed.remove(&r.id) {
                            st.closed.insert(r.id);
                        }
                    }
                }
                c.render();
            }
        });
        w.on_use_magnet({
            let me = me.clone();
            move |text| {
                let Some(c) = me.upgrade() else { return };
                if is_magnet(&text) {
                    c.win.set_pasted("".into());
                    c.win.set_pasted_ok(false);
                    c.take(Source::Magnet(text.trim().to_string()));
                }
            }
        });
        w.on_pasted_edited({
            let me = me.clone();
            move |text| {
                if let Some(c) = me.upgrade() {
                    c.win.set_pasted_ok(is_magnet(&text));
                }
            }
        });
        w.on_submit({
            let me = me.clone();
            move |start| {
                if let Some(c) = me.upgrade() {
                    c.submit(start);
                }
            }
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
        w.window().on_close_requested({
            let me = me.clone();
            move || {
                // round 98 (A12): Alt+F4 is the title bar's X and Cancel: the next waiting torrent is shown
                // (it closed the window and dropped every torrent that waited)
                if let Some(c) = me.upgrade() {
                    c.finish();
                    if OPEN.with(|o| o.borrow().is_some()) {
                        return slint::CloseRequestResponse::KeepWindowShown;
                    }
                }
                slint::CloseRequestResponse::HideWindow
            }
        });
    }

    fn fill_choices(&self) {
        let t = app::lang();
        let (cats, queues, dir) = crate::windows::main().and_then(|m| m.snapshot_view()).unwrap_or_default();
        let mut cat_names: Vec<SharedString> = vec![t.s("add.categoryAuto").into()];
        let mut cat_ids = vec![None];
        for (id, name) in cats {
            cat_names.push(name.into());
            cat_ids.push(Some(id));
        }
        // the queues as they are, the main one first (`queue` starts at 1)
        let q_names: Vec<SharedString> = queues.iter().map(|q| q.1.as_str().into()).collect();
        let q_ids: Vec<QueueId> = queues.into_iter().map(|q| q.0).collect();
        let main_at = q_ids.iter().position(|q| *q == QueueId::MAIN).unwrap_or(0);
        self.win.set_categories(ModelRc::new(VecModel::from(cat_names)));
        self.win.set_queues(ModelRc::new(VecModel::from(q_names)));
        if self.win.get_queue() < 0 || self.win.get_queue() as usize >= q_ids.len() {
            self.win.set_queue(main_at as i32);
        }
        self.win.set_save_to_placeholder(dir.into());
        let mut st = self.st.borrow_mut();
        st.category_ids = cat_ids;
        st.queue_ids = q_ids;
    }

    /// A torrent on screen now: a file is read, a link shown as it is.
    fn take(self: &Rc<Self>, s: Source) {
        {
            let mut st = self.st.borrow_mut();
            st.source = Some(s.clone());
            st.file = None;
            st.tree.clear();
            st.chosen.clear();
            st.closed.clear();
            st.busy = matches!(s, Source::File(_));
        }
        self.win.set_error("".into());
        self.render();
        if let Source::File(path) = s {
            let me = Rc::downgrade(self);
            app::spawn(async move { read(Path::new(&path)) }, move |r| {
                let Some(c) = me.upgrade() else { return };
                c.st.borrow_mut().busy = false;
                match r {
                    Ok(f) => c.show_file(f),
                    Err(e) => {
                        // round 98 (A15): a file that could not be read is not on screen: the next torrent
                        // opened is shown at once (it waited behind an empty prompt until Cancel)
                        c.st.borrow_mut().source = None;
                        c.fail(&e);
                    }
                }
                c.render();
            });
        }
    }

    fn show_file(&self, f: FileView) {
        let mut st = self.st.borrow_mut();
        st.tree = tree_of(&f.files);
        st.chosen = f.files.iter().map(|x| x.0).collect();
        st.source = Some(Source::File(f.path.clone()));
        st.file = Some(f);
    }

    /// `commandError`: the refusal in the user's language, the Core's words kept as the detail.
    fn fail(&self, e: &UiError) {
        tracing::warn!(kind = e.kind, error = %e.message, "torrent refused");
        let t = app::lang();
        self.win.set_error(t.s(crate::tools::command_error_key(e.kind)).into());
        self.win.set_error_detail(e.message.clone().into());
    }

    /// Choose a .torrent File…: the system picker, filtered to torrents.
    fn pick(self: &Rc<Self>) {
        let me = Rc::downgrade(self);
        crate::aside::pick(self.win.window(), rfd::FileDialog::new().add_filter("Torrent", &["torrent"]).add_filter("*", &["*"]), crate::aside::Ask::File, move |p| {
            if let Some(c) = me.upgrade() {
                c.take(Source::File(p.to_string_lossy().into_owned()));
            }
        });
    }

    fn browse(&self) {
        let start = {
            let typed = self.win.get_save_to().to_string();
            if typed.trim().is_empty() { self.win.get_save_to_placeholder().to_string() } else { typed }
        };
        let mut d = rfd::FileDialog::new();
        if !start.is_empty() {
            d = d.set_directory(start);
        }
        let on = self.win.as_weak();
        crate::aside::pick(self.win.window(), d, crate::aside::Ask::Folder, move |p| {
            if let Some(w) = on.upgrade() {
                w.set_save_to(p.to_string_lossy().into_owned().into());
            }
        });
    }

    fn render(&self) {
        let t = app::lang();
        let mut st = self.st.borrow_mut();
        let rows = flat(&st.tree, &st.closed);
        let view: Vec<crate::TorRow> = rows
            .iter()
            .map(|r| crate::TorRow {
                name: r.node.name.clone().into(),
                size: t.bytes(r.node.length).into(),
                depth: r.depth as i32,
                folder: r.node.index.is_none(),
                open: r.node.index.is_none() && !st.closed.contains(&r.id),
                mark: mark(&r.node, &st.chosen),
            })
            .collect();
        st.rows = rows;
        let mode = match (&st.source, &st.file) {
            (Some(Source::Magnet(_)), _) => 3,
            (_, Some(_)) => 2,
            (Some(Source::File(_)), None) if st.busy => 1,
            _ => 0,
        };
        let w = &self.win;
        w.set_mode(mode);
        w.set_rows(ModelRc::new(VecModel::from(view)));
        if let Some(f) = &st.file {
            let chosen: u64 = f.files.iter().filter(|x| st.chosen.contains(&x.0)).map(|x| x.2).sum();
            w.set_name(f.name.clone().into());
            w.set_chosen_text(t.t("torrent.chosen", &[("chosen", t.bytes(chosen).into()), ("total", t.bytes(f.total).into())]).into());
        }
        w.set_magnet(match &st.source {
            Some(Source::Magnet(m)) => m.as_str().into(),
            _ => "".into(),
        });
        let ready = (st.file.is_some() && !st.chosen.is_empty()) || matches!(st.source, Some(Source::Magnet(_)));
        w.set_ready(ready);
        w.set_busy(st.busy);
        w.set_waiting(if st.given.is_empty() { "".into() } else { t.t("torrent.waiting", &[("count", st.given.len().into())]).into() });
    }

    fn submit(self: &Rc<Self>, start: bool) {
        let (source, files, total) = {
            let st = self.st.borrow();
            if st.busy {
                return;
            }
            let Some(source) = st.source.clone() else { return };
            let total = st.file.as_ref().map(|f| f.files.len()).unwrap_or(0);
            if matches!(source, Source::File(_)) && st.chosen.is_empty() {
                return;
            }
            (source, files_to_ask(total, &st.chosen), total)
        };
        let _ = total;
        let (dir, queue, category) = {
            let st = self.st.borrow();
            let q = st.queue_ids.get(self.win.get_queue().max(0) as usize).cloned();
            let c = st.category_ids.get(self.win.get_category().max(0) as usize).cloned().flatten();
            (self.win.get_save_to().trim().to_string(), q, c)
        };
        self.st.borrow_mut().busy = true;
        self.win.set_error("".into());
        self.render();
        let me = Rc::downgrade(self);
        app::spawn(
            async move {
                let (url, torrent_file, files) = match source {
                    Source::File(path) => {
                        // the bytes that were checked are the bytes that are used
                        let bytes = load(Path::new(&path))?;
                        let view = describe(Path::new(&path), &bytes)?;
                        (view.magnet, Some(bytes), files)
                    }
                    Source::Magnet(m) => (m, None, None),
                };
                let mut req = CreateDownloadRequest::new(url, dir);
                req.torrent = Some(TorrentRequest { torrent_file, files });
                req.queue = queue;
                req.category = category;
                req.start_immediately = start;
                app::core().create_download(req).await.map_err(UiError::from)
            },
            move |r| {
                let Some(c) = me.upgrade() else { return };
                match r {
                    Ok(id) => {
                        if start {
                            let centre = crate::windows::centre_of(c.win.window());
                            crate::progress::open_added(id.0, centre);
                        }
                        c.st.borrow_mut().busy = false;
                        c.finish();
                    }
                    Err(e) => {
                        c.st.borrow_mut().busy = false;
                        c.fail(&e);
                        c.render();
                    }
                }
            },
        );
    }

    /// Done with this one (added or cancelled): the next waiting torrent, or the window closes.
    fn finish(self: &Rc<Self>) {
        if self.st.borrow().busy {
            return;
        }
        let next = self.st.borrow_mut().given.pop_front();
        match next {
            Some(s) => self.take(s),
            None => self.close(),
        }
    }

    fn close(&self) {
        let _ = self.win.hide();
        OPEN.with(|o| o.borrow_mut().take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> Vec<(usize, String, u64)> {
        vec![
            (0, "Season 1/Episode 01.mkv".into(), 700),
            (1, "Season 1/Episode 02.mkv".into(), 600),
            (2, "Season 1/Subs/Episode 01.en.srt".into(), 5),
            (3, "Extras/Making of.mp4".into(), 200),
            (4, "README.txt".into(), 2),
        ]
    }

    #[test]
    fn a_magnet_is_a_magnet_link_and_nothing_else() {
        assert!(is_magnet("magnet:?xt=urn:btih:0123"));
        assert!(is_magnet("  MAGNET:?xt=urn:btih:0123"));
        assert!(!is_magnet("magnet:xt"));
        assert!(!is_magnet("https://x/a.torrent"));
        assert!(!is_magnet(""));
    }

    #[test]
    fn the_paths_make_a_tree_with_folder_sizes() {
        let t = tree_of(&files());
        let names: Vec<&str> = t.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["Season 1", "Extras", "README.txt"]);
        assert_eq!(t[0].length, 1305);
        assert_eq!(t[0].children.len(), 3);
        assert_eq!(t[0].children[2].name, "Subs");
        assert_eq!(indices_in(&t[0]), [0, 1, 2]);
        assert_eq!(t[2].index, Some(4));
    }

    #[test]
    fn a_closed_folder_hides_its_rows_and_depth_follows_the_tree() {
        let t = tree_of(&files());
        let all = flat(&t, &BTreeSet::new());
        let shown: Vec<(&str, usize)> = all.iter().map(|r| (r.node.name.as_str(), r.depth)).collect();
        assert_eq!(shown, [("Season 1", 0), ("Episode 01.mkv", 1), ("Episode 02.mkv", 1), ("Subs", 1), ("Episode 01.en.srt", 2), ("Extras", 0), ("Making of.mp4", 1), ("README.txt", 0)]);
        let closed: BTreeSet<String> = ["/Season 1".to_string()].into_iter().collect();
        assert_eq!(flat(&t, &closed).len(), 4);
    }

    #[test]
    fn a_folder_ticks_as_one_and_shows_mixed() {
        let t = tree_of(&files());
        let all: BTreeSet<usize> = (0..5).collect();
        assert_eq!(mark(&t[0], &all), 1);
        let some: BTreeSet<usize> = [0, 4].into_iter().collect();
        assert_eq!(mark(&t[0], &some), 2);
        assert_eq!(mark(&t[1], &some), 0);
        // mixed → all; all → none
        assert_eq!(toggled(&t[0], &some), [0, 1, 2, 4].into_iter().collect());
        assert_eq!(toggled(&t[0], &all), [3, 4].into_iter().collect());
        assert_eq!(files_to_ask(5, &all), None);
        assert_eq!(files_to_ask(5, &some), Some(vec![0, 4]));
    }

    #[test]
    fn a_torrent_file_is_read_and_checked_and_a_bad_one_refused() {
        let d = std::env::temp_dir().join(format!("voltget-slint-torrent-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let good = d.join("a.torrent");
        let mut v = b"d8:announce24:udp://tracker.example:804:infod6:lengthi4096e4:name5:a.bin12:piece lengthi16384e6:pieces20:".to_vec();
        v.extend_from_slice(&[7u8; 20]);
        v.extend_from_slice(b"ee");
        std::fs::write(&good, &v).unwrap();
        let f = read(&good).expect("a sound torrent");
        assert_eq!((f.name.as_str(), f.total, f.files.len()), ("a.bin", 4096, 1));
        assert!(f.magnet.starts_with("magnet:?xt=urn:btih:"));
        let bad = d.join("b.torrent");
        std::fs::write(&bad, b"not bencode").unwrap();
        assert_eq!(read(&bad).unwrap_err().kind, "invalid_request");
        // a folder is refused (Windows does not open a folder as a file: an io refusal, as in the WebView2 shell)
        assert!(read(&d).is_err());
        assert_eq!(read(&d.join("missing.torrent")).unwrap_err().kind, "io");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_window_texts_exist_in_every_shipped_language() {
        for loc in ["en", "ar", "fa"] {
            let t = crate::i18n::I18n::new(loc);
            for k in [
                "window.torrent", "torrent.magnetNote", "torrent.chosen", "batch.selectAll", "batch.selectNone", "torrent.invert", "torrent.files",
                "torrent.reading", "torrent.pickPrompt", "torrent.pick", "torrent.pasteMagnet", "torrent.useMagnet", "torrent.link", "add.saveTo",
                "add.category", "add.queue", "add.categoryAuto", "add.later", "add.now", "torrent.waiting", "torrent.expand", "torrent.collapse",
            ] {
                assert!(t.has(k), "{loc} {k}");
            }
        }
    }

    // ── round 98 ──

    /// A5, A12, A15: the window takes the keyboard when it opens and closes on Escape; the title bar's X is
    /// Cancel (the torrents still waiting are let go the same way); a file that could not be read is not
    /// kept as the one Add Torrent would add.
    #[test]
    fn the_window_has_the_keyboard_and_one_way_to_close() {
        let ui = include_str!("../ui/torrent.slint").replace("\r\n", "\n");
        assert!(ui.contains("public function focus-window() { wfs.focus(); }"));
        assert!(ui.contains("wfs := FocusScope") && ui.contains("Key.Escape"));
        assert!(ui.contains("bodybox := Rectangle") && ui.contains("clip: true"));
        let src = include_str!("torrent.rs").replace("\r\n", "\n");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert!(code.contains("invoke_focus_window()"), "the window is given the keyboard when it opens");
        let close = &code[code.find("on_close_requested").expect("on_close_requested")..];
        assert!(close[..close.find("});").unwrap()].contains("finish()"), "the X ends the window as Cancel does");
    }
}
