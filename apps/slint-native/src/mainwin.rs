// SPDX-License-Identifier: AGPL-3.0-only
//! The main window's controller: the download list (MainWindow.tsx,
//! DownloadTable.tsx, Sidebar.tsx, FilterBar.tsx, Inspector.tsx,
//! StatusBar.tsx, MenuBar.tsx, Toolbar.tsx) over the Core's snapshot and
//! events. The list is patched in place from progress events; it is rebuilt
//! only when its membership or order changes.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use voltget_app_api::{CoreEvent, CoreSnapshot, DownloadId, DownloadState, DownloadSummary};

use crate::app::{self, UiEvent};
use crate::frame::{FrameSpec, FrameState};
use crate::model::{self, Bucket, Status};
use crate::{DlRow, Inspect, MainWindow, MenuEntry, NavEntry, StatusBar, TbItem};

pub const TABLE_SEGMENTS: usize = 13;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Scope {
    All,
    Bucket(&'static str),
    Category(String),
    Queue(String),
    Tag(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Added,
    Name,
    Size,
    Progress,
    Status,
    Speed,
    Eta,
    Source,
    /// Any other column, by its own sort (columns.rs `sort_value`).
    Col(&'static str),
}

struct ListState {
    snap: Option<CoreSnapshot>,
    downloads: HashMap<u64, DownloadSummary>,
    media_phase: HashMap<u64, String>,
    scope: Scope,
    search: String,
    protocol: usize,
    sort: (SortKey, bool),
    visible: Vec<u64>,
    selected: BTreeSet<u64>,
    anchor: Option<u64>,
    open_groups: BTreeSet<&'static str>,
    /// E11: the table's columns, kept in table-layout.json.
    layout: crate::columns::Layout,
    /// The columns drawn now, in drawing order (reversed right to left): a row's `cells` follow it.
    drawn: Vec<&'static str>,
    /// What each running transfer said last (connections, the links carrying it).
    live: HashMap<u64, crate::columns::Live>,
    /// E12: the toolbar's buttons in their order, kept in toolbar.json (Add is the split button).
    toolbar: Vec<&'static str>,
    /// E13: each cloud destination's connection state as the Core last knew it (`cloud_connections`).
    cloud_states: HashMap<u32, String>,
    /// Each running HTTP transfer's shown speed (`crate::speed`, RC2 issue 11): the
    /// summaries' `speed_bps` holds it, so every window shows the same figure.
    speeds: HashMap<u64, crate::speed::Smoother>,
}

/// The queues' and the categories' names, by id.
type Names = (Vec<(String, String)>, Vec<(String, String)>);

/// Stable, like `sort_by` with the comparison turned round for `desc`, with each row's key made once.
fn sort_keyed<T: Copy, K>(rows: &mut Vec<T>, desc: bool, key: impl Fn(T) -> K, cmp: impl Fn(&K, &K) -> std::cmp::Ordering) {
    let mut keyed: Vec<(K, T)> = rows.iter().map(|r| (key(*r), *r)).collect();
    keyed.sort_by(|a, b| if desc { cmp(&b.0, &a.0) } else { cmp(&a.0, &b.0) });
    rows.clear();
    rows.extend(keyed.into_iter().map(|(_, r)| r));
}

pub struct MainCtl {
    pub win: MainWindow,
    st: RefCell<ListState>,
    rows: Rc<VecModel<DlRow>>,
    frame: RefCell<FrameState>,
    confirmed: std::cell::Cell<bool>,
    /// While an HTTP transfer's speed is averaged here: the check for one that
    /// has gone quiet (`crate::speed::QUIET_TICK`, RC2 issue 11).
    quiet: slint::Timer,
    /// The snapshot is being read, and whether it is wanted again after that
    /// (`reload`).
    reading: Rc<std::cell::Cell<bool>>,
    read_again: std::cell::Cell<bool>,
}

thread_local! {
    /// The list of downloads could not be saved and the user was told: by the
    /// event, or here where that came before the window did.
    static STORE_TOLD: Cell<bool> = const { Cell::new(false) };
    /// The same of where the torrents got to (A-12).
    static TORRENTS_TOLD: Cell<bool> = const { Cell::new(false) };
}

/// Something the Core told that the user has to know, wherever they are.
#[derive(Debug, PartialEq)]
pub(crate) struct Said {
    /// Of the desktop notice: one takes the place of the last with the same.
    pub id: &'static str,
    pub text: String,
    pub detail: String,
    pub kind: crate::notice::NoticeKind,
}

/// In the main window; where that is not on screen, as a desktop notice.
fn say(s: Said) {
    if !crate::windows::main_visible() && crate::toast::available() {
        let notice = crate::notice::DesktopNotice { id: s.id.into(), title: "VoltGet".into(), body: s.text, detail: s.detail, kind: s.kind, actions: vec![], timeout_ms: None };
        app::shared().rt.spawn_blocking(move || {
            let _ = crate::toast::show(&notice);
        });
        return;
    }
    crate::windows::in_app_toast(s.text, s.detail, s.kind, None, |_| {});
}

/// Files that stayed when their download was removed with them (F01): how
/// many, whose, and why the one that says most stayed.
pub(crate) fn files_kept(k: &voltget_app_api::dto::FilesKept, t: &crate::i18n::I18n) -> Said {
    use voltget_app_api::dto::KeptReason as R;
    // Named are those worth another try, if there are any: counted alone, or
    // the reason would be said of files that stayed for another one.
    let may_pass = k.kept.iter().filter(|f| f.reason.may_pass()).count();
    let count = if may_pass > 0 && may_pass < k.kept.len() { may_pass } else { k.kept_total as usize };
    let first = k.kept.iter().find(|f| f.reason.may_pass()).or(k.kept.first());
    let why = first.map(|f| {
        t.s(match f.reason {
            R::YourOwn => "kept.yours",
            R::NotThisDownloads | R::NotRecorded => "kept.unknown",
            R::Replaced => "kept.replaced",
            R::Link => "kept.link",
            R::InUse => "kept.inUse",
            R::Failed => "kept.failed",
            R::OtherFiles => "kept.otherFiles",
        })
    });
    let why = why.unwrap_or_default();
    // A folder that stays for what else is in it is no file that was kept.
    let text = if first.is_some_and(|f| f.reason == R::OtherFiles) { why } else { format!("{}: {why}", t.t("kept.title", &[("count", count.into())])) };
    // The user's own files, or others beside the download's, staying is as it should be.
    let kind = if k.kept.iter().all(|f| matches!(f.reason, R::YourOwn | R::OtherFiles)) { crate::notice::NoticeKind::Info } else { crate::notice::NoticeKind::Warn };
    Said { id: "core-says", text, detail: first.map(|f| t.ltr(&f.path)).unwrap_or_default(), kind }
}

/// The list of downloads cannot be saved, or is saved again (F03).
pub(crate) fn store_said(why: Option<&str>, t: &crate::i18n::I18n) -> Said {
    match why {
        Some(why) => Said { id: "core-says", text: format!("{} {}", t.s("store.failing"), t.s("store.failingBody")), detail: t.ltr(why), kind: crate::notice::NoticeKind::Warn },
        None => Said { id: "core-says", text: t.s("store.savedAgain"), detail: String::new(), kind: crate::notice::NoticeKind::Success },
    }
}

/// Where the torrents got to cannot be saved, or is saved again (A-12). Its own
/// notice: a full drive fails the list too, and that must not be covered.
pub(crate) fn torrents_said(why: Option<&str>, t: &crate::i18n::I18n) -> Said {
    match why {
        Some(why) => Said { id: "core-says-torrents", text: format!("{} {}", t.s("store.torrentsFailing"), t.s("store.torrentsFailingBody")), detail: t.ltr(why), kind: crate::notice::NoticeKind::Warn },
        None => Said { id: "core-says-torrents", text: t.s("store.torrentsSavedAgain"), detail: String::new(), kind: crate::notice::NoticeKind::Success },
    }
}

/// A torrent that finished, and part of it could not be confirmed (F06): the
/// Core's own words. Of its completion, not of the events after it: those say
/// that it seeds, or was moved (A-12).
pub(crate) fn unconfirmed_said(x: &voltget_app_api::DownloadDetails, t: &crate::i18n::I18n) -> Option<Said> {
    let why = x.torrent.as_ref().filter(|_| x.summary.state == DownloadState::Completed)?.unconfirmed.clone()?;
    Some(Said { id: "core-says", text: t.t("torrent.unconfirmed", &[("name", x.summary.file_name.as_str().into())]), detail: why, kind: crate::notice::NoticeKind::Warn })
}

/// Cleared when the reading ends, with an answer or without one.
struct Reading(Rc<std::cell::Cell<bool>>);

impl Drop for Reading {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

const PROTOCOLS: [&str; 4] = ["all", "web", "media", "torrent"];

/// The toolbar's buttons after Add: (command, label, tip, icon, separator
/// before). Scheduler, Queues, Insights and Network are not in v1.0.0
/// (routes.rs HIDDEN), so Browser opens the tools group on its own.
const MENU_TITLES: [&str; 6] = ["menu.file", "menu.edit", "menu.downloads", "menu.view", "menu.tools", "menu.help"];

fn ss(s: impl Into<SharedString>) -> SharedString {
    s.into()
}

impl MainCtl {
    pub fn new() -> Rc<Self> {
        let win = MainWindow::new().expect("the main window");
        crate::globals!(win);
        let rows = Rc::new(VecModel::<DlRow>::default());
        win.set_rows(ModelRc::from(rows.clone()));
        let ctl = Rc::new(MainCtl {
            win,
            st: RefCell::new(ListState {
                snap: None,
                downloads: HashMap::new(),
                media_phase: HashMap::new(),
                scope: Scope::All,
                search: String::new(),
                protocol: 0,
                sort: (SortKey::Added, true),
                visible: Vec::new(),
                selected: BTreeSet::new(),
                anchor: None,
                open_groups: BTreeSet::new(),
                layout: crate::columns::load(&app::shared().data_dir),
                drawn: Vec::new(),
                live: HashMap::new(),
                toolbar: crate::toolbar::load(&app::shared().data_dir),
                cloud_states: HashMap::new(),
                speeds: HashMap::new(),
            }),
            rows,
            frame: RefCell::new(FrameState { active: true, ..Default::default() }),
            confirmed: std::cell::Cell::new(false),
            quiet: slint::Timer::default(),
            reading: Rc::default(),
            read_again: std::cell::Cell::new(false),
        });
        ctl.wire();
        ctl.refresh_static();
        ctl.reload();
        ctl
    }

    fn wire(self: &Rc<Self>) {
        let w = &self.win;
        let me = Rc::downgrade(self);
        w.on_minimize({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    m.win.window().set_minimized(true);
                }
            }
        });
        w.on_toggle_maximize({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    let max = m.win.window().is_maximized();
                    m.win.window().set_maximized(!max);
                }
            }
        });
        w.on_close_request(|| crate::windows::main_close_requested());
        w.on_menu_opening({
            let me = me.clone();
            move |i| {
                if let Some(m) = me.upgrade() {
                    let entries = m.menu(i);
                    m.win.set_menu_entries(ModelRc::new(VecModel::from(entries)));
                }
            }
        });
        w.on_submenu_opening({
            let me = me.clone();
            move |id| {
                if let Some(m) = me.upgrade() {
                    let e = m.submenu(&id);
                    fill(&m.win.get_sub_entries(), e, |v| m.win.set_sub_entries(v));
                }
            }
        });
        w.on_command({
            let me = me.clone();
            move |id| {
                if let Some(m) = me.upgrade() {
                    m.command(&id);
                }
            }
        });
        w.on_popup_menu({
            let me = me.clone();
            move |which| {
                if let Some(m) = me.upgrade() {
                    let e = m.menu_ctx(|c| match which.as_str() {
                        "add" => c.add_more(),
                        "toolbar" => c.toolbar(),
                        "speed" => c.speed(),
                        "columns" | "density" => c.sub(which.as_str()),
                        _ => c.empty(),
                    });
                    fill(&m.win.get_menu_entries(), e, |v| m.win.set_menu_entries(v));
                }
            }
        });
        w.on_nav_clicked({
            let me = me.clone();
            move |id| {
                if let Some(m) = me.upgrade() {
                    m.nav(&id);
                }
            }
        });
        w.on_search_edited({
            let me = me.clone();
            move |t| {
                if let Some(m) = me.upgrade() {
                    m.st.borrow_mut().search = t.to_string();
                    m.rebuild();
                }
            }
        });
        w.on_type_chosen({
            let me = me.clone();
            move |i| {
                if let Some(m) = me.upgrade() {
                    m.st.borrow_mut().protocol = i.max(0) as usize;
                    m.rebuild();
                }
            }
        });
        w.on_row_pressed({
            let me = me.clone();
            move |id, ctrl, shift| {
                if let Some(m) = me.upgrade() {
                    m.select(id as u64, ctrl, shift);
                }
            }
        });
        w.on_rows_dragged({
            let me = me.clone();
            move |from, to| {
                if let Some(m) = me.upgrade() {
                    m.select_span(from, to);
                }
            }
        });
        w.on_row_activated({
            let me = me.clone();
            move |id| {
                if let Some(m) = me.upgrade() {
                    m.activate(id as u64);
                }
            }
        });
        w.on_row_context({
            let me = me.clone();
            move |id| {
                if let Some(m) = me.upgrade() {
                    let e = if id < 0 {
                        m.st.borrow_mut().selected.clear();
                        m.rebuild();
                        m.menu_ctx(|c| c.empty())
                    } else {
                        m.context_menu()
                    };
                    m.win.set_menu_entries(ModelRc::new(VecModel::from(e)));
                }
            }
        });
        w.on_blank_pressed({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    m.st.borrow_mut().selected.clear();
                    m.rebuild();
                }
            }
        });
        w.on_sort({
            let me = me.clone();
            move |col| {
                if let Some(m) = me.upgrade() {
                    let key = match col.as_str() {
                        "name" => SortKey::Name,
                        "size" => SortKey::Size,
                        "progress" => SortKey::Progress,
                        "status" => SortKey::Status,
                        "speed" => SortKey::Speed,
                        "eta" => SortKey::Eta,
                        "source" => SortKey::Source,
                        "added" => SortKey::Added,
                        other => crate::columns::def(other).map(|d| SortKey::Col(d.id)).unwrap_or(SortKey::Added),
                    };
                    {
                        let mut st = m.st.borrow_mut();
                        st.sort = if st.sort.0 == key { (key, !st.sort.1) } else { (key, false) };
                    }
                    m.rebuild();
                }
            }
        });
        w.on_table_resized({
            let me = me.clone();
            move || {
                if let Some(m) = me.upgrade() {
                    m.fit_columns();
                }
            }
        });
        w.on_col_size({
            let me = me.clone();
            move |id, width, done| {
                if let Some(m) = me.upgrade() {
                    m.size_column(&id, width, done);
                }
            }
        });
        w.on_col_fit({
            let me = me.clone();
            move |id| {
                if let Some(m) = me.upgrade() {
                    m.auto_size(Some(&id));
                }
            }
        });
        w.on_col_drag({
            let me = me.clone();
            move |id, x, done| {
                if let Some(m) = me.upgrade() {
                    m.drag_column(&id, x, done);
                }
            }
        });
        w.on_col_nudge({
            let me = me.clone();
            move |id, by| {
                if let (Some(m), Some(id)) = (me.upgrade(), id.strip_prefix("col-")) {
                    let next = crate::columns::nudged(&m.st.borrow().layout, id, by);
                    m.st.borrow_mut().layout = next;
                    m.layout_changed();
                }
            }
        });
        w.on_dialog_answer(|a| crate::windows::dialog_answer(&a));
        w.on_info_answer(|a| crate::tools::info_answer(&a));
        w.on_focus_step({
            let ww = w.as_weak();
            move |forward| {
                if let Some(w) = ww.upgrade() {
                    app::focus_step(w.window(), forward);
                }
            }
        });
        w.on_speed_changed({
            let me = me.clone();
            move |text, unit, typed| {
                if let Some(m) = me.upgrade() {
                    crate::speedlimit::changed(&m.win, &text, unit, typed);
                }
            }
        });
        w.on_speed_answer({
            let me = me.clone();
            move |a, text, unit| {
                if let Some(m) = me.upgrade() {
                    crate::speedlimit::answer(&m.win, &a, &text, unit);
                }
            }
        });
        w.on_tags_toggle({
            let me = me.clone();
            move |i| {
                if let Some(m) = me.upgrade() {
                    crate::tags::toggle(&m.win, i);
                }
            }
        });
        w.on_tags_answer({
            let me = me.clone();
            move |a, typed| {
                if let Some(m) = me.upgrade() {
                    crate::tags::answer(&m.win, &a, &typed);
                }
            }
        });
        w.on_tbc_toggle(crate::toolbar::toggle);
        w.on_tbc_focus(crate::toolbar::focus);
        w.on_tbc_answer(|a| crate::toolbar::answer(&a));
        w.on_refresh_edited(|text| crate::refresh::edited(&text));
        w.on_refresh_answer(|a| crate::refresh::answer(&a));
        w.on_toast_answer(|a| crate::windows::toast_answer(&a));
        w.on_key({
            let me = me.clone();
            move |text, ctrl, shift, alt| me.upgrade().map(|m| m.key(&text, ctrl, shift, alt)).unwrap_or(false)
        });
    }

    /// Show the window with VoltGet's own frame and its saved place.
    pub fn show(self: &Rc<Self>, visible: bool) {
        // Files dropped on the window (useDropImport): torrents to the
        // Torrent window, link lists to Batch, a single link file to Add.
        {
            use slint::winit_030::winit;
            let me = Rc::downgrade(self);
            let mut at = (0.0f64, 0.0f64);
            crate::frame::also(self.win.window(), move |w, ev| {
                match ev {
                    winit::event::WindowEvent::DroppedFile(p) => crate::windows::dropped(p.clone()),
                    winit::event::WindowEvent::CursorMoved { position, .. } => at = (position.x, position.y),
                    winit::event::WindowEvent::MouseInput { state: winit::event::ElementState::Pressed, button, .. } => {
                        if let Some(m) = me.upgrade() {
                            let k = w.scale_factor() as f64;
                            m.win.invoke_pointer_down((at.0 / k) as f32, (at.1 / k) as f32, *button == winit::event::MouseButton::Right);
                        }
                    }
                    _ => {}
                }
                slint::winit_030::EventResult::Propagate
            });
        }
        // Its saved place (window-state.json, shared with the WebView2 build):
        // the client size and the outer position, kept on a reachable monitor.
        let state = crate::window_state::WindowState::load(&app::shared().data_dir);
        if let Some(b) = state.saved() {
            let k = self.win.window().scale_factor() as f64;
            if let Some(b) = crate::window_state::placed(b, state.saved_scale(), &crate::windows::monitors(), k) {
                self.win.window().set_size(slint::PhysicalSize::new(b.width, b.height));
                self.win.window().set_position(slint::PhysicalPosition::new(b.x, b.y));
            }
            if b.maximized || state.restores_maximized() {
                self.win.window().set_maximized(true);
            }
        }
        if visible {
            let _ = self.win.show();
            crate::windows::bring_forward(self.win.window());
        }
        // the table's columns, fitted to its width (then again whenever it changes)
        self.fit_columns();
        let me = Rc::downgrade(self);
        crate::frame::attach(&self.win, FrameSpec { caption: 34.0, buttons: 3, max_index: Some(1), resizable: true, start_hole: 0.0 }, app::dark(), move |s| {
            if let Some(m) = me.upgrade() {
                m.win.set_max_hot(s.max_hot);
                m.win.set_max_down(s.max_down);
                m.win.set_inactive(!s.active);
                if !s.active {
                    m.win.invoke_close_menus(false);
                }
                m.win.set_is_max(s.maximized);
                // Options › Minimize to the notification area.
                // Linux: only where a notification area shows VoltGet's icon (tray.rs `host_available`).
                if s.minimized && !m.frame.borrow().minimized && app::pref_bool("minimizeToTray", false) && crate::tray::host_available() {
                    crate::windows::hide_main();
                }
                *m.frame.borrow_mut() = s;
            }
        });
    }

    pub fn refresh_look(&self) {
        crate::globals!(self.win);
        crate::frame::restyle(self.win.window(), app::dark());
        self.refresh_static();
        // titles in the new language, and the widths they need
        self.fit_columns();
        self.rebuild();
    }

    /// Round 97 (G2): View › Sidebar, Toolbar, Details pane and Status bar (and
    /// the toolbar's Hide toolbar) are stored preferences; the window follows
    /// them at start and whenever one changes. They were stored and ticked in
    /// the menu, but the window never changed.
    fn apply_view_prefs(&self) {
        let v = view_prefs(&app::prefs());
        self.win.set_show_toolbar(v.toolbar);
        self.win.set_show_inspector(v.inspector);
        self.win.set_show_statusbar(v.statusbar);
        self.win.set_show_sidebar(v.sidebar);
    }

    /// Texts that depend on the language only.
    fn refresh_static(&self) {
        self.apply_view_prefs();
        let t = app::lang();
        let labels: Vec<String> = MENU_TITLES.iter().map(|k| t.s(k)).collect();
        self.win.set_menu_titles(ModelRc::new(VecModel::from(crate::mnemonic::titles(&labels, t.rtl()))));
        let opts: Vec<SharedString> = PROTOCOLS.iter().map(|p| ss(t.s(&format!("filter.protocol.{p}")))).collect();
        self.win.set_type_options(ModelRc::new(VecModel::from(opts)));
        self.win.set_empty_title(t.s("empty.dropTitle").into());
        self.win.set_empty_hint(t.s("empty.dropBody").into());
    }

    /// Re-read the whole snapshot (start, configuration change, missed events).
    /// One reading at a time: what changes while one is under way is read once
    /// after it, however many changes there were (every download of a long
    /// list changing state had the whole list read and drawn again for each).
    pub fn reload(self: &Rc<Self>) {
        if self.reading.replace(true) {
            self.read_again.set(true);
            return;
        }
        let reading = Reading(self.reading.clone());
        // the cloud destinations' states, for the Export to menu (no provider is asked here)
        let me = Rc::downgrade(self);
        app::spawn(async { app::core().cloud_connections().await }, move |list| {
            if let Some(m) = me.upgrade() {
                m.st.borrow_mut().cloud_states = list
                    .into_iter()
                    .filter_map(|c| serde_json::to_value(c.state).ok().and_then(|v| v.as_str().map(|s| (c.destination, s.to_string()))))
                    .collect();
            }
        });
        let me = Rc::downgrade(self);
        app::spawn(async { app::core().snapshot().await }, move |snap| {
            drop(reading);
            if let Some(m) = me.upgrade() {
                {
                    let mut st = m.st.borrow_mut();
                    let st = &mut *st;
                    st.downloads = snap.downloads.iter().map(|d| (d.id.0, d.clone())).collect();
                    // a running HTTP transfer keeps the speed shown since its last event, not
                    // the Core's 3 s window (RC2 issue 11); the others drop their average
                    st.speeds.retain(|id, _| st.downloads.get(id).is_some_and(|d| d.state == DownloadState::Downloading));
                    for (id, s) in &st.speeds {
                        if let (Some(d), Some(v)) = (st.downloads.get_mut(id), s.shown()) {
                            d.speed_bps = v;
                        }
                    }
                    // one stopping (a Pause under way) has none, whatever the Core last measured
                    for d in st.downloads.values_mut().filter(|d| crate::pausing::is_asked(d.id.0)) {
                        d.speed_bps = 0;
                        d.eta_seconds = None;
                    }
                    let ids: BTreeSet<u64> = st.downloads.keys().copied().collect();
                    st.selected.retain(|i| ids.contains(i));
                    st.snap = Some(snap);
                }
                if let Some(why) = m.store_failing().filter(|_| !STORE_TOLD.replace(true)) {
                    say(store_said(Some(&why), &app::lang()));
                }
                if let Some(why) = m.torrents_failing().filter(|_| !TORRENTS_TOLD.replace(true)) {
                    say(torrents_said(Some(&why), &app::lang()));
                }
                m.rebuild();
                // the windows showing a download take in what this read brought (error,
                // waiting, retry, scan) now, not at their next event (RC2 issue 04)
                crate::progress::refresh_all();
                crate::props::refresh_all();
                if m.read_again.replace(false) {
                    m.reload();
                }
            }
        });
    }

    pub fn on_events(self: &Rc<Self>, batch: &[UiEvent]) {
        let mut rebuild = false;
        let mut reload = false;
        let mut patched: BTreeSet<u64> = BTreeSet::new();
        let mut said = Vec::new();
        let mut finished = Vec::new();
        {
            let mut st = self.st.borrow_mut();
            for ev in batch {
                match ev {
                    UiEvent::Desync => reload = true,
                    UiEvent::Core(e) => match e {
                        CoreEvent::DownloadCreated(d) => {
                            st.downloads.insert(d.id.0, d.clone());
                            rebuild = true;
                        }
                        CoreEvent::DownloadRemoved { id } => {
                            st.downloads.remove(&id.0);
                            st.speeds.remove(&id.0);
                            st.selected.remove(&id.0);
                            rebuild = true;
                        }
                        CoreEvent::DownloadStateChanged { id, state, .. } => {
                            if *state != DownloadState::Downloading {
                                st.speeds.remove(&id.0);
                            }
                            if let Some(d) = st.downloads.get_mut(&id.0) {
                                d.state = *state;
                                if !matches!(state, DownloadState::Verifying) {
                                    st.media_phase.remove(&id.0);
                                } else {
                                    // finishing (RC2 issue 11): nothing transfers, so
                                    // neither the last speed nor its time left stays
                                    d.speed_bps = 0;
                                    d.eta_seconds = None;
                                }
                            }
                            // A state change moves rows between buckets and refreshes the
                            // summary's other fields (hold, waiting, retry): re-read it.
                            reload = true;
                        }
                        CoreEvent::DownloadProgress(p) => {
                            // the Connections and Network columns: what the transfer said last
                            let live = match &p.volt_boost {
                                Some(b) => crate::columns::Live { connections: b.active_connections, links: b.interfaces.iter().map(|i| (i.name.clone(), i.useful_bps)).collect() },
                                None => crate::columns::Live { connections: 0, links: p.per_interface.iter().map(|c| (c.interface_name.clone(), c.speed_bps)).collect() },
                            };
                            st.live.insert(p.id.0, live);
                            // the speed every window shows: an HTTP transfer's own average of its
                            // committed bytes, never above what it recently did (RC2 issue 11)
                            let speed = crate::speed::shown(&mut st.speeds, p, crate::speed::now());
                            if let Some(d) = st.downloads.get_mut(&p.id.0) {
                                let bucket_before = model::status_of(d, None).def().bucket;
                                d.state = p.state;
                                d.downloaded_bytes = p.downloaded_bytes;
                                d.total_bytes = p.total_bytes.or(d.total_bytes);
                                // stopping (a Pause under way): no speed, no time left
                                let stopping = crate::pausing::shows(crate::pausing::is_asked(p.id.0), p.state);
                                d.speed_bps = if stopping { 0 } else { speed };
                                d.eta_seconds = if stopping { None } else { p.eta_seconds };
                                d.retrying = p.retrying;
                                model::take_progress_source(d, p);
                                model::take_progress_capture(d, p);
                                if p.torrent.is_some() {
                                    d.torrent = p.torrent.clone();
                                }
                                if p.debrid.is_some() {
                                    d.debrid = p.debrid.clone();
                                }
                                if p.archive.is_some() {
                                    d.archive = p.archive.clone();
                                }
                                if p.scan.is_some() {
                                    d.scan = p.scan.clone();
                                }
                                if let Some(rm) = &p.range_map {
                                    d.range_map = Some(rm.clone());
                                }
                                let after = model::status_of(d, None).def().bucket;
                                if after != bucket_before {
                                    rebuild = true;
                                } else {
                                    patched.insert(p.id.0);
                                }
                            }
                        }
                        CoreEvent::DownloadCompleted { id, .. } => {
                            if st.downloads.get(&id.0).is_some_and(|d| d.torrent.is_some()) {
                                finished.push(*id);
                            }
                            reload = true;
                        }
                        CoreEvent::DownloadFailed { .. } => reload = true,
                        CoreEvent::MediaPhase { id, phase, .. } => {
                            let v = serde_json::to_value(phase).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
                            st.media_phase.insert(id.0, v);
                            patched.insert(id.0);
                        }
                        CoreEvent::ConfigurationChanged => reload = true,
                        CoreEvent::FilesKept(k) => said.push(files_kept(k, &app::lang())),
                        CoreEvent::StoreFailing { why } => {
                            if let Some(s) = st.snap.as_mut() {
                                s.store_failing = why.clone();
                            }
                            if !(STORE_TOLD.replace(why.is_some()) && why.is_some()) {
                                said.push(store_said(why.as_deref(), &app::lang()));
                            }
                        }
                        CoreEvent::TorrentResumeFailing { why } => {
                            if let Some(s) = st.snap.as_mut() {
                                s.torrent_resume_failing = why.clone();
                            }
                            if !(TORRENTS_TOLD.replace(why.is_some()) && why.is_some()) {
                                said.push(torrents_said(why.as_deref(), &app::lang()));
                            }
                        }
                        _ => {}
                    },
                }
            }
        }
        for s in said {
            say(s);
        }
        for id in finished {
            app::spawn(async move { app::core().get_download(id).await }, |x| {
                if let Some(s) = x.and_then(|x| unconfirmed_said(&x, &app::lang())) {
                    say(s);
                }
            });
        }
        if reload {
            self.reload();
        }
        if rebuild {
            self.rebuild();
        } else if !patched.is_empty() {
            self.patch(&patched);
        }
        self.watch_quiet();
    }

    /// The quiet check runs while any transfer's speed is averaged here, and
    /// only then: an idle list wakes nothing.
    fn watch_quiet(self: &Rc<Self>) {
        let any = !self.st.borrow().speeds.is_empty();
        if any && !self.quiet.running() {
            let me = Rc::downgrade(self);
            self.quiet.start(slint::TimerMode::Repeated, crate::speed::QUIET_TICK, move || {
                if let Some(m) = me.upgrade() {
                    m.quiet_tick();
                }
            });
        } else if !any {
            self.quiet.stop();
        }
    }

    /// A running HTTP transfer that has sent no event for a while (the engine's
    /// single-stream path is silent while its body stalls) shows the speed the
    /// time alone gives it, 0 once it has stalled for 2 s, in the list, the
    /// status bar, the tray and its Progress window (RC2 issue 11).
    fn quiet_tick(&self) {
        let at = crate::speed::now();
        let mut patched = BTreeSet::new();
        let mut quiet = BTreeSet::new();
        {
            let mut st = self.st.borrow_mut();
            if st.speeds.is_empty() {
                drop(st);
                self.quiet.stop();
                return;
            }
            let st = &mut *st;
            for (id, v) in crate::speed::quiet(&st.speeds, at) {
                let Some(d) = st.downloads.get_mut(&id).filter(|d| d.state == DownloadState::Downloading && !crate::pausing::is_asked(d.id.0)) else { continue };
                quiet.insert(id);
                if d.speed_bps != v {
                    d.speed_bps = v;
                    patched.insert(id);
                }
            }
        }
        if !patched.is_empty() {
            self.patch(&patched);
        }
        if !quiet.is_empty() {
            crate::progress::quiet(&quiet, at);
        }
    }

    /// `names`: [`Self::names`], read once for all the rows drawn together.
    fn row_of(&self, st: &ListState, d: &DownloadSummary, names: &Names) -> DlRow {
        let t = app::lang();
        let mp = st.media_phase.get(&d.id.0).map(String::as_str);
        let status = model::status_of(d, mp);
        let def = status.def();
        let frac = model::fraction(d);
        let fills = if def.indeterminate && frac.is_none() { vec![0.0; TABLE_SEGMENTS] } else { model::segments(frac, d.range_map.as_deref(), TABLE_SEGMENTS) };
        let running = def.bucket == Bucket::Active;
        let src = model::source_view(d, &t);
        let name = if d.file_name.is_empty() { d.url.clone() } else { d.file_name.clone() };
        let size = match d.total_bytes {
            Some(n) if n > 0 => t.bytes(n),
            _ => "—".into(),
        };
        let pct = match frac {
            Some(f) if d.total_bytes.is_some() || d.state == DownloadState::Completed => t.percent(f),
            _ => "—".into(),
        };
        let speed = if running && d.speed_bps > 0 { t.speed(d.speed_bps) } else { "—".into() };
        let eta = {
            let e = model::eta_text(d, &t, status);
            if e.is_empty() {
                "—".into()
            } else {
                e
            }
        };
        let status_text = t.s(def.label);
        let (queues, categories) = names;
        let cx = crate::columns::Ctx { t: &t, queues, categories, live: st.live.get(&d.id.0) };
        let cells: Vec<SharedString> = st
            .drawn
            .iter()
            .map(|id| match *id {
                "size" => size.as_str().into(),
                "speed" => speed.as_str().into(),
                "eta" => eta.as_str().into(),
                x if is_rich(x) => SharedString::new(),
                x => crate::columns::text(d, x, &cx).into(),
            })
            .collect();
        let a11y = [name.as_str(), size.as_str(), pct.as_str(), status_text.as_str(), speed.as_str(), eta.as_str(), src.name.as_str(), src.long.as_str()].join(" ");
        DlRow {
            id: d.id.0 as i32,
            name: name.into(),
            kind: model::file_kind(&d.file_name, &d.category),
            size: size.into(),
            fills: ModelRc::new(VecModel::from(fills)),
            pct: pct.into(),
            status: status_text.into(),
            status_icon: def.icon,
            tone: def.tone as i32,
            spinning: def.indeterminate,
            speed: speed.into(),
            eta: eta.into(),
            source: (if src.alone { String::new() } else { src.name.clone() }).into(),
            health: src.short.into(),
            health_icon: src.icon,
            health_tone: src.tone as i32,
            selected: st.selected.contains(&d.id.0),
            a11y: a11y.into(),
            cells: ModelRc::new(VecModel::from(cells)),
        }
    }

    /// `q`: the search text, trimmed and in lower case.
    fn matches(&self, st: &ListState, d: &DownloadSummary, q: &str) -> bool {
        let status = model::status_of(d, st.media_phase.get(&d.id.0).map(String::as_str));
        let ok = match &st.scope {
            Scope::All => true,
            Scope::Bucket(b) => in_bucket(*b, status.def().bucket),
            Scope::Category(c) => d.category == *c,
            Scope::Queue(q) => serde_json::to_value(&d.queue_id).ok().and_then(|v| v.as_str().map(str::to_string).or_else(|| Some(v.to_string()))).as_deref() == Some(q.as_str()),
            Scope::Tag(t) => d.tags.iter().any(|x| x == t),
        };
        if !ok {
            return false;
        }
        if st.protocol > 0 && model::protocol_group(d) != PROTOCOLS[st.protocol] {
            return false;
        }
        q.is_empty() || d.file_name.to_lowercase().contains(q) || d.url.to_lowercase().contains(q)
    }

    /// Membership, order, counts: recompute everything.
    pub fn rebuild(&self) {
        let began = std::time::Instant::now();
        let t = app::lang();
        let rows: Vec<DlRow>;
        {
            let mut st = self.st.borrow_mut();
            let q = st.search.trim().to_lowercase();
            let mut ids: Vec<&DownloadSummary> = st.downloads.values().filter(|d| self.matches(&st, d, &q)).collect();
            let (key, desc) = st.sort;
            let names = self.names(&st);
            use std::cmp::Ordering;
            // The keys that take work to make are made once a row, not once a comparison.
            match key {
                SortKey::Name => sort_keyed(&mut ids, desc, |d| d.file_name.to_lowercase(), Ord::cmp),
                SortKey::Col(id) => sort_keyed(
                    &mut ids,
                    desc,
                    |d| crate::columns::sort_value(d, id, &crate::columns::Ctx { t: &t, queues: &names.0, categories: &names.1, live: st.live.get(&d.id.0) }),
                    |a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal),
                ),
                _ => ids.sort_by(|a, b| {
                let o = match key {
                    SortKey::Added => (a.created_at_unix, a.id.0).cmp(&(b.created_at_unix, b.id.0)),
                    SortKey::Size => a.total_bytes.unwrap_or(0).cmp(&b.total_bytes.unwrap_or(0)),
                    SortKey::Progress => model::fraction(a).unwrap_or(0.0).partial_cmp(&model::fraction(b).unwrap_or(0.0)).unwrap_or(Ordering::Equal),
                    SortKey::Status => (model::status_of(a, None) as u8).cmp(&(model::status_of(b, None) as u8)),
                    SortKey::Speed => a.speed_bps.cmp(&b.speed_bps),
                    SortKey::Eta => a.eta_seconds.unwrap_or(u64::MAX).cmp(&b.eta_seconds.unwrap_or(u64::MAX)),
                    SortKey::Source => a.url.cmp(&b.url),
                    SortKey::Name | SortKey::Col(_) => Ordering::Equal, // above
                };
                if desc {
                    o.reverse()
                } else {
                    o
                }
                }),
            }
            let visible: Vec<u64> = ids.iter().map(|d| d.id.0).collect();
            rows = ids.iter().map(|d| self.row_of(&st, d, &names)).collect();
            let st = &mut *st;
            prune_selection(&mut st.selected, &mut st.anchor, &visible);
            st.visible = visible;
        }
        self.rows.set_vec(rows);
        let st = self.st.borrow();
        let n = st.visible.len();
        self.win.set_empty(st.downloads.is_empty());
        self.win.set_work_count(t.t("filter.count", &[("count", n.into())]).into());
        self.win.set_work_title(self.scope_title(&st).into());
        self.refresh_nav(&st);
        drop(st);
        self.refresh_chrome();
        tracing::debug!(rows = n, us = began.elapsed().as_micros() as u64, "list rebuilt");
    }

    /// Progress for rows already in place: a row is set only when something in
    /// it changed, and its segment and cell models are filled in place (RC2 issue 11).
    fn patch(&self, ids: &BTreeSet<u64>) {
        let st = self.st.borrow();
        let names = self.names(&st);
        for id in ids {
            if let Some(pos) = st.visible.iter().position(|v| v == id) {
                if let Some(d) = st.downloads.get(id) {
                    let row = self.row_of(&st, d, &names);
                    match self.rows.row_data(pos) {
                        Some(old) => {
                            let row = keep_models(&old, row);
                            if row != old {
                                self.rows.set_row_data(pos, row);
                            }
                        }
                        None => self.rows.set_row_data(pos, row),
                    }
                }
            }
        }
        drop(st);
        self.refresh_chrome();
    }

    fn scope_title(&self, st: &ListState) -> String {
        let t = app::lang();
        match &st.scope {
            Scope::All => t.s("workspace.all"),
            Scope::Bucket(b) => t.s(&format!("nav.{b}")),
            Scope::Category(c) => self.category_name(st, c),
            Scope::Queue(q) => st
                .snap
                .as_ref()
                .and_then(|s| s.queues.iter().find(|x| serde_json::to_value(&x.id).ok().map(|v| v.as_str().map(str::to_string).unwrap_or(v.to_string())).as_deref() == Some(q.as_str())))
                .map(|x| x.name.clone())
                .unwrap_or_default(),
            Scope::Tag(tag) => format!("#{tag}"),
        }
    }

    fn category_name(&self, st: &ListState, id: &str) -> String {
        let t = app::lang();
        let key = format!("category.{id}");
        if t.has(&key) {
            return t.s(&key);
        }
        st.snap.as_ref().and_then(|s| s.categories.iter().find(|c| c.id == id)).map(|c| c.name.clone()).unwrap_or_else(|| id.to_string())
    }

    fn refresh_nav(&self, st: &ListState) {
        let t = app::lang();
        let mut counts: HashMap<&'static str, i32> = HashMap::new();
        let mut cats: HashMap<String, i32> = HashMap::new();
        for d in st.downloads.values() {
            let b = bucket_id(model::status_of(d, None).def().bucket);
            *counts.entry(b).or_default() += 1;
            *cats.entry(d.category.clone()).or_default() += 1;
        }
        let all = st.downloads.len() as i32;
        let nav = |id: &str, label: String, count: i32, icon: i32, active: bool| NavEntry { id: id.into(), label: label.into(), count, show_count: true, icon, active, group: false, open: false, child: false };
        let downloads = vec![
            nav("all", t.s("nav.all"), all, 0, st.scope == Scope::All),
            nav("active", t.s("nav.active"), *counts.get("active").unwrap_or(&0), 1, st.scope == Scope::Bucket("active")),
            nav("queued", t.s("nav.queued"), *counts.get("queued").unwrap_or(&0), 2, st.scope == Scope::Bucket("queued")),
            nav("paused", t.s("nav.paused"), *counts.get("paused").unwrap_or(&0), 3, st.scope == Scope::Bucket("paused")),
            nav("completed", t.s("nav.completed"), *counts.get("completed").unwrap_or(&0) + *counts.get("seeding").unwrap_or(&0), 4, st.scope == Scope::Bucket("completed")),
            nav("failed", t.s("nav.failed"), *counts.get("failed").unwrap_or(&0), 5, st.scope == Scope::Bucket("failed")),
        ];
        self.win.set_nav_downloads(ModelRc::new(VecModel::from(downloads)));
        // Library: the categories, in the snapshot's order (Sidebar.tsx shows no counts here).
        let cat_icon = |id: &str| match id {
            "documents" => 6,
            "video" => 7,
            "audio" => 8,
            "archives" => 9,
            "applications" => 10,
            "other" => 11,
            "images" => 17,
            _ => 15,
        };
        let mut lib = Vec::new();
        if let Some(snap) = &st.snap {
            for c in &snap.categories {
                let mut e = nav(&format!("cat:{}", c.id), self.category_name(st, &c.id), *cats.get(&c.id).unwrap_or(&0), cat_icon(&c.id), st.scope == Scope::Category(c.id.clone()));
                e.show_count = false;
                lib.push(e);
            }
        }
        self.win.set_nav_library(ModelRc::new(VecModel::from(lib)));
        let group = |id: &'static str, label: &str, icon: i32| NavEntry {
            id: id.into(),
            label: t.s(label).into(),
            count: 0,
            show_count: false,
            icon,
            active: false,
            group: true,
            open: st.open_groups.contains(id),
            child: false,
        };
        let mut org = vec![group("g:queues", "nav.queues", 12)];
        if st.open_groups.contains("g:queues") {
            if let Some(snap) = &st.snap {
                for q in &snap.queues {
                    let qid = serde_json::to_value(&q.id).ok().map(|v| v.as_str().map(str::to_string).unwrap_or(v.to_string())).unwrap_or_default();
                    let mut e = nav(&format!("queue:{qid}"), q.name.clone(), 0, 12, st.scope == Scope::Queue(qid.clone()));
                    e.show_count = false;
                    e.child = true;
                    org.push(e);
                }
            }
        }
        org.push(group("g:tags", "nav.tags", 13));
        if st.open_groups.contains("g:tags") {
            let tags: BTreeSet<&String> = st.downloads.values().flat_map(|d| d.tags.iter()).collect();
            for tag in tags {
                let mut e = nav(&format!("tag:{tag}"), tag.clone(), 0, 16, st.scope == Scope::Tag(tag.clone()));
                e.show_count = false;
                e.child = true;
                org.push(e);
            }
        }
        org.push(group("g:filters", "nav.savedFilters", 14));
        self.win.set_nav_organize(ModelRc::new(VecModel::from(org)));
    }

    fn selected_summaries(&self) -> Vec<DownloadSummary> {
        let st = self.st.borrow();
        st.selected.iter().filter_map(|i| st.downloads.get(i).cloned()).collect()
    }

    /// Toolbar enablement, the details pane and the status bar.
    pub fn refresh_chrome(&self) {
        let t = app::lang();
        let st = self.st.borrow();
        let sel: Vec<&DownloadSummary> = st.selected.iter().filter_map(|i| st.downloads.get(i)).collect();
        let statuses: Vec<Status> = sel.iter().map(|d| model::status_of(d, None)).collect();
        let all: Vec<Status> = st.downloads.values().map(|d| model::status_of(d, None)).collect();
        let can_resume = statuses.iter().any(|s| s.can_resume());
        let can_pause = statuses.iter().any(|s| s.can_pause());
        let any_running = all.iter().any(|s| s.can_pause());
        let any_completed = st.downloads.values().any(|d| d.state == DownloadState::Completed);
        // the chosen buttons (Toolbar.tsx), a separator between groups; Add is the split button before them
        let any_paused = st.downloads.values().any(|d| d.state == DownloadState::Paused && model::status_of(d, None).can_resume());
        let tb: Vec<TbItem> = st
            .toolbar
            .iter()
            .enumerate()
            .filter(|(_, id)| **id != "add")
            .filter_map(|(i, id)| {
                let x = crate::toolbar::item(id)?;
                let enabled = match *id {
                    "resume" => can_resume,
                    "pause" => can_pause,
                    "pauseAll" => any_running,
                    "resumeAll" => any_paused,
                    "remove" => !sel.is_empty(),
                    "removeCompleted" => any_completed,
                    "openFolder" => sel.len() == 1,
                    _ => true,
                };
                Some(TbItem { id: x.id.into(), label: t.s(x.label).into(), tip: t.s(x.tip).into(), icon: x.icon, enabled, sep_before: crate::toolbar::separator_before(&st.toolbar, i) })
            })
            .collect();
        self.win.set_show_add(st.toolbar.contains(&"add"));
        // in place: the toolbar keeps its buttons through every progress event (RC2 issue 11)
        if let Some(m) = crate::modelsync::sync(&self.win.get_toolbar(), tb) {
            self.win.set_toolbar(m);
        }

        // Inspector.tsx
        let insp = if sel.len() == 1 {
            let d = sel[0];
            let s = statuses[0];
            let src = model::source_view(d, &t);
            let mut line = t.s(s.def().label);
            if let Some(n) = d.total_bytes.filter(|n| *n > 0) {
                line = format!("{line} · {}", t.bytes(n));
            }
            Inspect {
                shown: true,
                many: false,
                name: d.file_name.clone().into(),
                kind: model::file_kind(&d.file_name, &d.category),
                line: line.into(),
                source: (if src.alone { String::new() } else { src.name }).into(),
                health: src.long.into(),
                health_icon: src.icon,
                health_tone: src.tone as i32,
                can_pause: s.can_pause(),
                can_resume: s.can_resume(),
                none_text: "".into(),
            }
        } else {
            Inspect {
                shown: false,
                none_text: if sel.is_empty() { t.s("inspector.none") } else { t.t("inspector.many", &[("count", sel.len().into()), ("size", t.bytes(sel.iter().filter_map(|d| d.total_bytes).sum()).into())]) }.into(),
                ..Default::default()
            }
        };
        self.win.set_inspect(insp);

        // StatusBar.tsx
        let queued = all.iter().filter(|s| s.def().bucket == Bucket::Queued).count();
        let active = all.iter().filter(|s| s.def().bucket == Bucket::Active).count();
                let state = if active > 0 { t.t("statusbar.active", &[("count", active.into())]) } else { t.s("statusbar.ready") };
        let limit = st.snap.as_ref().and_then(|s| s.settings.global_limit_bps).filter(|n| *n > 0);
        // the running downloads' speed and, when two or more carry, the networks carrying them
        let (total, links) = traffic(st.downloads.values().filter(|d| model::status_of(d, None).def().bucket == Bucket::Active).map(|d| (d, st.live.get(&d.id.0))));
        let sb = StatusBar {
            state: state.into(),
            speed: if active > 0 { t.ltr(&t.rate(total)) } else { String::new() }.into(),
            links: if links.len() > 1 { links.join(" + ") } else { String::new() }.into(),
            links_tip: t.s("statusbar.networksTip").into(),
            version: format!("V{}", short_version(&app::shared().version)).into(),
            queued: if queued > 0 { t.t("statusbar.queued", &[("count", queued.into())]) } else { String::new() }.into(),
            browser: crate::windows::browser_status_text().into(),
            browser_attention: crate::windows::browser_needs_attention(),
            browser_tip: crate::browser::status_tip().into(),
            // round 98 (M15): what the setting is (it read "Automatic" whatever it was)
            boost: t.s(if st.snap.as_ref().is_some_and(|s| s.settings.acceleration == voltget_app_api::Acceleration::SingleConnection) { "statusbar.boostSingle" } else { "statusbar.boostAutomatic" }).into(),
            limit: match limit {
                Some(n) => t.t("statusbar.limitValue", &[("limit", t.limit_speed(n).into())]),
                None => t.s("statusbar.limitUnlimited"),
            }
            .into(),
        };
        self.win.set_status(sb);

        // the notification-area icon follows the list (MainWindow.tsx)
        let attention = st.downloads.values().any(|d| d.hold.is_some());
        let running: Vec<&DownloadSummary> = st.downloads.values().filter(|d| model::status_of(d, None).def().bucket == Bucket::Active).collect();
        let paused = running.is_empty() && st.downloads.values().any(|d| d.state == DownloadState::Paused);
        let activity = if attention {
            crate::brand::Activity::Attention
        } else if !running.is_empty() {
            crate::brand::Activity::Active
        } else if paused {
            crate::brand::Activity::Paused
        } else {
            crate::brand::Activity::Idle
        };
        let speed: u64 = running.iter().map(|d| d.speed_bps).sum();
        let tip = if !running.is_empty() {
            format!("VoltGet\n{}", t.t("tray.tipActive", &[("count", running.len().into()), ("speed", t.rate(speed).into())]))
        } else if paused {
            format!("VoltGet\n{}", t.s("tray.tipPaused"))
        } else {
            format!("VoltGet\n{}", t.s("tray.tipReady"))
        };
        crate::tray::status(activity, tip);
        let can_resume = st.downloads.values().any(|d| d.state == DownloadState::Paused && d.hold.is_none());
        crate::tray::labels(app::pref_bool(crate::clipboard::KEY, crate::clipboard::DEFAULT_ENABLED), any_running, can_resume);
    }

    // ── selection ──

    /// A left-button drag over the list (round 94): the rows it spans, from
    /// the row the press was on to the row under the pointer, become the
    /// selection. The anchor stays where the press was, so Shift+click after
    /// a drag still counts from it.
    fn select_span(&self, from: i32, to: i32) {
        {
            let mut st = self.st.borrow_mut();
            let span = span_ids(&st.visible, from, to);
            if st.selected.len() == span.len() && span.iter().all(|id| st.selected.contains(id)) {
                return;
            }
            st.selected.clear();
            st.selected.extend(span);
        }
        self.show_selection();
    }

    fn select(&self, id: u64, ctrl: bool, shift: bool) {
        {
            let mut st = self.st.borrow_mut();
            if shift {
                if let (Some(a), Some(bi)) = (st.anchor.and_then(|a| st.visible.iter().position(|v| *v == a)), st.visible.iter().position(|v| *v == id)) {
                    let (lo, hi) = if a <= bi { (a, bi) } else { (bi, a) };
                    let range: Vec<u64> = st.visible[lo..=hi].to_vec();
                    if !ctrl {
                        st.selected.clear();
                    }
                    st.selected.extend(range);
                }
            } else if ctrl {
                if !st.selected.remove(&id) {
                    st.selected.insert(id);
                }
                st.anchor = Some(id);
            } else {
                st.selected.clear();
                st.selected.insert(id);
                st.anchor = Some(id);
            }
        }
        self.show_selection();
    }

    /// The rows' selection flags after the selection changed (only the flag
    /// changed).
    fn show_selection(&self) {
        let st = self.st.borrow();
        for (i, v) in st.visible.iter().enumerate() {
            if let Some(mut r) = self.rows.row_data(i) {
                let on = st.selected.contains(v);
                if r.selected != on {
                    r.selected = on;
                    self.rows.set_row_data(i, r);
                }
            }
        }
        drop(st);
        self.refresh_chrome();
    }

    fn activate(&self, id: u64) {
        let d = self.st.borrow().downloads.get(&id).cloned();
        if let Some(d) = d {
            if d.state == DownloadState::Completed {
                crate::shellops::open_download(d.id.0);
            } else {
                crate::windows::show_progress(id);
            }
        }
    }

    fn nav(self: &Rc<Self>, id: &str) {
        {
            let mut st = self.st.borrow_mut();
            if let Some(g) = id.strip_prefix("g:") {
                let key: &'static str = match g {
                    "queues" => "g:queues",
                    "tags" => "g:tags",
                    _ => "g:filters",
                };
                if !st.open_groups.remove(key) {
                    st.open_groups.insert(key);
                }
            } else {
                st.scope = match id {
                    "all" => Scope::All,
                    "active" => Scope::Bucket("active"),
                    "queued" => Scope::Bucket("queued"),
                    "paused" => Scope::Bucket("paused"),
                    "completed" => Scope::Bucket("completed"),
                    "failed" => Scope::Bucket("failed"),
                    x if x.starts_with("cat:") => Scope::Category(x[4..].to_string()),
                    x if x.starts_with("queue:") => Scope::Queue(x[6..].to_string()),
                    x if x.starts_with("tag:") => Scope::Tag(x[4..].to_string()),
                    _ => Scope::All,
                };
            }
        }
        self.rebuild();
    }

    // ── menus ──

    fn menu_ctx<R>(&self, f: impl FnOnce(&crate::menus::Ctx) -> R) -> R {
        let t = app::lang();
        let st = self.st.borrow();
        let sel: Vec<&DownloadSummary> = st.selected.iter().filter_map(|i| st.downloads.get(i)).collect();
        let all: Vec<&DownloadSummary> = st.downloads.values().collect();
        let (queues, categories, destinations, global_limit) = match &st.snap {
            Some(s) => (
                s.queues.iter().map(|q| (serde_json::to_value(&q.id).map(|v| v.to_string().trim_matches('"').to_string()).unwrap_or_default(), q.name.clone())).collect(),
                s.categories.iter().map(|c| (c.id.clone(), self.category_name(&st, &c.id))).collect(),
                serde_json::to_value(&s.settings.cloud)
                    .ok()
                    .and_then(|v| v.get("destinations").cloned())
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|d| {
                        let id = d.get("id")?.as_u64()? as u32;
                        // destinationStatus: the Core's last check, else whether the account must sign in again
                        let state = st.cloud_states.get(&id).cloned().unwrap_or_else(|| {
                            if d.get("attention").and_then(|a| a.as_str()) == Some("sign_in_again") { "auth_required".into() } else { "unverified".into() }
                        });
                        Some((id, d.get("label")?.as_str()?.to_string(), state))
                    })
                    .collect(),
                s.settings.global_limit_bps,
            ),
            None => (vec![], vec![], vec![], None),
        };
        let scoped_done = sel
            .first()
            .and_then(|d| {
                app::core().scoped_completion_actions().into_iter().find_map(|(scope, action)| {
                    let sv = serde_json::to_value(&scope).ok()?;
                    (sv.get("kind")?.as_str()? == "download" && sv.get("id")?.as_u64()? == d.id.0).then(|| serde_json::to_value(&action).ok()?.get("kind")?.as_str().map(str::to_string)).flatten()
                })
            })
            .unwrap_or_else(|| "none".into());
        let columns_no_room = crate::columns::visible(&st.layout).iter().filter(|c| !st.drawn.is_empty() && !st.drawn.contains(&c.id)).map(|c| c.id.to_string()).collect();
        let ctx = crate::menus::Ctx { sel, all, queues, categories, destinations, global_limit, scoped_done, columns_hidden: st.layout.hidden.clone(), columns_order: st.layout.order.clone(), columns_no_room, t: &t };
        f(&ctx)
    }

    fn menu(&self, i: i32) -> Vec<MenuEntry> {
        self.menu_ctx(|c| c.bar(i))
    }

    fn context_menu(&self) -> Vec<MenuEntry> {
        self.menu_ctx(|c| c.row())
    }

    fn submenu(&self, id: &str) -> Vec<MenuEntry> {
        self.menu_ctx(|c| c.sub(id))
    }

    // ── commands ──

    fn set_pref(&self, key: &str, v: serde_json::Value) {
        let mut patch = serde_json::Map::new();
        patch.insert(key.to_string(), v);
        if let Err(e) = app::shared().prefs.set(patch) {
            tracing::warn!(error = %e, "could not store the preference");
        }
        app::refresh_look();
    }

    /// Cancel All. Round 98 (M10): confirmed, it cancels the downloads the
    /// question counted that still run, not whatever runs by then ("Cancel 1
    /// Download" cancelled the two that had started while it was asked, and
    /// discarded their data).
    fn cancel_running(&self, asked: Option<&[u64]>) {
        let now: Vec<u64> = self.st.borrow().downloads.values().filter(|d| crate::commands::is_running(d)).map(|d| d.id.0).collect();
        let ids: Vec<DownloadId> = match asked {
            Some(a) => still_running(a, &now),
            None => now,
        }
        .into_iter()
        .map(DownloadId)
        .collect();
        if ids.is_empty() {
            return;
        }
        let core = app::core();
        app::run("cancel all", async move { core.cancel_all(&ids).await.map(|_| ()) });
    }

    /// Why the list of downloads cannot be saved now, if it cannot.
    pub fn store_failing(&self) -> Option<String> {
        self.st.borrow().snap.as_ref().and_then(|s| s.store_failing.clone())
    }

    /// Why where the torrents got to cannot be saved, while it cannot.
    fn torrents_failing(&self) -> Option<String> {
        self.st.borrow().snap.as_ref().and_then(|s| s.torrent_resume_failing.clone())
    }

    /// Ask first (app/confirmations.ts CONFIRM_TEXT), then run the command.
    fn confirm_and(self: &Rc<Self>, cmd: &str, sel: Vec<DownloadSummary>) {
        let t = app::lang();
        let running = self.st.borrow().downloads.values().filter(|d| crate::commands::is_running(d)).count();
        let completed = self.st.borrow().downloads.values().filter(|d| d.state == DownloadState::Completed).count();
        let n = sel.len();
        let one = |f: &dyn Fn(&DownloadSummary) -> String| if n == 1 { f(&sel[0]) } else { String::new() };
        let c = |k: &str, v: usize| t.t(k, &[("count", v.into())]);
        // a live recording among what would be cancelled
        let live = match cmd {
            "cancelAll" => self.st.borrow().downloads.values().any(|d| crate::commands::is_running(d) && crate::commands::capturing(d)),
            _ => sel.iter().any(crate::commands::capturing),
        };
        let (title, body, detail, kind, ok, ok_kind, keep) = match cmd {
            "cancel" => (c("confirm.cancel.title", n), cancel_body(c("confirm.cancel.body", n), live, &t), one(&|d| d.file_name.clone()), 1, t.s("confirm.cancel.confirm"), 3, t.s("common.cancel")),
            "remove" => (c("confirm.remove.title", n), c("confirm.remove.partialBody", n), one(&|d| d.file_name.clone()), 1, t.s("confirm.remove.confirm"), 3, t.s("common.cancel")),
            "removeDelete" => (c("confirm.delete.title", n), format!("{} {}", c("confirm.delete.body", n), t.s("confirm.delete.kept")), one(&|d| d.destination.clone()), 2, t.s("confirm.delete.confirm"), 3, t.s("common.cancel")),
            "cancelAll" => (t.s("confirm.cancelAll.title"), cancel_body(c("confirm.cancelAll.body", running), live, &t), String::new(), 2, c("confirm.cancelAll.confirm", running), 3, t.s("confirm.cancelAll.keep")),
            _ => (c("confirm.removeCompleted.title", completed), c("confirm.removeCompleted.body", completed), String::new(), 1, t.s("confirm.removeCompleted.confirm"), 1, t.s("common.cancel")),
        };
        let me = Rc::downgrade(self);
        let cmd = cmd.to_string();
        let ids: Vec<u64> = sel.iter().map(|d| d.id.0).collect();
        // round 98 (M10): the downloads the question counts
        let asked: Vec<u64> = self.st.borrow().downloads.values().filter(|d| crate::commands::is_running(d)).map(|d| d.id.0).collect();
        crate::windows::dialog(
            crate::Dialog { shown: true, kind, title: title.into(), body: body.into(), detail: detail.into(), ok: ok.into(), ok_kind, cancel: keep.into(), extra: "".into() },
            move |a| {
                if a != "ok" {
                    return;
                }
                if let Some(m) = me.upgrade() {
                    if cmd == "cancelAll" {
                        m.cancel_running(Some(&asked));
                        return;
                    }
                    m.st.borrow_mut().selected = ids.iter().copied().collect();
                    m.confirmed.set(true);
                    m.command(&cmd);
                    m.confirmed.set(false);
                }
            },
        );
    }

    /// Custom… in a speed-limit menu (MainWindow.tsx `customLimit`): the
    /// global limit, or the selection's, starting from the limit it shares.
    fn custom_limit(self: &Rc<Self>, global: bool) {
        let t = app::lang();
        let value = if global {
            self.st.borrow().snap.as_ref().and_then(|s| s.settings.global_limit_bps).filter(|n| *n > 0)
        } else {
            let sel = self.selected_summaries();
            let limited: Vec<&DownloadSummary> = sel.iter().filter(|d| crate::commands::allows(d, "setLimit")).collect();
            if !limited.is_empty() && limited.iter().all(|d| d.limit_bps == limited[0].limit_bps) {
                limited[0].limit_bps
            } else {
                None
            }
        };
        let title = t.s(if global { "speed.customTitle" } else { "speed.customTitleSelected" });
        let me = Rc::downgrade(self);
        crate::speedlimit::open(&self.win, title, value, move |bps| {
            let Some(m) = me.upgrade() else { return };
            let core = app::core();
            if global {
                app::run("global limit", async move { core.set_global_limit(Some(bps)).await });
            } else {
                for d in m.selected_summaries().into_iter().filter(|d| crate::commands::allows(d, "setLimit")) {
                    let c = core.clone();
                    app::run("download limit", async move { c.set_download_limit(d.id, Some(bps)).await });
                }
            }
        });
    }

    /// Queue and category names, for the columns that show them.
    fn names(&self, st: &ListState) -> Names {
        match &st.snap {
            Some(s) => (
                // queueLabel: the main queue under its name in the language in use
                s.queues
                    .iter()
                    .map(|q| {
                        let name = if q.id == voltget_app_api::QueueId::MAIN && q.name == "Main" { app::lang().s("queue.main") } else { q.name.clone() };
                        (serde_json::to_value(&q.id).map(|v| v.to_string().trim_matches('"').to_string()).unwrap_or_default(), name)
                    })
                    .collect(),
                s.categories.iter().map(|c| (c.id.clone(), self.category_name(st, &c.id))).collect(),
            ),
            None => (Vec::new(), Vec::new()),
        }
    }

    /// A text's width in the list's font (the header's when `bold`), as the window measures it.
    fn measure(&self, text: &str, bold: bool) -> f32 {
        self.win.set_measure_bold(bold);
        self.win.set_measure_text(text.into());
        self.win.get_measure_w()
    }

    /// E11: the shown columns fitted to the table's width (columns.rs `fitted`, `layout_widths`), drawn in
    /// reading order, reversed right to left. The rows are rebuilt when another set of columns is drawn.
    fn fit_columns(&self) {
        let t = app::lang();
        let table_w = self.win.get_table_w();
        if table_w <= 0.0 {
            return;
        }
        let floor = |c: &crate::columns::ColDef| self.measure(&t.s(c.title), true) + 18.0;
        let (mut fit, mut widths) = {
            let st = self.st.borrow();
            let shown = crate::columns::visible(&st.layout);
            let fit = crate::columns::fitted(&shown, &st.layout, table_w, &floor);
            let widths = crate::columns::layout_widths(&fit, &st.layout, table_w, &floor);
            let widths = crate::columns::squeezed(&fit, widths, table_w);
            (fit, widths)
        };
        let last = fit.last().map(|c| c.id);
        if t.rtl() {
            fit.reverse();
            widths.reverse();
        }
        let cols: Vec<crate::TCol> = fit
            .iter()
            .zip(&widths)
            .map(|(c, w)| crate::TCol {
                id: c.id.into(),
                title: t.s(c.title).into(),
                width: *w,
                kind: match c.id {
                    "name" => 0,
                    "progress" => 1,
                    "status" => 2,
                    "source" => 3,
                    _ if c.numeric => 5,
                    _ => 4,
                },
                ltr: c.ltr,
                last: Some(c.id) == last,
            })
            .collect();
        // In place while the same columns stay: a header's edge being dragged is
        // not made anew under the pointer, and the rows keep their cells.
        let now = self.win.get_cols();
        if now.row_count() == cols.len() && now.iter().zip(&cols).all(|(a, b)| a.id == b.id) {
            for (i, c) in cols.into_iter().enumerate() {
                if now.row_data(i).as_ref() != Some(&c) {
                    now.set_row_data(i, c);
                }
            }
        } else {
            self.win.set_cols(ModelRc::new(VecModel::from(cols)));
        }
        let drawn: Vec<&'static str> = fit.iter().map(|c| c.id).collect();
        let changed = {
            let mut st = self.st.borrow_mut();
            let changed = st.drawn != drawn;
            st.drawn = drawn;
            changed
        };
        if changed {
            self.rebuild();
        }
    }

    /// The layout changed: kept, fitted again, the rows redrawn.
    fn layout_changed(&self) {
        crate::columns::save(&app::shared().data_dir, &self.st.borrow().layout);
        self.fit_columns();
        self.rebuild();
    }

    /// The columns drawn now and their widths, in the layout's order.
    fn drawn_widths(&self) -> (Vec<&'static str>, Vec<f32>) {
        let mut v: Vec<(&'static str, f32)> = self.win.get_cols().iter().filter_map(|c| crate::columns::def(&c.id).map(|d| (d.id, c.width))).collect();
        if app::lang().rtl() {
            v.reverse();
        }
        v.into_iter().unzip()
    }

    /// A header's edge dragged to give its column this width; kept when it is let go.
    fn size_column(&self, id: &str, width: f32, done: bool) {
        let (drawn, widths) = self.drawn_widths();
        let next = crate::columns::resized(&self.st.borrow().layout, id, width, &drawn, &widths, self.win.get_table_w());
        self.st.borrow_mut().layout = next;
        if done {
            crate::columns::save(&app::shared().data_dir, &self.st.borrow().layout);
        }
        self.fit_columns();
    }

    /// A header dragged to `x` in the table: a line shows where the column would go; let go, it goes there.
    fn drag_column(&self, id: &str, x: f32, done: bool) {
        let cols: Vec<crate::TCol> = self.win.get_cols().iter().collect();
        let (mut at, mut edge) = (cols.len(), cols.iter().map(|c| c.width).sum::<f32>());
        let mut left = if app::lang().rtl() { (self.win.get_table_w() - edge).max(0.0) } else { 0.0 };
        edge += left;
        for (i, c) in cols.iter().enumerate() {
            if x < left + c.width / 2.0 {
                (at, edge) = (i, left);
                break;
            }
            left += c.width;
        }
        self.win.set_drop_x(if done { -1.0 } else { edge });
        if !done {
            return;
        }
        // Drawn right to left, the column after this place in reading order is the one on its left.
        let before = if app::lang().rtl() { at.checked_sub(1) } else { Some(at) }.and_then(|i| cols.get(i)).map(|c| c.id.to_string());
        if before.as_deref() == Some(id) {
            return;
        }
        let next = {
            let l = &self.st.borrow().layout;
            // At the drawn columns' end: after the last of them, not after the hidden ones.
            let last = self.drawn_widths().0.last().copied().unwrap_or("name");
            let before = before.or_else(|| l.order.iter().skip_while(|c| *c != last).nth(1).cloned());
            if last == id && before.is_none() { l.clone() } else { crate::columns::moved(l, id, before.as_deref()) }
        };
        if next != self.st.borrow().layout {
            self.st.borrow_mut().layout = next;
            self.layout_changed();
        }
    }

    /// Auto-size columns (`autoSizeAll`): each shown column but the name fitted to its title and its first
    /// 2000 values in the list's order; or `only` that one (a double click on its edge).
    fn auto_size(&self, only: Option<&str>) {
        let t = app::lang();
        let next = {
            let st = self.st.borrow();
            let names = self.names(&st);
            let (queues, categories) = &names;
            let rows: Vec<&DownloadSummary> = st.visible.iter().filter_map(|id| st.downloads.get(id)).collect();
            let value = |c: &crate::columns::ColDef, i: usize| -> Option<f32> {
                let d = rows.get(i)?;
                let text = if is_rich(c.id) {
                    let row = self.row_of(&st, d, &names);
                    match c.id {
                        "progress" => row.pct.to_string(),
                        "status" => row.status.to_string(),
                        // sourceText: the long health ("Source answered"), as the reference measures it
                        "source" => {
                            let src = model::source_view(d, &t);
                            if src.alone && !src.long.is_empty() {
                                src.long
                            } else if src.long.is_empty() {
                                src.name
                            } else {
                                format!("{} · {}", src.name, src.long)
                            }
                        }
                        _ => row.name.to_string(),
                    }
                } else {
                    let cx = crate::columns::Ctx { t: &t, queues: &queues, categories: &categories, live: st.live.get(&d.id.0) };
                    crate::columns::text(d, c.id, &cx)
                };
                Some(self.measure(&text, false))
            };
            crate::columns::auto_sized(&st.layout, only, &|c| self.measure(&t.s(c.title), false), &value)
        };
        let next = match only {
            // what the table holds, as when it is dragged
            Some(id) => {
                let (drawn, widths) = self.drawn_widths();
                let want = next.widths.get(id).copied().unwrap_or(0.0);
                crate::columns::resized(&self.st.borrow().layout, id, want, &drawn, &widths, self.win.get_table_w())
            }
            None => next,
        };
        self.st.borrow_mut().layout = next;
        self.layout_changed();
    }

    fn is_category(&self, id: &str) -> bool {
        self.st.borrow().snap.as_ref().is_some_and(|s| s.categories.iter().any(|c| c.id == id))
    }

    pub fn command(self: &Rc<Self>, id: &str) {
        let sel = self.selected_summaries();
        let core = app::core();
        match id {
            // a link the clipboard monitor offered a moment ago (GUI-119), else the clipboard's own (W2)
            "add" => crate::windows::open_add_pasted(crate::clipboard::take_recent()),
            "batch" => crate::windows::open_batch(),
            "resume" => {
                // round 97 (G1): a queued download is started (the Core's resume refuses it)
                for d in sel.into_iter().filter(|d| model::status_of(d, None).can_resume()) {
                    crate::pausing::resume(d.id.0, d.state);
                }
            }
            "pause" => {
                // shown as Pausing at once: on a slow disk the Core's pause takes seconds
                for d in sel.into_iter().filter(|d| model::status_of(d, None).can_pause()) {
                    crate::pausing::pause(d.id.0);
                }
            }
            // round 97 (G8): only what can be cancelled, asked about and counted (a
            // completed or seeding one in the selection was refused with a warning)
            "cancel" if !self.confirmed.get() => {
                let sel = cancel_targets(sel);
                if !sel.is_empty() {
                    self.confirm_and("cancel", sel);
                }
            }
            "cancel" => {
                for d in cancel_targets(sel) {
                    let c = core.clone();
                    app::run("cancel", async move { c.cancel(d.id).await });
                }
            }
            "pauseAll" => crate::pausing::pause_all(self.running_ids()),
            "resumeAll" => app::run("resume all", async move { core.resume_all().await.map(|_| ()) }),
            "removeCompleted" if !self.confirmed.get() => self.confirm_and("removeCompleted", sel),
            "removeCompleted" => app::run("clear completed", async move { core.remove_completed().await.map(|_| ()) }),
            "remove" if !self.confirmed.get() && sel.iter().any(|d| d.state != DownloadState::Completed && d.torrent.is_none() && d.downloaded_bytes > 0) => self.confirm_and("remove", sel),
            "remove" => {
                for d in sel {
                    let c = core.clone();
                    app::run("remove", async move { c.remove(d.id, false).await });
                }
            }
            "open" => {
                if let Some(d) = sel.first() {
                    crate::shellops::open_download(d.id.0);
                }
            }
            "openFolder" => {
                if let Some(d) = sel.first() {
                    crate::shellops::show_in_folder(&d.destination);
                }
            }
            "openDownloadFolder" => {
                if let Some(s) = &self.st.borrow().snap {
                    crate::shellops::open_folder(&s.default_download_dir);
                }
            }
            "copyUrl" | "copyPath" => {
                // round 98 (M5): every selected download's, one a line, and a word that it was done (only the
                // first one's was copied, of a menu entry that said "(2 of 3)", and nothing said so)
                let lines = copied_lines(id, &sel);
                // Linux: the clipboard watcher does not offer VoltGet's own copy back (clipwatch_linux.rs)
                crate::clipboard::note_own_copy(&lines.join("\r\n"));
                if !lines.is_empty() && crate::shellops::copy_text(&lines.join("\r\n")) {
                    let key = if id == "copyUrl" { "toast.copiedUrl" } else { "toast.copiedPath" };
                    crate::windows::in_app_toast(app::lang().t(key, &[("count", lines.len().into())]), String::new(), crate::notice::NoticeKind::Success, None, |_| {});
                }
            }
            "showProgress" => {
                if let Some(d) = sel.first() {
                    crate::windows::show_progress(d.id.0);
                }
            }
            "selectAll" => {
                {
                    let mut st = self.st.borrow_mut();
                    let v = st.visible.clone();
                    st.selected = v.into_iter().collect();
                }
                self.rebuild();
            }
            "find" => self.win.invoke_focus_search(),
            "refresh" => self.reload(),
            "exit" => crate::windows::exit_requested(),
            // round 97 (G2): the same stored preferences as the View menu's ticks
            "toggleToolbar" => crate::windows::set_pref("showToolbar", (!app::pref_bool("showToolbar", true)).into()),
            "toggleInspector" => crate::windows::set_pref("showInspector", (!app::pref_bool("showInspector", true)).into()),
            "toggleStatusbar" => crate::windows::set_pref("showStatusBar", (!app::pref_bool("showStatusBar", true)).into()),
            "densityCompact" => {
                let compact = app::pref_str("density").as_deref() == Some("compact");
                self.set_pref("density", (if compact { "normal" } else { "compact" }).into());
            }
            "themeSystem" => self.set_pref("theme", "system".into()),
            "themeLight" => self.set_pref("theme", "light".into()),
            "themeDark" => self.set_pref("theme", "dark".into()),
            "retryNow" => {
                for d in sel.into_iter().filter(|d| crate::commands::allows(d, "retryNow")) {
                    let c = core.clone();
                    app::run("retry now", async move { c.retry_now(d.id).await });
                }
            }
            "redownload" => {
                if let Some(d) = sel.into_iter().next() {
                    app::run("download again", async move { core.download_again(d.id).await.map(|_| ()) });
                }
            }
            "stopKeep" | "rescan" | "cancelScan" | "extract" | "stopExtract" | "seed" | "stopSeeding" | "recheck" | "moveTop" | "moveBottom" | "useMetered" => {
                let cmd = id.to_string();
                for d in sel.into_iter().filter(|d| match cmd.as_str() {
                    "moveTop" | "moveBottom" => crate::commands::allows(d, "queueOrder"),
                    "useMetered" => d.metered_available,
                    c => crate::commands::allows(d, c),
                }) {
                    let c = core.clone();
                    let cmd = cmd.clone();
                    let id = d.id;
                    app::run("download command", async move {
                        match cmd.as_str() {
                            "stopKeep" => c.stop_capture(id).await,
                            "rescan" => c.rescan(id).await,
                            "cancelScan" => c.cancel_scan(id).await,
                            "extract" => c.start_extraction(id, None).await,
                            "stopExtract" => c.cancel_extraction(id).await,
                            "seed" => c.seed_torrent(id).await,
                            "stopSeeding" => c.stop_seeding(id).await,
                            "recheck" => c.recheck_torrent(id).await,
                            "moveTop" => c.move_download(id, 0).await,
                            "moveBottom" => c.move_download(id, usize::MAX).await,
                            _ => c.set_download_metered(id, true).await,
                        }
                    });
                }
            }
            "removeDelete" | "cancelAll" if !self.confirmed.get() => self.confirm_and(id, sel),
            "removeDelete" => {
                for d in sel {
                    let c = core.clone();
                    app::run("remove and delete", async move { c.remove(d.id, true).await });
                }
            }
            "cancelAll" => self.cancel_running(None),
            "importUrls" => {
                crate::aside::pick(self.win.window(), rfd::FileDialog::new().add_filter("Text", &["txt", "lst", "csv"]), crate::aside::Ask::File, crate::windows::dropped);
            }
            "exportUrls" => {
                let urls: Vec<String> = self.st.borrow().downloads.values().filter(|d| crate::commands::has_source_url(d)).map(|d| d.url.clone()).collect();
                crate::aside::pick(self.win.window(), rfd::FileDialog::new().set_file_name("voltget-links.txt"), crate::aside::Ask::Save, move |p| {
                    // round 97 (G10): said either way (useCommands.ts), never dropped silently
                    crate::aside::run(move || export_links(&p, &urls), |done| match done {
                        Ok(n) => crate::windows::in_app_toast(app::lang().t("toast.exported", &[("count", n.into())]), String::new(), crate::notice::NoticeKind::Success, None, |_| {}),
                        Err(e) => crate::tools::command_failed(&e),
                    });
                });
            }
            // the short report, nothing private (help/support.ts); Export Diagnostics is the full bundle
            "supportInfo" => crate::support::copy(),
            "hideToolbar" => crate::windows::set_pref("showToolbar", false.into()),
            "shortcuts" => crate::tools::shortcuts(),
            "checkUpdates" => crate::tools::check_updates(),
            "exportDiagnostics" => crate::tools::export_diagnostics(),
            "preview" => {
                if let Some(d) = sel.first().filter(|d| crate::commands::enabled("preview", &[d], &[])) {
                    crate::tools::preview(d.id.0);
                }
            }
            "refreshAddress" => {
                if let Some(d) = sel.first().filter(|d| crate::commands::enabled("refreshAddress", &[d], &[])) {
                    crate::refresh::open(d);
                }
            }
            // E13: Export to › a destination: each selected completed file, the local copy kept; "Export started"
            // for what the Core took, each refusal said (useCommands.ts `exportTo`)
            x if x.starts_with('x') && x[1..].parse::<u32>().is_ok() => {
                let dst: u32 = x[1..].parse().unwrap_or(0);
                let ids: Vec<DownloadId> = sel.iter().filter(|d| d.state == DownloadState::Completed).map(|d| d.id).collect();
                if ids.is_empty() {
                    return;
                }
                app::spawn(
                    async move {
                        let mut out = Vec::with_capacity(ids.len());
                        for id in ids {
                            out.push(core.export_download(id, dst, false).await);
                        }
                        out
                    },
                    |results| {
                        let mut accepted = 0;
                        for r in results {
                            match r {
                                Ok(_) => accepted += 1,
                                Err(e) => crate::tools::command_failed(&crate::error::UiError::from(e)),
                            }
                        }
                        if accepted > 0 {
                            crate::windows::in_app_toast(app::lang().s("toast.exportStarted"), String::new(), crate::notice::NoticeKind::Success, None, |_| {});
                        }
                    },
                );
            }
            "customize" => {
                let items = self.st.borrow().toolbar.clone();
                let me = Rc::downgrade(self);
                crate::toolbar::open(&items, move |chosen| {
                    let Some(m) = me.upgrade() else { return };
                    crate::toolbar::save(&app::shared().data_dir, &chosen);
                    m.st.borrow_mut().toolbar = chosen;
                    m.refresh_chrome();
                });
            }
            "autosize" => self.auto_size(None),
            // round 97 (G3): Options › Layout's Reset Toolbar
            "resetToolbar" => {
                let items = crate::toolbar::default_items();
                crate::toolbar::save(&app::shared().data_dir, &items);
                self.st.borrow_mut().toolbar = items;
                self.refresh_chrome();
            }
            "resetColumns" => {
                // the columns only: how the list is sorted stays
                self.st.borrow_mut().layout = crate::columns::default_layout();
                self.layout_changed();
            }
            x if x.starts_with("col-") => {
                {
                    let mut st = self.st.borrow_mut();
                    st.layout = crate::columns::toggled(&st.layout, &x[4..]);
                }
                self.layout_changed();
            }
            "tags" => {
                // every tag in use is offered, the list's downloads in the order they were added
                let st = self.st.borrow();
                let mut all: Vec<&DownloadSummary> = st.downloads.values().collect();
                all.sort_by_key(|d| d.id.0);
                crate::tags::open(&self.win, &sel, &all);
            }
            "g-custom" => self.custom_limit(true),
            "l-custom" => self.custom_limit(false),
            x if x.starts_with("g-") && x != "g-custom" => {
                let bps = x[2..].parse::<u64>().ok().filter(|b| *b > 0);
                app::run("global limit", async move { core.set_global_limit(bps).await });
            }
            "sidebar" => crate::windows::set_pref("sidebarCollapsed", (!app::pref_bool("sidebarCollapsed", false)).into()),
            "toolbar" => crate::windows::set_pref("showToolbar", (!app::pref_bool("showToolbar", true)).into()),
            "inspector" => crate::windows::set_pref("showInspector", (!app::pref_bool("showInspector", true)).into()),
            "statusbar" => crate::windows::set_pref("showStatusBar", (!app::pref_bool("showStatusBar", true)).into()),
            "d-normal" | "d-compact" => crate::windows::set_pref("density", (if id == "d-compact" { "compact" } else { "normal" }).into()),
            x if x.starts_with("theme-") => crate::windows::set_pref("theme", x[6..].into()),
            x if x.starts_with("p-") => {
                if let Ok(p) = serde_json::from_value::<voltget_app_api::Priority>(serde_json::Value::String(x[2..].into())) {
                    for d in sel.into_iter().filter(|d| crate::commands::allows(d, "setPriority")) {
                        let c = core.clone();
                        app::run("priority", async move { c.set_download_priority(d.id, p).await });
                    }
                }
            }
            x if x.starts_with("l-") && x != "l-custom" => {
                let bps = x[2..].parse::<u64>().ok();
                for d in sel.into_iter().filter(|d| crate::commands::allows(d, "setLimit")) {
                    let c = core.clone();
                    app::run("download limit", async move { c.set_download_limit(d.id, bps).await });
                }
            }
            x if x.starts_with('q') && x[1..].parse::<u32>().is_ok() => {
                let q = voltget_app_api::QueueId(x[1..].parse().unwrap_or(0));
                for d in sel {
                    let c = core.clone();
                    let q = q.clone();
                    app::run("move to queue", async move { c.set_download_queue(d.id, q).await });
                }
            }
            x if x.starts_with('c') && x.len() > 1 && self.is_category(&x[1..]) => {
                let cat = x[1..].to_string();
                for d in sel {
                    let c = core.clone();
                    let cat = cat.clone();
                    app::run("category", async move { c.set_download_category(d.id, &cat).await });
                }
            }
            x if x.starts_with("done-") => {
                if let (Some(d), Ok(action)) = (sel.into_iter().next(), serde_json::from_value::<voltget_app_api::CompletionAction>(serde_json::json!({ "kind": &x[5..] }))) {
                    app::run("when done", async move { core.set_download_completion_action(d.id, action).await });
                }
            }
            x if x.starts_with("tt-") => crate::windows::open_tool(&format!("properties:{}", &x[3..]), sel.first().map(|d| d.id.0)),
            x if x.starts_with("help:") => crate::windows::open_tool(x, None),
            other => crate::windows::open_tool(other, sel.first().map(|d| d.id.0)),
        }
    }

    fn key(self: &Rc<Self>, text: &str, ctrl: bool, shift: bool, alt: bool) -> bool {
        // Slint's key text for the named keys
        let key = match text {
            "\u{7f}" => "Delete",
            "\n" => "Enter",
            "\u{f704}" => "F5",
            "\u{f703}" => "F1",
            "\u{1b}" => "Escape",
            k => k,
        };
        // Alt+the mnemonic letter opens that menu (MenuBar.tsx)
        if alt && !ctrl && key.chars().count() == 1 {
            let t = app::lang();
            let labels: Vec<String> = MENU_TITLES.iter().map(|k| t.s(k)).collect();
            if let Some(i) = crate::mnemonic::mnemonics(&labels).iter().position(|(k, _)| crate::mnemonic::matches(key, *k)) {
                self.win.invoke_open_bar(i as i32, true);
                return true;
            }
        }
        let cmd = crate::commands::for_key(key, ctrl, shift, alt, true, false).or_else(|| crate::commands::for_key(key, ctrl, shift, alt, false, false));
        match cmd {
            Some(c) => {
                if c == "togglePause" {
                    let sel = self.selected_summaries();
                    let refs: Vec<&DownloadSummary> = sel.iter().collect();
                    self.command(if refs.iter().any(|d| crate::commands::allows(d, "pause")) { "pause" } else { "resume" });
                } else if crate::commands::enabled(c, &self.selected_summaries().iter().collect::<Vec<_>>(), &[]) || crate::commands::def(c).sel == crate::commands::Sel::None {
                    self.command(c);
                }
                true
            }
            None if key == "Enter" => {
                let first = self.st.borrow().selected.iter().next().copied();
                if let Some(id) = first {
                    self.activate(id);
                }
                true
            }
            None => false,
        }
    }

    /// Remember the window's place for the next start (and for the WebView2 build).
    pub fn save_place(&self) {
        let w = self.win.window();
        let state = crate::window_state::WindowState::load(&app::shared().data_dir);
        let max = w.is_maximized();
        if !max && !w.is_minimized() {
            let p = w.position();
            let s = w.size();
            state.track_at(crate::window_state::Bounds { x: p.x, y: p.y, width: s.width, height: s.height, maximized: false }, w.scale_factor() as f64);
        }
        state.save(max);
    }

    /// Downloads running now (the exit question counts them).
    pub fn running_count(&self) -> usize {
        self.st.borrow().downloads.values().filter(|d| d.state.is_active()).count()
    }

    /// The downloads the Core runs now (probing, downloading, verifying).
    pub fn running_ids(&self) -> Vec<u64> {
        self.st.borrow().downloads.values().filter(|d| d.state.is_active()).map(|d| d.id.0).collect()
    }

    /// A Pause mark came or went (`crate::pausing`): a download stopping has
    /// no speed and no time left, never the last ones, frozen.
    pub fn pausing_changed(&self, ids: &[u64]) {
        {
            let mut st = self.st.borrow_mut();
            for id in ids {
                if crate::pausing::is_asked(*id) {
                    st.speeds.remove(id);
                    if let Some(d) = st.downloads.get_mut(id) {
                        d.speed_bps = 0;
                        d.eta_seconds = None;
                    }
                }
            }
        }
        self.rebuild();
    }

    /// One download shown in the whole list, selected (Add Download's Show
    /// Existing, round 98 A3).
    pub fn show_download(self: &Rc<Self>, id: u64) {
        self.nav("all");
        self.select(id, false, false);
    }

    /// Show one status of the whole list (a notice's "Show").
    pub fn nav_to(self: &Rc<Self>, status: &str) {
        self.nav(status);
    }

    /// For the harness and the tray: any download not done yet.
    pub fn has_unfinished(&self) -> bool {
        self.st.borrow().downloads.values().any(|d| !d.state.is_terminal())
    }

    pub fn download(&self, id: u64) -> Option<DownloadSummary> {
        self.st.borrow().downloads.get(&id).cloned()
    }

    /// An adapter's kind (`ethernet`, `wifi`, `mobile`, …) from the snapshot's
    /// adapter list, for a network an event names without one (a torrent's).
    pub fn interface_kind(&self, id: u32) -> Option<String> {
        self.st.borrow().snap.as_ref()?.interfaces.iter().find(|i| i.id == id).map(|i| i.kind.clone())
    }

    /// Whether downloads are scanned when they complete (Options › Privacy);
    /// `None` until the store has read the Core's settings.
    pub fn scanning_on(&self) -> Option<bool> {
        self.st.borrow().snap.as_ref().map(|s| s.settings.scan.enabled)
    }

    /// Categories (id, name), queues (id, name) and the default folder, for Add.
    pub fn snapshot_view(&self) -> Option<(Vec<(String, String)>, Vec<(voltget_app_api::QueueId, String)>, String)> {
        let st = self.st.borrow();
        let s = st.snap.as_ref()?;
        Some((
            s.categories.iter().map(|c| (c.id.clone(), self.category_name(&st, &c.id))).collect(),
            // queueLabel: the built-in queue under its name in the language
            s.queues
                .iter()
                .map(|q| (q.id.clone(), if q.id == voltget_app_api::QueueId::MAIN && q.name == "Main" { crate::app::lang().s("queue.main") } else { q.name.clone() }))
                .collect(),
            s.default_download_dir.clone(),
        ))
    }

    /// The rule a finished torrent of `category` follows (its category's own
    /// over the one for every torrent), and that category's name when it has one.
    pub fn seed_rule(&self, category: &str) -> Option<(voltget_app_api::SeedPolicy, Option<String>)> {
        let st = self.st.borrow();
        let s = st.snap.as_ref()?;
        let global = s.settings.seeding.clone();
        let own = s.categories.iter().find(|c| c.id == category).and_then(|c| c.torrent.as_ref().filter(|p| p.seed_mode.is_some()).map(|p| (p.seeding(global.clone()), self.category_name(&st, &c.id))));
        Some(match own {
            Some((p, name)) => (p, Some(name)),
            None => (global, None),
        })
    }

    pub fn snapshot_dir(&self) -> Option<String> {
        self.st.borrow().snap.as_ref().map(|s| s.default_download_dir.clone())
    }

    pub fn id_of(id: u64) -> DownloadId {
        DownloadId(id)
    }
}

/// The columns a row draws itself (icon, bar, source health); the rest are plain text cells.
fn is_rich(id: &str) -> bool {
    matches!(id, "name" | "progress" | "status" | "source")
}

fn bucket_id(b: Bucket) -> &'static str {
    match b {
        Bucket::Active => "active",
        Bucket::Queued => "queued",
        Bucket::Paused => "paused",
        Bucket::Completed => "completed",
        Bucket::Failed => "failed",
        Bucket::Seeding => "seeding",
    }
}

/// Round 97 (G4): whether a download in `bucket` shows under the sidebar's
/// `scope`. Completed also lists the seeding torrents its count includes (the
/// reference's `downloads.ts`: `f === 'completed' && bucket === 'seeding'`).
fn in_bucket(scope: &str, bucket: Bucket) -> bool {
    let b = bucket_id(bucket);
    b == scope || (scope == "completed" && b == "seeding")
}

/// Round 97 (G5): rows that left the view leave the selection too, so no
/// command acts on a download the user cannot see (the reference's
/// MainWindow.tsx). The anchor goes with its row.
fn prune_selection(selected: &mut BTreeSet<u64>, anchor: &mut Option<u64>, visible: &[u64]) {
    let shown: BTreeSet<u64> = visible.iter().copied().collect();
    selected.retain(|id| shown.contains(id));
    if anchor.is_some_and(|a| !shown.contains(&a)) {
        *anchor = None;
    }
}

/// Round 97 (G2): what the View menu shows, from the stored preferences (the
/// same defaults as the menu's ticks).
#[derive(Debug, PartialEq, Eq)]
struct ViewPrefs {
    sidebar: bool,
    toolbar: bool,
    inspector: bool,
    statusbar: bool,
}

fn view_prefs(p: &serde_json::Map<String, serde_json::Value>) -> ViewPrefs {
    let b = |k: &str, absent: bool| p.get(k).and_then(serde_json::Value::as_bool).unwrap_or(absent);
    ViewPrefs { sidebar: !b("sidebarCollapsed", false), toolbar: b("showToolbar", true), inspector: b("showInspector", true), statusbar: b("showStatusBar", true) }
}

/// Round 97 (G10): File › Export Links' file, one link a line; how many, or why not.
fn export_links(path: &std::path::Path, urls: &[String]) -> Result<usize, crate::error::UiError> {
    std::fs::write(path, urls.join("\r\n")).map(|_| urls.len()).map_err(|e| crate::error::UiError { kind: "io", message: e.to_string() })
}

/// Round 97 (G8): the downloads of a selection Cancel applies to.
fn cancel_targets(sel: Vec<DownloadSummary>) -> Vec<DownloadSummary> {
    sel.into_iter().filter(|d| model::status_of(d, None).can_cancel()).collect()
}

/// A-03: what a question about cancelling says. Cancel throws a live recording away; with one among what it would
/// cancel (`live`), the question says that it can be kept, and how.
fn cancel_body(body: String, live: bool, t: &crate::i18n::I18n) -> String {
    if !live {
        return body;
    }
    format!("{body} {}", t.t("confirm.cancel.keepLive", &[("action", t.s("progress.stopKeep").into())]))
}

/// "1.0.0" → "1.0", as the status bar shows it.
fn short_version(v: &str) -> String {
    let mut p = v.split('.');
    match (p.next(), p.next()) {
        (Some(a), Some(b)) => format!("{a}.{b}"),
        _ => v.to_string(),
    }
}

/// StatusBar.tsx: the running downloads' combined speed (each download's own
/// total, counted once), and the networks carrying bytes for them now, each
/// name once in the order first met. Only running downloads count.
fn traffic<'a>(running: impl Iterator<Item = (&'a DownloadSummary, Option<&'a crate::columns::Live>)>) -> (u64, Vec<String>) {
    let mut total = 0u64;
    let mut names: Vec<String> = Vec::new();
    for (d, live) in running {
        total = total.saturating_add(d.speed_bps);
        for (name, bps) in live.map(|l| l.links.as_slice()).unwrap_or_default() {
            if *bps > 0 && !names.contains(name) {
                names.push(name.clone());
            }
        }
    }
    (total, names)
}

/// `row` with `old`'s segment and cell models, filled in place with `row`'s
/// values (RC2 issue 11): the row then equals `old` unless a shown value
/// changed, and its bar and cells keep their items.
fn keep_models(old: &DlRow, mut row: DlRow) -> DlRow {
    if crate::modelsync::sync(&old.fills, row.fills.iter().collect()).is_none() {
        row.fills = old.fills.clone();
    }
    if crate::modelsync::sync(&old.cells, row.cells.iter().collect()).is_none() {
        row.cells = old.cells.clone();
    }
    row
}

/// The ids of the visible rows a drag from row index `from` to `to` spans
/// (round 94): both ends included, either end may lie past the list (a drag
/// that starts below the last row, or runs above the first); none when the
/// span misses every row.
pub(crate) fn span_ids(visible: &[u64], from: i32, to: i32) -> Vec<u64> {
    let (lo, hi) = (from.min(to), from.max(to));
    let n = visible.len() as i32;
    if n == 0 || hi < 0 || lo >= n {
        return Vec::new();
    }
    visible[lo.max(0) as usize..=hi.min(n - 1) as usize].to_vec()
}

/// Round 98 (M5): what Copy URL / Copy Path put on the clipboard, a line for
/// each selected download that has one (Copy URL: the ones with an address of
/// their own, as the entry's "(2 of 3)" counts them).
pub fn copied_lines(cmd: &str, sel: &[DownloadSummary]) -> Vec<String> {
    if cmd == "copyUrl" {
        sel.iter().filter(|d| crate::commands::has_source_url(d)).map(|d| d.url.clone()).collect()
    } else {
        sel.iter().map(|d| d.destination.clone()).filter(|p| !p.is_empty()).collect()
    }
}

/// Round 98 (M10): the downloads a question counted that still run.
pub fn still_running(asked: &[u64], now: &[u64]) -> Vec<u64> {
    asked.iter().copied().filter(|i| now.contains(i)).collect()
}

/// A menu's entries set in place when it has as many, so one that stays open
/// while columns are chosen keeps its rows, its place and the keyboard.
fn fill(now: &ModelRc<MenuEntry>, new: Vec<MenuEntry>, set: impl FnOnce(ModelRc<MenuEntry>)) {
    if now.row_count() != new.len() {
        return set(ModelRc::new(VecModel::from(new)));
    }
    for (i, e) in new.into_iter().enumerate() {
        if now.row_data(i).as_ref() != Some(&e) {
            now.set_row_data(i, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::columns::Live;

    fn dl97(id: u64, state: &str) -> DownloadSummary {
        serde_json::from_value(serde_json::json!({
            "id": id, "url": "https://example.com/f.bin", "file_name": "f.bin", "destination": "C:\\d\\f.bin",
            "state": state, "total_bytes": 100, "downloaded_bytes": 10, "speed_bps": 0, "eta_seconds": null,
            "created_at_unix": 0, "error": null,
        }))
        .expect("a download summary")
    }

    /// Round 97 (G4): the Completed view lists the seeding torrents its count includes.
    /// F01, F03: what stayed is said with why, one that may be deleted later
    /// first; a list that cannot be saved is said with the system's reason, and
    /// so are the torrents (A-12), with what that means for them.
    #[test]
    fn what_stayed_and_what_could_not_be_saved_are_said() {
        use voltget_app_api::dto::{FilesKept, KeptFile, KeptReason};
        let t = crate::i18n::I18n::new("en");
        let mut k = FilesKept {
            id: voltget_app_api::DownloadId(3),
            name: "pack".into(),
            folder: "D:\\d".into(),
            deleted: 2,
            kept: vec![KeptFile { path: "D:\\d\\a".into(), reason: KeptReason::Replaced }, KeptFile { path: "D:\\d\\b".into(), reason: KeptReason::InUse }],
            kept_total: 2,
            still_listed: true,
        };
        let s = super::files_kept(&k, &t);
        assert_eq!(s.text, format!("1 file was kept: {}", t.s("kept.inUse")), "not the one that stayed for another reason");
        assert_eq!((s.detail.as_str(), s.kind), ("D:\\d\\b", crate::notice::NoticeKind::Warn));
        k.kept = vec![KeptFile { path: "D:\\d".into(), reason: KeptReason::OtherFiles }];
        k.kept_total = 1;
        let s = super::files_kept(&k, &t);
        assert_eq!((s.text, s.kind), (t.s("kept.otherFiles").to_string(), crate::notice::NoticeKind::Info));
        let s = super::store_said(Some("disk full"), &t);
        assert!(s.text.starts_with(&t.s("store.failing")) && s.detail == "disk full");
        assert_eq!(super::store_said(None, &t).kind, crate::notice::NoticeKind::Success);
        let s = super::torrents_said(Some("disk full"), &t);
        assert_eq!((s.detail.as_str(), s.kind), ("disk full", crate::notice::NoticeKind::Warn));
        assert!(s.text.contains("Finished pieces are kept") && s.text.contains("checked again at the next start"), "{}", s.text);
        let s = super::torrents_said(None, &t);
        assert_eq!((s.text, s.kind), (t.s("store.torrentsSavedAgain"), crate::notice::NoticeKind::Success));
        // On a full drive both fail together: the one does not replace the other on the desktop.
        let ids = |why| (super::store_said(why, &t).id, super::torrents_said(why, &t).id);
        let (list, torrents) = ids(Some("disk full"));
        assert_ne!(list, torrents);
        assert_eq!(ids(None), (list, torrents), "each one's end takes the place of its own beginning");
    }

    /// A-12: said of a torrent that finished with something unconfirmed, with
    /// what; not of a whole one, nor of one that runs again.
    #[test]
    fn a_torrent_that_finished_unconfirmed_is_said_with_what_was_not() {
        let t = crate::i18n::I18n::new("en");
        let of = |state: &str, unconfirmed: Option<&str>| -> voltget_app_api::DownloadDetails {
            serde_json::from_value(serde_json::json!({
                "summary": dl97(4, state), "final_url": null, "content_type": null, "range_capable": true, "segmentation_note": null,
                "validator": null, "resumed_bytes": 0, "sha256": null, "per_interface": [], "multi_link_active": false, "multi_link_reason": null,
                "torrent": { "info_hash": "00", "files": [], "trackers": [], "total_bytes": 100, "piece_length": 1, "uploaded_bytes": 0, "unconfirmed": unconfirmed },
            }))
            .expect("details")
        };
        let s = super::unconfirmed_said(&of("completed", Some("the disk did not answer")), &t).expect("a notice");
        assert_eq!((s.detail.as_str(), s.kind), ("the disk did not answer", crate::notice::NoticeKind::Warn));
        assert!(s.text.contains("f.bin is finished"), "{}", s.text);
        assert_eq!(super::unconfirmed_said(&of("completed", None), &t), None);
        assert_eq!(super::unconfirmed_said(&of("downloading", Some("the disk did not answer")), &t), None);
    }

    #[test]
    fn the_completed_view_lists_what_its_count_counts() {
        assert!(in_bucket("completed", Bucket::Completed));
        assert!(in_bucket("completed", Bucket::Seeding));
        for b in ["active", "queued", "paused", "failed"] {
            assert!(!in_bucket(b, Bucket::Seeding), "{b}");
            assert!(!in_bucket(b, Bucket::Completed), "{b}");
        }
        assert!(in_bucket("active", Bucket::Active) && !in_bucket("active", Bucket::Queued));
        let src = include_str!("mainwin.rs").replace("\r\n", "\n");
        assert!(src.contains("Scope::Bucket(b) => in_bucket(*b, status.def().bucket),"));
    }

    /// Round 97 (G5): a filter, search or view change takes the rows it hides
    /// out of the selection, so Remove, Delete or Cancel never act on them.
    #[test]
    fn rows_the_view_hides_leave_the_selection() {
        let mut sel: BTreeSet<u64> = [1, 2, 5].into_iter().collect();
        let mut anchor = Some(1);
        prune_selection(&mut sel, &mut anchor, &[2, 3, 5]);
        assert_eq!(sel.into_iter().collect::<Vec<_>>(), vec![2, 5]);
        assert_eq!(anchor, None, "the anchor's row is hidden");
        let mut sel: BTreeSet<u64> = [3].into_iter().collect();
        let mut anchor = Some(3);
        prune_selection(&mut sel, &mut anchor, &[3]);
        assert_eq!((sel.len(), anchor), (1, Some(3)));
        let src = include_str!("mainwin.rs").replace("\r\n", "\n");
        let body = &src[src.find("    pub fn rebuild(&self) {").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        assert!(body.contains("prune_selection(&mut st.selected, &mut st.anchor, &visible);"), "{body}");
    }

    /// The list keeps the order it had: equal rows as they came, also when the order is turned round.
    #[test]
    fn sorting_by_a_key_made_once_keeps_the_same_order() {
        let rows = [(1, "b"), (2, "A"), (3, "a"), (4, "B"), (5, "a")];
        for desc in [false, true] {
            let mut want = rows.to_vec();
            want.sort_by(|a, b| {
                let o = a.1.to_lowercase().cmp(&b.1.to_lowercase());
                if desc { o.reverse() } else { o }
            });
            let mut got = rows.to_vec();
            sort_keyed(&mut got, desc, |r| r.1.to_lowercase(), Ord::cmp);
            assert_eq!(got, want);
        }
    }

    /// Round 97 (G12, seen on screen): the Source column of a running download
    /// read "Resolving..." to its end; the list's progress handler takes each
    /// event's source (`model::take_progress_source`, behaviour tested in
    /// progress.rs, which merges the same way).
    #[test]
    fn the_lists_source_follows_each_progress_event() {
        let src = include_str!("mainwin.rs");
        let at = src.find(["CoreEvent::", "DownloadProgress(p) => {"].concat().as_str()).expect("the progress handler");
        let body = &src[at..];
        let body = &body[..body.find("let after = model::status_of(d, None)").expect("its end")];
        assert!(body.contains(["model::take_progress_source", "(d, p);"].concat().as_str()), "{body}");
    }

    /// A-03: a recording that starts changes no state, so only its progress events say that a download is a live
    /// one; the list dropped that (`model::take_progress_capture`, behaviour tested in progress.rs, which merges
    /// the same way) and could never offer Stop and Keep. The command asks the Core for exactly that.
    #[test]
    fn the_list_knows_a_live_recording_and_can_stop_and_keep_it() {
        let src = include_str!("mainwin.rs").replace("\r\n", "\n");
        let at = src.find(["CoreEvent::", "DownloadProgress(p) => {"].concat().as_str()).expect("the progress handler");
        let body = &src[at..];
        let body = &body[..body.find("let after = model::status_of(d, None)").expect("its end")];
        assert!(body.contains(["model::take_progress_capture", "(d, p);"].concat().as_str()), "{body}");
        let command = &src[src.find("    pub fn command(self: &Rc<Self>, id: &str) {").expect("the commands")..];
        let command = &command[..command.find("\n    }\n").expect("their end")];
        assert!(command.contains(["\"stopKeep\" => c.", "stop_capture(id).await,"].concat().as_str()), "{command}");
    }

    /// A-03: Cancel and Cancel All of a live recording said "It cannot be resumed" and nothing of keeping it. In
    /// every language the question now names Stop and Keep, as the menus do; of anything else it says what it said.
    #[test]
    fn cancelling_a_live_recording_says_how_to_keep_it() {
        for lang in crate::i18n::SUPPORTED {
            let t = crate::i18n::I18n::new(lang);
            for key in ["confirm.cancel.body", "confirm.cancelAll.body"] {
                let body = t.t(key, &[("count", 1usize.into())]);
                assert_eq!(cancel_body(body.clone(), false, &t), body, "{lang} {key}");
                let live = cancel_body(body.clone(), true, &t);
                assert!(live.starts_with(&body) && live.contains(&t.s("progress.stopKeep")) && !live.contains("confirm.cancel."), "{lang} {key}: {live}");
            }
        }
        let recorded = |state: &str, end: serde_json::Value, segments: u32| {
            let mut d = dl97(1, state);
            d.capture = Some(serde_json::from_value(serde_json::json!({ "captured_secs": 12.5, "segments": segments, "end": end })).expect("a capture"));
            crate::commands::capturing(&d)
        };
        let recording = |state: &str, end: serde_json::Value| recorded(state, end, 3);
        assert!(recording("downloading", serde_json::Value::Null) && recording("paused", serde_json::Value::Null), "a paused one can go on and be kept");
        assert!(!recording("failed", "failed".into()) && !crate::commands::capturing(&dl97(1, "downloading")));
        assert!(!recorded("downloading", serde_json::Value::Null, 0), "nothing is recorded yet: Stop and Keep is not offered, so the question must not name it");
        let src = include_str!("mainwin.rs").replace("\r\n", "\n");
        let ask = &src[src.find("    fn confirm_and(self: &Rc<Self>, cmd: &str, sel: Vec<DownloadSummary>) {").unwrap()..];
        let ask = &ask[..ask.find("\n    }\n").unwrap()];
        for body in ["cancel_body(c(\"confirm.cancel.body\", n), live, &t)", "cancel_body(c(\"confirm.cancelAll.body\", running), live, &t)"] {
            assert!(ask.contains(body), "{body}");
        }
    }

    /// Round 97 (G2): View › Sidebar, Toolbar, Details pane and Status bar
    /// change the window, at start and on each change, as their ticks say.
    #[test]
    fn the_view_menus_ticks_are_what_the_window_shows() {
        let none = serde_json::Map::new();
        assert_eq!(view_prefs(&none), ViewPrefs { sidebar: true, toolbar: true, inspector: true, statusbar: true });
        let p = serde_json::json!({ "sidebarCollapsed": true, "showToolbar": false, "showInspector": false, "showStatusBar": false });
        assert_eq!(view_prefs(p.as_object().unwrap()), ViewPrefs { sidebar: false, toolbar: false, inspector: false, statusbar: false });
        let src = include_str!("mainwin.rs").replace("\r\n", "\n");
        let rs = &src[src.find("    fn refresh_static(&self) {").unwrap()..];
        assert!(rs[..rs.find("\n    }\n").unwrap()].contains("self.apply_view_prefs();"));
        let a = &src[src.find("    fn apply_view_prefs(&self) {").unwrap()..];
        let a = &a[..a.find("\n    }\n").unwrap()];
        for s in ["set_show_toolbar(v.toolbar)", "set_show_inspector(v.inspector)", "set_show_statusbar(v.statusbar)", "set_show_sidebar(v.sidebar)"] {
            assert!(a.contains(s), "{s}");
        }
        // the toolbar's own toggles go through the same stored preferences
        let flip = ["self.win.set_show_toolbar(", "!self.win.get_show_toolbar())"].concat();
        assert!(!src.contains(&flip));
        let ui = include_str!("../ui/main.slint").replace("\r\n", "\n");
        assert!(ui.contains("if root.show-sidebar: Rectangle {"));
    }

    /// Round 97 (G3, G11): Options › Layout's resets and Options › Updates'
    /// controls do what they say (they only toasted or logged).
    #[test]
    fn options_layout_resets_and_update_controls_act() {
        let src = include_str!("options/pages_general.rs").replace("\r\n", "\n");
        let arm = &src[src.find("\"resetColumns\" | \"resetToolbar\" => {").expect("one arm for both")..];
        let arm = &arm[..arm.find("\n        }\n").unwrap()];
        assert!(arm.contains("m.command(id);"), "{arm}");
        assert!(!src.contains("\"resetColumns\" => c.toast("));
        assert!(src.contains("\"updateCheck\" => crate::tools::check_updates(),"));
        assert!(src.contains("crate::updater::set_mode(mode);"));
        let me = include_str!("mainwin.rs").replace("\r\n", "\n");
        let rt = &me[me.find("            \"resetToolbar\" => {").expect("the main window resets its toolbar")..];
        let rt = &rt[..rt.find("\n            }\n").unwrap()];
        assert!(rt.contains("crate::toolbar::default_items()") && rt.contains("crate::toolbar::save("), "{rt}");
    }

    /// Round 97 (G7): links handed to a Batch window that shows its results
    /// start a new list there, as Add More does.
    #[test]
    fn links_handed_to_a_finished_batch_window_can_be_added() {
        let src = include_str!("batch.rs").replace("\r\n", "\n");
        let open = &src[src.find("pub fn open(urls: Vec<String>) {").unwrap()..];
        let open = &open[..open.find("\n}\n").unwrap()];
        let (before, _) = open.split_at(open.find("let cur = c.win.get_text()").unwrap());
        assert!(before.contains("if c.win.get_done() {\n                start_over(&c);"), "{before}");
        let so = &src[src.find("fn start_over(c: &Ctl) {").unwrap()..];
        let so = &so[..so.find("\n}\n").unwrap()];
        assert!(so.contains("set_done(false)") && so.contains("c.browser.borrow_mut().clear()"), "{so}");
    }

    /// Round 97 (G9): every literal key the windows' markup asks for exists in
    /// English (a missing one was read out as its raw key).
    #[test]
    fn every_key_the_markup_names_exists() {
        let en = crate::i18n::I18n::new("en");
        let files = [
            include_str!("../ui/main.slint"), include_str!("../ui/progress.slint"), include_str!("../ui/add.slint"), include_str!("../ui/batch.slint"),
            include_str!("../ui/options.slint"), include_str!("../ui/props.slint"), include_str!("../ui/help.slint"), include_str!("../ui/about.slint"),
            include_str!("../ui/browser.slint"), include_str!("../ui/torrent.slint"), include_str!("../ui/tray.slint"), include_str!("../ui/app.slint"),
            include_str!("../ui/widgets.slint"),
        ];
        let mut missing = Vec::new();
        let mut seen = 0;
        for f in files {
            for pre in ["I18n.t(\"", "I18n.tu(\"", "I18n.tn(\"", "I18n.t1(\"", "I18n.t2(\""] {
                for (i, _) in f.match_indices(pre) {
                    let rest = &f[i + pre.len()..];
                    let key = &rest[..rest.find('"').unwrap()];
                    seen += 1;
                    if !en.has(key) {
                        missing.push(key.to_string());
                    }
                }
            }
        }
        assert!(seen > 100, "{seen}");
        assert!(missing.is_empty(), "{missing:?}");
    }

    /// Round 97 (G10): Export Links says why it could not write.
    #[test]
    fn export_links_reports_a_failed_write() {
        let dir = std::env::temp_dir().join(format!("vg97-export-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let urls = vec!["https://a.example/1".to_string(), "https://b.example/2".to_string()];
        assert_eq!(export_links(&dir.join("links.txt"), &urls).expect("written"), 2);
        assert_eq!(std::fs::read_to_string(dir.join("links.txt")).unwrap(), "https://a.example/1\r\nhttps://b.example/2");
        let e = export_links(&dir.join("no-such-folder").join("links.txt"), &urls).expect_err("a missing folder");
        assert_eq!(e.kind, "io");
        let src = include_str!("mainwin.rs").replace("\r\n", "\n");
        assert!(!src.contains(&["let _ = std::fs::write(p, urls", ".join"].concat()));
    }

    /// Round 97 (G8): Cancel on a mixed selection acts on, and counts, only
    /// what can be cancelled.
    #[test]
    fn cancel_on_a_mixed_selection_takes_only_what_can_be_cancelled() {
        let sel = vec![dl97(1, "downloading"), dl97(2, "completed"), dl97(3, "paused"), dl97(4, "cancelled")];
        let ids: Vec<u64> = cancel_targets(sel).iter().map(|d| d.id.0).collect();
        assert_eq!(ids, vec![1, 3]);
        let src = include_str!("mainwin.rs").replace("\r\n", "\n");
        assert!(src.contains("let sel = cancel_targets(sel);") && src.contains("for d in cancel_targets(sel) {"));
    }

    #[test]
    fn a_progress_event_sets_a_row_only_when_a_shown_value_changed() {
        let row = |speed: &str, fill: f32| DlRow {
            speed: speed.into(),
            fills: ModelRc::new(VecModel::from(vec![1.0, fill])),
            cells: ModelRc::new(VecModel::from(vec![SharedString::from("a")])),
            ..Default::default()
        };
        let old = row("1.000 MB/s", 0.5);
        // the same values in new models: the row is the old one, nothing to set
        let same = keep_models(&old, row("1.000 MB/s", 0.5));
        assert!(same == old);
        // a new speed and a moved segment: set, with the old models filled in place
        let moved = keep_models(&old, row("2.000 MB/s", 0.75));
        assert!(moved != old);
        assert!(moved.fills == old.fills && moved.cells == old.cells);
        assert_eq!(old.fills.iter().collect::<Vec<f32>>(), vec![1.0, 0.75]);
    }

    #[test]
    fn the_status_bar_adds_the_downloads_and_names_each_carrying_network_once() {
        let mut a: DownloadSummary = serde_json::from_value(serde_json::json!({
            "id": 1, "url": "https://example.test/a", "file_name": "a", "destination": "C:\\d\\a", "state": "downloading", "total_bytes": null,
            "downloaded_bytes": 0, "speed_bps": 0, "eta_seconds": null, "created_at_unix": 0, "error": null
        }))
        .expect("a summary");
        a.speed_bps = 6_000_000;
        let mut b = a.clone();
        b.id = DownloadId(2);
        b.speed_bps = 2_000_000;
        let la = Live { connections: 4, links: vec![("Ethernet".into(), 4_000_000), ("Wi-Fi".into(), 2_000_000), ("Phone".into(), 0)] };
        let lb = Live { connections: 1, links: vec![("Wi-Fi".into(), 2_000_000)] };
        let (total, names) = traffic([(&a, Some(&la)), (&b, Some(&lb))].into_iter());
        // the downloads' own totals, never the per-network speeds added on top
        assert_eq!(total, 8_000_000);
        // a network at 0 B/s is not carrying; one shared by two downloads is named once
        assert_eq!(names, vec!["Ethernet".to_string(), "Wi-Fi".to_string()]);
        let (total, names) = traffic(std::iter::empty());
        assert_eq!((total, names.len()), (0, 0));
    }

    #[test]
    fn a_drag_selects_the_rows_it_spans_whichever_way_it_goes() {
        let v = [10, 11, 12, 13];
        assert_eq!(span_ids(&v, 1, 2), vec![11, 12]);
        assert_eq!(span_ids(&v, 2, 0), vec![10, 11, 12]);
        assert_eq!(span_ids(&v, 1, 1), vec![11]);
        // past the ends: only the rows inside
        assert_eq!(span_ids(&v, 2, 9), vec![12, 13]);
        assert_eq!(span_ids(&v, 1, -5), vec![10, 11]);
        // from under the last row, up over two rows
        assert_eq!(span_ids(&v, 4, 2), vec![12, 13]);
        // still under the last row, or an empty list: nothing
        assert!(span_ids(&v, 4, 4).is_empty());
        assert!(span_ids(&[], 0, 3).is_empty());
    }

    // ── round 98 ──

    /// M5: Copy URL / Copy Path took the first selected download only (and for Copy URL that could be the
    /// torrent the entry's "(2 of 3)" had left out). Every one's, a line each.
    #[test]
    fn copy_takes_every_selected_download() {
        let mut a = dl97(1, "completed");
        a.url = "https://a.example/one.zip".into();
        a.destination = "C:\\d\\one.zip".into();
        let mut m = dl97(2, "completed");
        m.url = "magnet:?xt=urn:btih:0123".into();
        m.destination = "C:\\d\\two".into();
        let mut b = dl97(3, "paused");
        b.url = "https://b.example/three.zip".into();
        b.destination = "C:\\d\\three.zip".into();
        let sel = [m, a, b];
        assert_eq!(copied_lines("copyUrl", &sel), ["https://a.example/one.zip", "https://b.example/three.zip"], "the two with an address of their own");
        assert_eq!(copied_lines("copyPath", &sel), ["C:\\d\\two", "C:\\d\\one.zip", "C:\\d\\three.zip"]);
        assert_eq!(copied_lines("copyUrl", &sel[..1]), Vec::<String>::new());
        let code = include_str!("mainwin.rs").replace("\r\n", "\n");
        let code = code.split("#[cfg(test)]").next().unwrap().to_string();
        assert!(code.contains("if !lines.is_empty() && crate::shellops::copy_text(&lines.join(\"\\r\\n\"))"), "said only when it was copied");
        for lang in ["en", "ar"] {
            let l = crate::i18n::I18n::new(lang);
            assert!(!l.t("toast.copiedUrl", &[("count", 2usize.into())]).contains("toast."), "{lang}");
            assert!(!l.t("toast.copiedPath", &[("count", 1usize.into())]).contains("toast."), "{lang}");
        }
    }

    /// M10: "Cancel 1 Download", confirmed after that download had finished and two others had started,
    /// cancelled those two. The confirmed Cancel All cancels the downloads the question counted.
    #[test]
    fn cancel_all_cancels_what_the_question_counted() {
        assert_eq!(still_running(&[1], &[2, 3]), Vec::<u64>::new(), "the one asked about has finished: nothing is cancelled");
        assert_eq!(still_running(&[1, 2], &[2, 3]), [2]);
        assert_eq!(still_running(&[1, 2], &[1, 2]), [1, 2]);
        let code = include_str!("mainwin.rs").replace("\r\n", "\n");
        let code = code.split("#[cfg(test)]").next().unwrap().to_string();
        assert!(code.contains("m.cancel_running(Some(&asked));"), "the answer carries the downloads the question counted");
    }
}
