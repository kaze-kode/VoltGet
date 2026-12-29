// SPDX-License-Identifier: AGPL-3.0-only
//! Options (windows/OptionsWindow.tsx and the panels): the pages in the same
//! groups and order, each built as rows (build.rs) from the Core's snapshot,
//! the stored preferences and what the page read for itself; a single
//! control applies at once, a form keeps what was typed until its own Save
//! (optionsModel.tsx), and a search finds a setting on any page (GUI-082).

pub mod build;
mod index;
mod pages_auto;
mod pages_automation;
mod pages_files;
mod pages_general;
mod pages_network;
mod pages_privacy;
mod pages_services;
mod pages_sources;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use serde_json::{Map, Value};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::app;
use crate::error::UiError;
use crate::frame::FrameSpec;
use crate::i18n::I18n as Lang;
use crate::{OptDialog, OptNav, OptRow, OptToast, OptionsWindow};
use build::Page;

/// OPTIONS_PAGES: (id, group, label, level 0 simple 1 advanced 2 expert)
pub const PAGES: &[(&str, &str, &str, u8)] = &[
    ("general", "general", "options.page.general", 0),
    ("notifications", "general", "options.page.notifications", 0),
    ("downloads", "files", "options.page.downloads", 0),
    ("categories", "files", "options.page.categories", 0),
    ("archives", "files", "options.page.archives", 0),
    ("connections", "network", "options.page.speed", 0),
    ("networks", "network", "options.page.networks", 1),
    ("proxy", "network", "options.page.proxy", 0),
    ("quotas", "network", "options.page.quotas", 1),
    ("browser", "sources", "options.page.browserClipboard", 0),
    ("torrents", "sources", "options.page.torrents", 0),
    ("media", "sources", "options.page.media", 1),
    ("cloud", "services", "options.page.cloud", 0),
    ("integrations", "services", "options.page.integrations", 1),
    ("providers", "services", "options.page.providers", 1),
    ("rules", "automation", "options.page.rules", 1),
    ("organization", "automation", "options.page.organization", 1),
    ("mcp", "automation", "options.page.mcp", 0),
    ("privacy", "privacy", "options.page.privacy", 0),
    ("data", "privacy", "options.page.data", 0),
];

/// Pages asked for by an older name: Interface and Advanced are part of General now, the Local API of MCP & CLI.
fn renamed(p: &str) -> &str {
    match p {
        "advanced" | "interface" => "general",
        "localApi" => "mcp",
        other => other,
    }
}

/// What the forms hold that is not saved, and what a page shows for a while.
#[derive(Default)]
pub struct St {
    /// A text box's typed value, by the box's id.
    pub drafts: HashMap<String, String>,
    /// A form's draft as a whole (a category, a quota, a rule…), by the form.
    pub forms: HashMap<String, Value>,
    /// A refused value's reason at its field (GUI-080), by the field.
    pub errors: HashMap<String, String>,
    /// `<details>` the user opened (or closed), by key: the open state.
    pub open: HashMap<String, bool>,
    /// Fields touched (a count that was left empty or wrong is said once it was).
    pub touched: HashSet<String>,
}

/// What a page is built from.
pub struct Cx<'a> {
    pub t: &'a Lang,
    pub snap: &'a Value,
    pub s: &'a Value,
    pub prefs: &'a Map<String, Value>,
    pub level: u8,
    pub data: &'a HashMap<&'static str, Value>,
    pub st: &'a St,
    pub busy: bool,
    pub page: &'a str,
}

impl Cx<'_> {
    pub fn pref_bool(&self, k: &str) -> bool {
        self.prefs.get(k).and_then(Value::as_bool).unwrap_or_else(|| default_pref(k).as_bool().unwrap_or(false))
    }
    pub fn pref_str(&self, k: &str) -> String {
        self.prefs.get(k).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| default_pref(k).as_str().unwrap_or("").to_string())
    }
    pub fn pref_i64(&self, k: &str) -> i64 {
        self.prefs.get(k).and_then(Value::as_i64).unwrap_or_else(|| default_pref(k).as_i64().unwrap_or(0))
    }
    pub fn pref_list(&self, k: &str) -> Vec<String> {
        self.prefs.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
    }
    /// A text box's value: what was typed, else what is saved.
    pub fn draft(&self, id: &str, saved: &str) -> String {
        self.st.drafts.get(id).cloned().unwrap_or_else(|| saved.to_string())
    }
    pub fn err(&self, id: &str) -> String {
        self.st.errors.get(id).cloned().unwrap_or_default()
    }
    pub fn form(&self, id: &str) -> Option<&Value> {
        self.st.forms.get(id)
    }
    pub fn data(&self, k: &str) -> Option<&Value> {
        self.data.get(k).filter(|v| !v.is_null())
    }
    /// `shows(prefs.detailLevel, level)`.
    pub fn shows(&self, level: u8) -> bool {
        self.level >= level
    }
    pub fn s(&self, k: &str) -> String {
        self.t.s(k)
    }
}

/// `DEFAULT_PREFS` (tauri/native.ts).
pub fn default_pref(k: &str) -> Value {
    match k {
        "theme" => "system".into(),
        "density" => "normal".into(),
        "closeAction" => "tray".into(),
        "minimizeToTray" => false.into(),
        "clipboardMonitor" => true.into(),
        "startMinimized" => true.into(),
        "notifications" | "notifyOnDone" | "notifyOnFail" | "notifyOnClipboard" | "notifyOnExtract" | "notifyOnExtractFail" | "notifyOnThreat" | "notifyOnScanFail" | "notifyOnUpdate" => true.into(),
        "quietHours" => false.into(),
        "quietFrom" => (22 * 60).into(),
        "quietTo" => (7 * 60).into(),
        "soundOnDone" => true.into(),
        "showProgressWindow" | "showCompletionWindow" => true.into(),
        "completionClose" => "stay".into(),
        "completionCloseSeconds" => 5.into(),
        "keepAwake" => true.into(),
        "wakeForSchedule" => false.into(),
        "detailLevel" => "advanced".into(),
        "language" => "system".into(),
        "clipboardExcludeHosts" | "clipboardExcludeExtensions" | "clipboardExcludePatterns" | "quickDownloadSites" => Value::Array(Vec::new()),
        _ => Value::Null,
    }
}

/// `readPrefs(raw)` (tauri/native.ts): what the windows see of the stored
/// preferences: only these keys, each only with a valid value (absent keys
/// read as `DEFAULT_PREFS`). Round 98 (O3): `quickDownloadSites` is among
/// them here. The reference never reads it back, so its list of sites that
/// download without asking always showed "None yet" and a site could not be
/// forgotten, while the bridge (bridge.rs `quick_sites`) went on starting
/// those sites' downloads at once.
pub fn read_prefs(raw: Map<String, Value>) -> Map<String, Value> {
    let mut p = Map::new();
    // the retired "green" theme was a dark theme; it stays dark
    let theme = match raw.get("theme").and_then(Value::as_str) {
        Some(v @ ("light" | "dark" | "system")) => Some(v),
        Some("green") => Some("dark"),
        _ => None,
    };
    if let Some(v) = theme {
        p.insert("theme".into(), v.into());
    }
    if let Some(v) = raw.get("language").filter(|v| v.is_string()) {
        p.insert("language".into(), v.clone());
    }
    for k in [
        "sidebarCollapsed", "showToolbar", "showStatusBar", "showInspector", "minimizeToTray", "soundOnDone", "showProgressWindow", "showCompletionWindow", "clipboardMonitor",
        "closeToTrayNoticeShown", "startMinimized", "notifications", "notifyOnDone", "notifyOnFail", "notifyOnClipboard", "notifyOnExtract", "notifyOnExtractFail", "notifyOnThreat",
        "notifyOnScanFail", "notifyOnUpdate", "quietHours", "keepAwake", "wakeForSchedule",
    ] {
        if let Some(v) = raw.get(k).filter(|v| v.is_boolean()) {
            p.insert(k.into(), v.clone());
        }
    }
    for k in ["quietFrom", "quietTo"] {
        if let Some(v) = raw.get(k).and_then(Value::as_i64).filter(|v| (0..24 * 60).contains(v)) {
            p.insert(k.into(), v.into());
        }
    }
    for k in ["clipboardExcludeHosts", "clipboardExcludeExtensions", "clipboardExcludePatterns", "quickDownloadSites"] {
        if let Some(a) = raw.get(k).and_then(Value::as_array) {
            p.insert(k.into(), Value::Array(a.iter().filter(|x| x.is_string()).take(64).cloned().collect()));
        }
    }
    let one_of = |k: &str, ok: &[&str]| raw.get(k).and_then(Value::as_str).filter(|v| ok.contains(v)).map(Value::from);
    for (k, ok) in [("completionClose", &["stay", "auto"][..]), ("density", &["compact", "normal"][..]), ("closeAction", &["exit", "tray"][..]), ("detailLevel", &["simple", "advanced", "expert"][..])] {
        if let Some(v) = one_of(k, ok) {
            p.insert(k.into(), v);
        }
    }
    if let Some(v) = raw.get("completionCloseSeconds").and_then(Value::as_i64).filter(|v| (3..=60).contains(v)) {
        p.insert("completionCloseSeconds".into(), v.into());
    }
    if let Some(v) = raw.get("browserCardSnoozedUntil").and_then(Value::as_i64).filter(|v| *v >= 0) {
        p.insert("browserCardSnoozedUntil".into(), v.into());
    }
    p
}

/// JSON reads as the panels read the contract's objects.
pub trait J {
    fn at(&self, k: &str) -> &Value;
    fn st(&self, k: &str) -> &str;
    fn bo(&self, k: &str) -> bool;
    fn un(&self, k: &str) -> Option<u64>;
    fn fl(&self, k: &str) -> Option<f64>;
    fn arr(&self, k: &str) -> &[Value];
}
static NULL: Value = Value::Null;
impl J for Value {
    fn at(&self, k: &str) -> &Value {
        if k.contains('/') { self.pointer(&format!("/{k}")).unwrap_or(&NULL) } else { self.get(k).unwrap_or(&NULL) }
    }
    fn st(&self, k: &str) -> &str {
        self.at(k).as_str().unwrap_or("")
    }
    fn bo(&self, k: &str) -> bool {
        self.at(k).as_bool().unwrap_or(false)
    }
    fn un(&self, k: &str) -> Option<u64> {
        self.at(k).as_u64()
    }
    fn fl(&self, k: &str) -> Option<f64> {
        self.at(k).as_f64()
    }
    fn arr(&self, k: &str) -> &[Value] {
        self.at(k).as_array().map(Vec::as_slice).unwrap_or(&[])
    }
}

/// A command's refusal, as `commandError` presents it: one sentence by kind.
pub fn command_error(t: &Lang, e: &UiError) -> String {
    let key = match e.kind {
        "unknown_download" => "error.command.unknownDownload",
        "invalid_transition" => "error.command.invalidTransition",
        "invalid_request" => "error.command.invalidRequest",
        "store" => "error.command.store",
        "engine" => "error.command.engine",
        "awaiting_confirmation" => "error.command.awaitingConfirmation",
        "missing_file" => "error.command.missingFile",
        "open" => "error.command.open",
        "io" => "error.command.io",
        "too_large" => "error.command.tooLarge",
        "window" => "error.command.window",
        "registration" => "error.command.registration",
        _ => "error.command.generic",
    };
    t.s(key)
}

pub fn io_error(e: impl std::fmt::Display) -> UiError {
    UiError { kind: "io", message: e.to_string() }
}

/// A contract object built as the panel builds it (JSON with the contract's
/// field names), as the typed input the Core takes.
pub fn from_json<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, UiError> {
    serde_json::from_value(v).map_err(|e| UiError { kind: "invalid_request", message: e.to_string() })
}

pub struct Ctl {
    pub win: OptionsWindow,
    pub page: RefCell<String>,
    /// A page asked for by name (Rules… from the menu) shows whatever the level.
    asked: RefCell<Option<String>>,
    pub snap: RefCell<Value>,
    pub data: RefCell<HashMap<&'static str, Value>>,
    pub st: RefCell<St>,
    rows: Rc<VecModel<OptRow>>,
    nav: Rc<VecModel<OptNav>>,
    ask_then: RefCell<Option<Box<dyn FnOnce(i32)>>>,
    toasts: Rc<VecModel<OptToast>>,
    toast_seq: Cell<i32>,
    /// A search result to open at: (page, section title, matched label).
    target: RefCell<Option<(String, String, Option<String>)>>,
    hit: RefCell<Option<String>>,
    /// A radio the arrows moved to: it takes the keyboard once the page shows it checked.
    focus_key: RefCell<Option<String>>,
    hit_timer: slint::Timer,
    polls: RefCell<Vec<slint::Timer>>,
    busy: Cell<u32>,
    hits: RefCell<Vec<index::Hit>>,
    /// Round 98 (O4): the text box being typed in that has not lost the keyboard yet. Its value is committed
    /// as leaving the box would, before the window closes or the page changes.
    editing: RefCell<Option<String>>,
    /// Close was asked for while that value was on its way to the Core: the window closes once it is taken,
    /// and stays, with the refusal said, when it is not.
    closing: Cell<bool>,
}

/// A preference was changed in another window: Options, when open, shows it.
pub fn prefs_changed() {
    if let Some(c) = OPEN.with(|o| o.borrow().clone()) {
        c.refresh();
    }
}

thread_local! {
    static OPEN: RefCell<Option<Rc<Ctl>>> = const { RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Tests: the detail level in place of the stored preference (the app's store is not started).
    static TEST_LEVEL: Cell<Option<u8>> = const { Cell::new(None) };
    /// Tests: what a control's event is handed to in place of the pages (they ask the Core, which tests
    /// have not started).
    #[allow(clippy::type_complexity)]
    static TEST_DISPATCH: RefCell<Option<Rc<dyn Fn(&Rc<Ctl>, &str, &str) -> bool>>> = const { RefCell::new(None) };
}

fn level() -> u8 {
    #[cfg(test)]
    if let Some(l) = TEST_LEVEL.with(|l| l.get()) {
        return l;
    }
    match app::pref_str("detailLevel").as_deref() {
        Some("simple") => 0,
        Some("expert") => 2,
        _ => 1,
    }
}

pub fn open(page: Option<&str>) {
    let page = page.map(renamed).filter(|p| PAGES.iter().any(|x| x.0 == *p)).map(str::to_string);
    if let Some(c) = OPEN.with(|o| o.borrow().clone()) {
        if let Some(p) = page {
            *c.asked.borrow_mut() = Some(p.clone());
            c.go(&p, None);
        }
        let _ = c.win.show();
        crate::windows::bring_forward(c.win.window());
        return;
    }
    let c = Ctl::new(page);
    let me = Rc::downgrade(&c);
    let with = move |f: &dyn Fn(&Rc<Ctl>)| {
        if let Some(c) = me.upgrade() {
            f(&c);
        }
    };
    let w = with.clone();
    c.win.on_page(move |p| {
        w(&|c| {
            c.go(&p, None);
            // as a click on the WebView2 page list leaves no control of the new page focused;
            // else a control updated in place can come up with the keyboard focus and its ring
            let win = c.win.as_weak();
            slint::Timer::single_shot(Duration::from_millis(0), move || {
                if let Some(win) = win.upgrade() {
                    win.invoke_focus_window();
                }
            });
        })
    });
    let w = with.clone();
    c.win.on_act(move |id, v| w(&|c| c.act(&id, &v)));
    let w = with.clone();
    c.win.on_searched(move |q| w(&|c| c.search(&q)));
    let w = with.clone();
    c.win.on_search_key(move |k| {
        let done = Cell::new(false);
        w(&|c| done.set(c.search_key(&k)));
        done.get()
    });
    let w = with.clone();
    c.win.on_nav_key(move |k| {
        let done = Cell::new(false);
        w(&|c| done.set(c.nav_key(&k)));
        done.get()
    });
    let w = with.clone();
    c.win.on_dialog_answer(move |i| w(&|c| c.answer(i)));
    let w = with.clone();
    c.win.on_retry(move || w(&|c| c.reload()));
    c.win.on_close_request(close);
    c.win.window().on_close_requested(|| {
        close();
        // closed by close_now(), or kept while the guard asks
        slint::CloseRequestResponse::KeepWindowShown
    });
    let w = c.win.as_weak();
    c.win.on_minimize(move || {
        if let Some(w) = w.upgrade() {
            w.window().set_minimized(true);
        }
    });
    let w = c.win.as_weak();
    c.win.on_toggle_maximize(move || {
        if let Some(w) = w.upgrade() {
            let m = w.window().is_maximized();
            w.window().set_maximized(!m);
        }
    });
    if let Some(m) = crate::windows::main() {
        crate::windows::center_on(c.win.window(), m.win.window(), (736.0, 554.0));
    }
    let _ = c.win.show();
    let w = c.win.as_weak();
    crate::frame::attach(&c.win, FrameSpec { caption: 34.0, buttons: 3, max_index: Some(1), resizable: true, start_hole: 0.0 }, app::dark(), move |s| {
        if let Some(w) = w.upgrade() {
            w.set_inactive(!s.active);
            w.set_is_max(s.maximized);
            w.set_max_hot(s.max_hot);
            w.set_max_down(s.max_down);
        }
    });
    OPEN.with(|o| *o.borrow_mut() = Some(c.clone()));
    let p = c.page.borrow().clone();
    let asked_focus = c.win.get_row_focus_req();
    c.enter(&p);
    c.reload();
    // Frame.tsx: a new window's keyboard goes to its first field, here the search box, unless a deep link
    // gave it to its control
    if c.win.get_row_focus_req() == asked_focus {
        let win = c.win.as_weak();
        slint::Timer::single_shot(Duration::from_millis(0), move || {
            if let Some(win) = win.upgrade() {
                win.invoke_focus_search();
            }
        });
    }
}

/// Close, unless a form holds unsaved input and the user keeps it (useCloseGuard).
fn close() {
    let Some(c) = OPEN.with(|o| o.borrow().clone()) else { return };
    if c.win.get_dialog().shown {
        return;
    }
    // round 98 (O4): the box being typed in commits first, as leaving it would. When that sends its value to
    // the Core, the window waits for the answer (`settled`): taken, it closes; refused, it stays and says why
    let busy = c.busy.get();
    c.commit_editing();
    if c.busy.get() > busy {
        c.closing.set(true);
        return;
    }
    if c.dirty() {
        let t = app::lang();
        c.ask(
            Ask { title: t.s("draft.discardTitle"), body: t.s("draft.discardBody"), tone: 1, buttons: vec![(t.s("draft.keep"), 0), (t.s("draft.discard"), 3)], cancel: 0, ..Default::default() },
            Box::new(|i| {
                if i == 1 {
                    close_now();
                }
            }),
        );
        return;
    }
    close_now();
}

fn close_now() {
    if let Some(c) = OPEN.with(|o| o.borrow_mut().take()) {
        c.polls.borrow_mut().clear();
        let _ = c.win.hide();
    }
}

pub fn refresh_look() {
    if let Some(c) = OPEN.with(|o| o.borrow().clone()) {
        crate::globals!(c.win);
        c.refresh();
    }
}

/// Whether Options is open.
pub fn is_open() -> bool {
    OPEN.with(|o| o.borrow().is_some())
}

/// The updater moved: when it last looked, and its choice, as they are now.
pub fn on_update(s: &voltget_app_api::update::UpdateStatus) {
    let Some(c) = OPEN.with(|o| o.borrow().clone()) else { return };
    let rec = serde_json::json!({ "mode": s.mode, "last_check_unix": s.last_checked_unix });
    if c.data.borrow_mut().insert("updater", rec.clone()) != Some(rec) {
        c.refresh();
    }
}

/// Configuration changed elsewhere: read it again.
pub fn on_config_changed() {
    if let Some(c) = OPEN.with(|o| o.borrow().clone()) {
        c.reload();
    }
}

impl Ctl {
    /// The window and what it holds, before anything is wired or shown.
    fn new(page: Option<String>) -> Rc<Ctl> {
        let win = OptionsWindow::new().expect("the Options window");
        crate::globals!(win);
        win.global::<crate::OptGrid>().on_fr_unit(|ctls, free| build::fr_unit(ctls.iter().map(|c| (c.fr, c.min_w)), free));
        let rows = Rc::new(VecModel::default());
        let nav = Rc::new(VecModel::default());
        let toasts = Rc::new(VecModel::default());
        win.set_rows(ModelRc::from(rows.clone()));
        win.set_nav(ModelRc::from(nav.clone()));
        win.set_toasts(ModelRc::from(toasts.clone()));
        Rc::new(Ctl {
            win,
            page: RefCell::new(page.clone().unwrap_or_else(|| "general".into())),
            asked: RefCell::new(page),
            snap: RefCell::new(Value::Null),
            data: RefCell::default(),
            st: RefCell::default(),
            rows,
            nav,
            ask_then: RefCell::new(None),
            toasts,
            toast_seq: Cell::new(0),
            target: RefCell::new(None),
            hit: RefCell::new(None),
            focus_key: RefCell::new(None),
            hit_timer: slint::Timer::default(),
            polls: RefCell::new(Vec::new()),
            busy: Cell::new(0),
            hits: RefCell::new(Vec::new()),
            editing: RefCell::new(None),
            closing: Cell::new(false),
        })
    }

    /// Round 98 (O4): the box being typed in commits as it would on losing the keyboard. In the reference a
    /// press on Close, on the X or on a page's name moves the focus first, so the box's `onBlur` has run
    /// before the window goes or the page changes. Here a button takes no focus, and Slint reports a lost
    /// focus only after the event that caused it: by then the controller is gone, or the page's drafts are,
    /// and what was typed (a port, a quiet hour, a list of exclusions, a limit) was lost without a word.
    fn commit_editing(self: &Rc<Self>) {
        let Some(id) = self.editing.borrow_mut().take() else { return };
        let typed = self.st.borrow().drafts.get(&id).cloned();
        if let Some(text) = typed {
            dispatch(self, &id, &format!("blur:{text}"));
        }
    }

    /// A command finished. A close that waited for the value being typed (`close`) goes on once nothing is
    /// running and nothing was refused; a refusal keeps the window, its reason at the field or in the toast.
    fn settled(self: &Rc<Self>, ok: bool) {
        if !self.closing.get() {
            return;
        }
        if !ok {
            self.closing.set(false);
        } else if self.busy.get() == 0 {
            self.closing.set(false);
            close();
        }
    }

    /// The pages shown at this level, and the one asked for by name.
    fn pages(&self) -> Vec<&'static (&'static str, &'static str, &'static str, u8)> {
        let lv = level();
        let asked = self.asked.borrow().clone();
        PAGES.iter().filter(|p| p.3 <= lv || asked.as_deref() == Some(p.0)).collect()
    }

    /// The page shown: the one chosen, else (a level change hid it) the first.
    pub fn current(&self) -> String {
        let p = self.page.borrow().clone();
        let pages = self.pages();
        if pages.iter().any(|x| x.0 == p) { p } else { pages[0].0.to_string() }
    }

    /// Read the snapshot again, then show it.
    pub fn reload(self: &Rc<Self>) {
        let me = Rc::downgrade(self);
        app::spawn(async { app::core().snapshot().await }, move |s| {
            if let Some(c) = me.upgrade() {
                *c.snap.borrow_mut() = serde_json::to_value(&s).unwrap_or(Value::Null);
                c.refresh();
            }
        });
    }

    /// A page shown for the first time: what it reads for itself, and its polls.
    fn enter(self: &Rc<Self>, page: &str) {
        self.polls.borrow_mut().clear();
        {
            let mut st = self.st.borrow_mut();
            st.errors.clear();
            st.touched.clear();
        }
        let me = Rc::downgrade(self);
        let load = move || {
            if let Some(c) = me.upgrade() {
                c.load(&c.current());
            }
        };
        load();
        let every = match page {
            "quotas" => Some(2000),
            "torrents" => Some(3000),
            _ => None,
        };
        if let Some(ms) = every {
            let t = slint::Timer::default();
            t.start(slint::TimerMode::Repeated, Duration::from_millis(ms), load);
            self.polls.borrow_mut().push(t);
        }
    }

    /// What a page reads beside the snapshot (the panels' own effects).
    pub fn load(self: &Rc<Self>, page: &str) {
        let me = Rc::downgrade(self);
        let put = move |k: &'static str| -> Box<dyn FnOnce(Value)> {
            let me = me.clone();
            Box::new(move |v: Value| {
                if let Some(c) = me.upgrade() {
                    c.data.borrow_mut().insert(k, v);
                    c.refresh();
                }
            })
        };
        let core = app::core();
        match page {
            "general" => {
                pages_general::load(self, &put);
            }
            "connections" => {
                let c2 = core.clone();
                app::spawn(async move { serde_json::to_value(c2.volt_boost_memory()).unwrap_or_default() }, put("voltBoost"));
            }
            "quotas" => {
                app::spawn(async move { serde_json::to_value(core.quotas().await).unwrap_or_default() }, put("quotas"));
            }
            "browser" => pages_sources::load_browser(self, &put),
            "torrents" => pages_sources::load_torrents(self, &put),
            "media" => pages_sources::load_media(self, &put),
            "cloud" => pages_services::load_cloud(self, &put),
            "providers" => {
                app::spawn(async move { serde_json::to_value(core.providers().await).unwrap_or_default() }, put("providers"));
            }
            "rules" => pages_auto::load_rules(self, &put),
            "organization" => {
                app::spawn(async move { serde_json::to_value(core.organization().await).unwrap_or_default() }, put("organization"));
            }
            "privacy" => {
                app::spawn(async move { serde_json::to_value(core.site_logins().await).unwrap_or_default() }, put("siteLogins"));
            }
            "data" => {
                app::spawn(async move { serde_json::to_value(core.journal_stats().await).unwrap_or_default() }, put("journalStats"));
            }
            "mcp" => pages_automation::load(self, &put),
            _ => {}
        }
    }

    /// Show the page list and the page as they stand.
    pub fn refresh(self: &Rc<Self>) {
        let t = app::lang();
        self.refresh_nav(&t);
        let page = self.current();
        let snap = self.snap.borrow();
        let prefs = read_prefs(app::prefs());
        let data = self.data.borrow();
        let st = self.st.borrow();
        let s = snap.get("settings").unwrap_or(&NULL);
        let cx = Cx { t: &t, snap: &snap, s, prefs: &prefs, level: level(), data: &data, st: &st, busy: self.busy.get() > 0, page: &page };
        let mut p = Page::new();
        if !snap.is_null() {
            build_page(&mut p, &cx);
        }
        let mut reveal_at = None;
        if let Some(title) = self.hit.borrow().as_deref() {
            reveal_at = p.mark_hit(title);
        }
        // a search result opens at its section: the keyboard on the control
        // whose label matched, else its first control (OptionsWindow.tsx reveal)
        let target = self.target.borrow_mut().take();
        if let (Some(from), Some((_, _, label))) = (reveal_at, &target) {
            let end = p.sections.iter().find(|s| s.1 == from).map(|s| s.2).unwrap_or(p.rows.len());
            let by_label = label.as_deref().and_then(|l| (from..end).find(|&i| result_row(&p.rows[i]) && p.rows[i].text.starts_with(l)));
            if let Some(i) = by_label.or_else(|| (from..end).find(|&i| result_row(&p.rows[i]))) {
                p.rows[i].focus = true;
            }
        }
        let mut radio_focus = false;
        let wanted = self.focus_key.borrow().clone();
        if let Some(k) = wanted {
            if let Some(r) = p.rows.iter_mut().find(|r| r.kind == 3 && r.radio && r.key.as_str() == k && r.checked) {
                r.focus = true;
                radio_focus = true;
                *self.focus_key.borrow_mut() = None;
            }
        }
        drop((st, data, snap));
        let label = PAGES.iter().find(|x| x.0 == page).map(|x| t.s(x.2)).unwrap_or_default();
        self.win.set_page_label(label.into());
        let reveal = reveal_at.filter(|_| target.is_some()).map(|i| (i, p.rows[i].gap - if i > 0 && p.rows[i - 1].kind == 6 { 13.0 } else { 0.0 }));
        build::apply(&self.rows, p.rows);
        if radio_focus {
            self.win.set_row_focus_req(self.win.get_row_focus_req() + 1);
        }
        // scrollIntoView({ block: 'start' }): the section's top at the page's top
        if let Some((i, delta)) = reveal {
            self.win.set_reveal_delta(delta);
            self.win.set_reveal_row(i as i32);
            self.win.set_reveal_req(self.win.get_reveal_req() + 1);
            self.win.set_row_focus_req(self.win.get_row_focus_req() + 1);
        }
    }

    fn refresh_nav(&self, t: &Lang) {
        let q = self.win.get_search().to_string();
        let mut out = Vec::new();
        if !q.trim().is_empty() {
            let hits = self.hits.borrow();
            if hits.is_empty() {
                out.push(OptNav { kind: 3, label: t.s("options.searchNone").into(), ..Default::default() });
            }
            for (i, h) in hits.iter().enumerate() {
                let page = PAGES.iter().find(|p| p.0 == h.page).map(|p| t.s(p.2)).unwrap_or_default();
                let sub = match &h.label {
                    Some(_) => format!("{page} › {}", h.section),
                    None => page,
                };
                out.push(OptNav { kind: 2, id: i.to_string().into(), label: h.label.clone().unwrap_or_else(|| h.section.clone()).into(), sub: sub.into(), active: false });
            }
        } else {
            let pages = self.pages();
            let at = self.current();
            let mut group = "";
            for (id, g, label, _) in &pages {
                if *g != group {
                    group = g;
                    out.push(OptNav { kind: 1, label: t.s(&format!("options.group.{g}")).to_uppercase().into(), ..Default::default() });
                }
                out.push(OptNav { kind: 0, id: (*id).into(), label: t.s(label).into(), active: *id == at, ..Default::default() });
            }
            let hidden = PAGES.len() - pages.len();
            if hidden > 0 {
                out.push(OptNav { kind: 3, label: t.t("options.moreAtLevel", &[("count", hidden.into())]).into(), ..Default::default() });
                out.push(OptNav { kind: 4, id: "general".into(), label: t.s("options.general.detail").into(), ..Default::default() });
            }
        }
        // entries changed in place: a replaced list makes new rows, and a new row never sees the
        // focus request that follows a page change by the keyboard (the focus would be lost)
        if self.nav.row_count() == out.len() {
            for (j, e) in out.into_iter().enumerate() {
                if self.nav.row_data(j).as_ref() != Some(&e) {
                    self.nav.set_row_data(j, e);
                }
            }
        } else {
            self.nav.set_vec(out);
        }
    }

    /// Switch page (GUI-073: a page with unsaved input asks first).
    pub fn go(self: &Rc<Self>, next: &str, target: Option<(String, String, Option<String>)>) {
        // round 98 (O6): a question stands: the page under it stays (a second question would also take
        // the first one's answer away)
        if self.win.get_dialog().shown {
            return;
        }
        let cur = self.current();
        if next != cur {
            // round 98 (O4): what is being typed is committed before its page goes
            self.commit_editing();
        }
        if next != cur && self.dirty() {
            let t = app::lang();
            let next = next.to_string();
            self.ask(
                Ask { title: t.s("options.leaveTitle"), body: t.s("options.leaveBody"), tone: 1, buttons: vec![(t.s("draft.keep"), 0), (t.s("draft.discard"), 3)], cancel: 0, ..Default::default() },
                Box::new({
                    let me = Rc::downgrade(self);
                    move |i| {
                        if i == 1 {
                            if let Some(c) = me.upgrade() {
                                c.discard();
                                c.switch(&next, target);
                            }
                        }
                    }
                }),
            );
            return;
        }
        self.switch(next, target);
    }

    fn switch(self: &Rc<Self>, next: &str, target: Option<(String, String, Option<String>)>) {
        let changed = *self.page.borrow() != next;
        *self.page.borrow_mut() = next.to_string();
        if changed {
            self.discard();
            self.win.set_scroll(0.0);
            self.enter(next);
        }
        if let Some(tg) = target {
            self.unfold(&tg.1, tg.2.as_deref());
            *self.hit.borrow_mut() = Some(tg.1.clone());
            *self.target.borrow_mut() = Some(tg);
            let me = Rc::downgrade(self);
            self.hit_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(1600), move || {
                if let Some(c) = me.upgrade() {
                    *c.hit.borrow_mut() = None;
                    c.refresh();
                }
            });
        }
        self.refresh();
    }

    /// Round 98 (O10): a search result that a closed fold hides ("More settings" at the Simple level, the
    /// custom scanner's form) opens that fold, as the reference opens every `<details>` around the section
    /// it reveals (OptionsWindow.tsx). Before, the page opened at its top with nothing outlined and the
    /// keyboard nowhere. Each closed fold of the page is tried on its own; one that does not hold the
    /// result is left as it was.
    fn unfold(&self, section: &str, label: Option<&str>) {
        let (found, closed) = self.find_result(section, label);
        if found {
            return;
        }
        for key in closed {
            let before = self.st.borrow_mut().open.insert(key.clone(), true);
            if self.find_result(section, label).0 {
                return;
            }
            let mut st = self.st.borrow_mut();
            match before {
                Some(b) => st.open.insert(key, b),
                None => st.open.remove(&key),
            };
        }
    }

    /// Whether the page as it stands shows `section` (and, in it, a control named `label` when one matched),
    /// and the folds it shows closed.
    fn find_result(&self, section: &str, label: Option<&str>) -> (bool, Vec<String>) {
        let t = app::lang();
        let page = self.current();
        let snap = self.snap.borrow();
        if snap.is_null() {
            return (true, Vec::new());
        }
        let prefs = read_prefs(app::prefs());
        let data = self.data.borrow();
        let st = self.st.borrow();
        let s = snap.get("settings").unwrap_or(&NULL);
        let cx = Cx { t: &t, snap: &snap, s, prefs: &prefs, level: level(), data: &data, st: &st, busy: false, page: &page };
        let mut p = Page::new();
        build_page(&mut p, &cx);
        let closed: Vec<String> = p.rows.iter().filter(|r| r.kind == 11 && !r.open && !r.key.is_empty()).map(|r| r.key.to_string()).collect();
        let found = match p.mark_hit(section) {
            None => false,
            Some(from) => {
                let end = p.sections.iter().find(|s| s.1 == from).map(|s| s.2).unwrap_or(p.rows.len());
                label.map_or(true, |l| (from..end).any(|i| result_row(&p.rows[i]) && p.rows[i].text.starts_with(l)))
            }
        };
        (found, closed)
    }

    /// Whether a form on the page holds unsaved input (`useOptionsDraft`).
    fn dirty(&self) -> bool {
        let t = app::lang();
        let page = self.current();
        let snap = self.snap.borrow();
        let prefs = read_prefs(app::prefs());
        let data = self.data.borrow();
        let st = self.st.borrow();
        let s = snap.get("settings").unwrap_or(&NULL);
        let cx = Cx { t: &t, snap: &snap, s, prefs: &prefs, level: level(), data: &data, st: &st, busy: false, page: &page };
        match page.as_str() {
            "downloads" => pages_general::dirty(&cx),
            "categories" => pages_files::dirty(&cx),
            "connections" | "proxy" => pages_network::dirty(&cx),
            "torrents" => pages_sources::dirty(&cx),
            "privacy" => pages_privacy::dirty(&cx),
            _ => false,
        }
    }

    fn discard(&self) {
        let mut st = self.st.borrow_mut();
        st.drafts.clear();
        st.forms.clear();
        st.errors.clear();
    }

    // ── the search (GUI-082) ──

    fn search(self: &Rc<Self>, q: &str) {
        let t = app::lang();
        *self.hits.borrow_mut() = if q.trim().is_empty() { Vec::new() } else { index::search(q, &t) };
        self.refresh_nav(&t);
    }

    fn open_hit(self: &Rc<Self>, i: usize) {
        let Some(h) = self.hits.borrow().get(i).cloned() else { return };
        // a hit on a page above the detail level opens that page anyway, as a deep link does
        if !self.pages().iter().any(|p| p.0 == h.page) {
            *self.asked.borrow_mut() = Some(h.page.to_string());
        }
        self.win.set_search(SharedString::new());
        self.hits.borrow_mut().clear();
        self.go(h.page, Some((h.page.to_string(), h.section.clone(), h.label.clone())));
        self.win.set_row_focus_req(self.win.get_row_focus_req() + 1);
    }

    fn search_key(self: &Rc<Self>, k: &str) -> bool {
        match k {
            "escape" => {
                self.win.set_search(SharedString::new());
                self.search("");
                true
            }
            "enter" => {
                if !self.hits.borrow().is_empty() {
                    self.open_hit(0);
                }
                true
            }
            // ArrowDown: to the first result
            "down" if !self.hits.borrow().is_empty() => {
                self.focus_result(0);
                true
            }
            _ => false,
        }
    }

    fn focus_result(&self, i: usize) {
        let n = self.nav.row_count();
        for j in 0..n {
            let mut e = self.nav.row_data(j).unwrap();
            let want = e.kind == 2 && e.id.as_str() == i.to_string();
            if e.active != want {
                e.active = want;
                self.nav.set_row_data(j, e);
            }
        }
        self.win.set_nav_focus_req(self.win.get_nav_focus_req() + 1);
    }

    /// The page list's keys: the arrows move through every page (roving);
    /// in the results, up and down, and up from the first back to the box.
    fn nav_key(self: &Rc<Self>, k: &str) -> bool {
        let (down, up) = ("\u{F701}", "\u{F700}");
        if !self.win.get_search().is_empty() {
            let at = self.nav.iter().find(|e| e.kind == 2 && e.active).and_then(|e| e.id.parse::<i64>().ok()).unwrap_or(0);
            let n = self.hits.borrow().len() as i64;
            if k == down {
                self.focus_result((at + 1).min(n - 1).max(0) as usize);
            } else if k == up {
                if at == 0 {
                    self.win.invoke_focus_search();
                } else {
                    self.focus_result((at - 1) as usize);
                }
            } else {
                return false;
            }
            return true;
        }
        let pages = self.pages();
        let i = pages.iter().position(|p| p.0 == self.current()).unwrap_or(0) as i32;
        let n = pages.len() as i32;
        let home = "\u{F729}";
        let end = "\u{F72B}";
        let j = if k == down {
            (i + 1) % n
        } else if k == up {
            (i - 1 + n) % n
        } else if k == home {
            0
        } else if k == end {
            n - 1
        } else {
            return false;
        };
        let id = pages[j as usize].0.to_string();
        self.go(&id, None);
        self.win.set_nav_focus_req(self.win.get_nav_focus_req() + 1);
        true
    }

    // ── controls ──

    fn act(self: &Rc<Self>, id: &str, v: &str) {
        // round 98 (O6): a question holds the window: no control behind it acts
        if held_by_question(self.win.get_dialog().shown, v) {
            return;
        }
        // round 98 (O4): the box left is no longer the one being typed in
        if v.starts_with("blur:") && self.editing.borrow().as_deref() == Some(id) {
            *self.editing.borrow_mut() = None;
        }
        if id == "nav-more" {
            // "N more pages at a higher level — Experience level"
            let t = app::lang();
            self.go("general", Some(("general".into(), t.s("options.general.detail"), None)));
            return;
        }
        if let Some(i) = id.strip_prefix("hit:") {
            self.open_hit(i.parse().unwrap_or(0));
            return;
        }
        // the arrows in a radio group (`input[type=radio]`): the next or previous radio of its run,
        // round, is chosen and takes the keyboard
        if v == "radio:next" || v == "radio:prev" {
            let rows: Vec<OptRow> = self.rows.iter().collect();
            let Some(i) = rows.iter().position(|r| r.kind == 3 && r.radio && r.key.as_str() == id) else { return };
            let (mut a, mut b) = (i, i);
            while a > 0 && rows[a - 1].kind == 3 && rows[a - 1].radio {
                a -= 1;
            }
            while b + 1 < rows.len() && rows[b + 1].kind == 3 && rows[b + 1].radio {
                b += 1;
            }
            let group: Vec<&OptRow> = rows[a..=b].iter().filter(|r| r.enabled).collect();
            let Some(at) = group.iter().position(|r| r.key.as_str() == id) else { return };
            let n = group.len();
            let to = if v == "radio:next" { (at + 1) % n } else { (at + n - 1) % n };
            let key = group[to].key.to_string();
            self.act(&key, "pick");
            // asked for after the pick: a pick that refreshes the page itself (a preference) would take the request,
            // and the refresh below would clear its row's focus mark again in the same event, before the row's
            // `changed` handler could see it
            *self.focus_key.borrow_mut() = Some(key.clone());
            self.refresh();
            return;
        }
        // a text box's own events: what was typed is a draft until the form saves it
        if let Some(text) = v.strip_prefix("edit:") {
            *self.editing.borrow_mut() = Some(id.to_string());
            self.st.borrow_mut().errors.remove(id);
            self.st.borrow_mut().drafts.insert(id.to_string(), text.to_string());
            // what follows a typed value (a Save or Apply enabled, "unsaved", a test's result) shows at once,
            // as React renders it on each change; rows are diffed in place, so the box keeps the focus
            dispatch(self, id, v);
            self.refresh();
            return;
        }
        if !dispatch(self, id, v) {
            tracing::debug!(id, v, "options: nothing answers this control");
        }
    }

    // ── confirmations and toasts ──

    pub fn ask(self: &Rc<Self>, a: Ask, then: Box<dyn FnOnce(i32)>) {
        *self.ask_then.borrow_mut() = Some(then);
        self.win.set_dialog(OptDialog {
            shown: true,
            tone: a.tone,
            title: a.title.into(),
            body: a.body.into(),
            detail: a.detail.into(),
            buttons: build::strings(a.buttons.iter().map(|b| b.0.clone())),
            kinds: ModelRc::new(VecModel::from(a.buttons.iter().map(|b| b.1).collect::<Vec<_>>())),
            cancel: a.cancel,
        });
    }

    fn answer(self: &Rc<Self>, i: i32) {
        self.win.set_dialog(OptDialog::default());
        if let Some(f) = self.ask_then.borrow_mut().take() {
            f(i);
        }
    }

    /// `useToast`: at most four, 2.6 s (8 s for a warning).
    pub fn toast(self: &Rc<Self>, text: String, kind: i32) {
        let id = self.toast_seq.get() + 1;
        self.toast_seq.set(id);
        while self.toasts.row_count() >= 4 {
            self.toasts.remove(0);
        }
        self.toasts.push(OptToast { id, kind, text: text.into() });
        let me = Rc::downgrade(self);
        slint::Timer::single_shot(Duration::from_millis(if kind == 2 { 8000 } else { 2600 }), move || {
            if let Some(c) = me.upgrade() {
                if let Some(i) = c.toasts.iter().position(|t| t.id == id) {
                    c.toasts.remove(i);
                }
            }
        });
    }

    // ── running commands ──

    /// The system's file dialog over Options, off the UI thread
    /// ([`crate::aside::pick`]); `then` with what was picked while Options is
    /// still open.
    pub fn pick(self: &Rc<Self>, dialog: rfd::FileDialog, ask: crate::aside::Ask, then: impl FnOnce(&Rc<Ctl>, std::path::PathBuf) + 'static) {
        let me = Rc::downgrade(self);
        crate::aside::pick(self.win.window(), dialog, ask, move |p| {
            if let Some(c) = me.upgrade() {
                then(&c, p);
            }
        });
    }

    /// `useRun`: run on the Core's runtime with the page's controls busy;
    /// a refusal is a warning toast; the snapshot is read again either way.
    pub fn run<T: Send + 'static>(self: &Rc<Self>, fut: impl Future<Output = Result<T, UiError>> + Send + 'static, then: impl FnOnce(&Rc<Ctl>, T) + 'static) {
        self.busy.set(self.busy.get() + 1);
        self.refresh();
        let me = Rc::downgrade(self);
        app::spawn(fut, move |r| {
            let Some(c) = me.upgrade() else { return };
            c.busy.set(c.busy.get().saturating_sub(1));
            let ok = r.is_ok();
            match r {
                Ok(v) => then(&c, v),
                Err(e) => {
                    tracing::warn!(error = %e, "options command refused");
                    let t = app::lang();
                    c.toast(command_error(&t, &e), 2);
                }
            }
            c.reload();
            c.settled(ok);
        });
    }

    /// `useFieldRun`: a refusal is said at the field `field` and stays until it changes.
    pub fn field_run<T: Send + 'static>(self: &Rc<Self>, field: &str, fut: impl Future<Output = Result<T, UiError>> + Send + 'static, then: impl FnOnce(&Rc<Ctl>, Result<T, ()>) + 'static) {
        self.busy.set(self.busy.get() + 1);
        self.st.borrow_mut().errors.remove(field);
        self.refresh();
        let me = Rc::downgrade(self);
        let field = field.to_string();
        app::spawn(fut, move |r| {
            let Some(c) = me.upgrade() else { return };
            c.busy.set(c.busy.get().saturating_sub(1));
            let ok = r.is_ok();
            match r {
                Ok(v) => then(&c, Ok(v)),
                Err(e) => {
                    tracing::warn!(error = %e, field, "options value refused");
                    let t = app::lang();
                    c.st.borrow_mut().errors.insert(field, command_error(&t, &e));
                    then(&c, Err(()));
                }
            }
            c.reload();
            c.settled(ok);
        });
    }

    /// Change a stored preference (the shell's preference store).
    pub fn set_pref(self: &Rc<Self>, k: &str, v: Value) {
        crate::windows::set_pref(k, v);
        self.refresh();
    }
}

#[derive(Default)]
pub struct Ask {
    pub title: String,
    pub body: String,
    pub detail: String,
    /// 0 info, 1 warn, 2 danger.
    pub tone: i32,
    /// (label, Btn kind: 0 secondary, 1 primary, 3 danger).
    pub buttons: Vec<(String, i32)>,
    pub cancel: i32,
}

/// The page's rows, as its panel renders them.
fn build_page(p: &mut Page, cx: &Cx) {
    match cx.page {
        "general" => pages_general::general(p, cx),
        "notifications" => pages_general::notifications(p, cx),
        "downloads" => pages_general::downloads(p, cx),
        "categories" => pages_files::categories(p, cx),
        "archives" => pages_files::archives(p, cx),
        "connections" => pages_network::connections(p, cx),
        "networks" => pages_network::networks(p, cx),
        "proxy" => pages_network::proxy(p, cx),
        "quotas" => pages_network::quotas(p, cx),
        "browser" => pages_sources::browser(p, cx),
        "torrents" => pages_sources::torrents(p, cx),
        "media" => pages_sources::media(p, cx),
        "cloud" => pages_services::cloud(p, cx),
        "integrations" => pages_services::integrations(p, cx),
        "providers" => pages_services::providers(p, cx),
        "rules" => pages_auto::rules(p, cx),
        "organization" => pages_auto::organization(p, cx),
        "privacy" => pages_privacy::privacy(p, cx),
        "data" => pages_privacy::data(p, cx),
        "mcp" => pages_automation::page(p, cx),
        _ => {}
    }
}

/// Round 98 (O6): whether a control's event is dropped because a question is shown over the page. Tab could
/// walk out of the question to the controls under its backdrop, where Space ticked a box nobody could see and
/// Enter in the search box changed the page under the question. A box that lost the keyboard to the question
/// still commits what was typed in it: that is its own event, not an act behind the question.
fn held_by_question(shown: bool, v: &str) -> bool {
    shown && !v.starts_with("blur:")
}

/// A row a search result can put the keyboard on: a check row, a field, a line of controls, a fold.
fn result_row(r: &OptRow) -> bool {
    matches!(r.kind, 3 | 4 | 5 | 11) && r.enabled
}

/// The ASCII digit a decimal digit of another script stands for (Arabic-Indic, Persian, Devanagari,
/// Bengali, Thai, full width): the scripts ICU writes a time of day in for the locales Windows offers.
fn ascii_digit(c: char) -> char {
    let n = c as u32;
    for zero in [0x0660u32, 0x06F0, 0x0966, 0x09E6, 0x0E50, 0xFF10] {
        if (zero..zero + 10).contains(&n) {
            return char::from(b'0' + (n - zero) as u8);
        }
    }
    c
}

/// A time's words without what a person does not type the same way twice: spaces of any kind, marks of
/// direction, case.
fn time_words(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace() && !matches!(*c, '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')).flat_map(char::to_lowercase).collect()
}

/// The words a locale writes beside a time of day (`minutes`) for its half of the day ("PM", "오후",
/// "μ.μ.", "م"), before or after the digits; empty in a 24-hour locale.
fn day_period(minutes: i64, locale: &str) -> String {
    let shown: String = crate::dates::time_of_day(minutes, locale).chars().map(ascii_digit).collect();
    let (Some(a), Some(b)) = (shown.find(|c: char| c.is_ascii_digit()), shown.rfind(|c: char| c.is_ascii_digit())) else { return String::new() };
    let before = time_words(&shown[..a]);
    if before.is_empty() { time_words(&shown[b + 1..]) } else { before }
}

/// Round 98 (O7): what was typed into a time box that shows its time as `locale` writes it
/// (`dates::time_of_day`, the Windows regional format). `dates::parse_time` reads ASCII digits with "am" or
/// "pm" only, so in a Korean, Chinese, Greek, Spanish (Mexico), Arabic or Persian format the box could not
/// read back its own text ("오후 10:00", "10:00 μ.μ.", "۲۲:۰۰"): an edited time snapped back, unsaved and
/// unexplained. Read here: the digits of any script, the locale's own words for the half of the day, and
/// last, any text that is exactly what the box shows for some minute of the day.
pub fn read_time(text: &str, locale: &str) -> Option<i64> {
    if let Some(m) = crate::dates::parse_time(text) {
        return Some(m);
    }
    let typed: String = text.trim().chars().map(ascii_digit).collect();
    if let (Some(a), Some(b)) = (typed.find(|c: char| c.is_ascii_digit()), typed.rfind(|c: char| c.is_ascii_digit())) {
        let digits = &typed[a..=b];
        let words = {
            let before = time_words(&typed[..a]);
            if before.is_empty() { time_words(&typed[b + 1..]) } else { before }
        };
        let (am, pm) = (day_period(0, locale), day_period(12 * 60, locale));
        let read = if words.is_empty() {
            crate::dates::parse_time(digits)
        } else if am != pm && words == pm {
            crate::dates::parse_time(&format!("{digits} pm"))
        } else if am != pm && words == am {
            crate::dates::parse_time(&format!("{digits} am"))
        } else {
            None
        };
        if read.is_some() {
            return read;
        }
    }
    // the first two numbers are the hour and the minute, whatever stands between them: one of the minutes
    // they can mean is shown exactly as the text was typed
    let numbers: Vec<i64> = typed.split(|c: char| !c.is_ascii_digit()).filter(|r| !r.is_empty()).filter_map(|r| r.parse().ok()).collect();
    let (h, mi) = (numbers.first().copied()?, numbers.get(1).copied().unwrap_or(0));
    if !(0..24).contains(&h) || !(0..60).contains(&mi) {
        return None;
    }
    let typed = time_words(&typed);
    [h * 60 + mi, (h % 12) * 60 + mi, (h % 12 + 12) * 60 + mi].into_iter().find(|m| time_words(&crate::dates::time_of_day(*m, locale).chars().map(ascii_digit).collect::<String>()) == typed)
}

/// A control's event, to the page that owns it.
fn dispatch(c: &Rc<Ctl>, id: &str, v: &str) -> bool {
    #[cfg(test)]
    if let Some(f) = TEST_DISPATCH.with(|d| d.borrow().clone()) {
        return f(c, id, v);
    }
    pages_general::act(c, id, v)
        || pages_files::act(c, id, v)
        || pages_network::act(c, id, v)
        || pages_sources::act(c, id, v)
        || pages_services::act(c, id, v)
        || pages_auto::act(c, id, v)
        || pages_automation::act(c, id, v)
        || pages_privacy::act(c, id, v)
}

/// What a page's loader hands its results to.
pub type Put<'a> = dyn Fn(&'static str) -> Box<dyn FnOnce(Value)> + 'a;

/// The text after a control event's prefix ("edit:", "blur:", "accept:").
pub fn after<'a>(v: &'a str, prefix: &str) -> Option<&'a str> {
    v.strip_prefix(prefix)
}

pub fn on(v: &str) -> bool {
    v == "1"
}

/// Round 98: the Options window off screen (Slint's software renderer, no pixels painted), and its
/// controller without the app: what a control sends is recorded in place of the pages, which ask the Core.
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use slint::platform::software_renderer::{LineBufferProvider, MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{Key, Platform, PointerEventButton, WindowAdapter, WindowEvent};
    use slint::{LogicalPosition, PhysicalSize, Rgb8Pixel};

    /// One window adapter for each window made on this thread, the last one kept.
    struct Off {
        last: RefCell<Option<Rc<MinimalSoftwareWindow>>>,
    }
    struct Shared(Rc<Off>);
    impl Platform for Shared {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            let w = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
            *self.0.last.borrow_mut() = Some(w.clone());
            Ok(w)
        }
    }
    thread_local! {
        static OFF: RefCell<Option<Rc<Off>>> = const { RefCell::new(None) };
    }
    fn platform() -> Rc<Off> {
        OFF.with(|o| {
            o.borrow_mut()
                .get_or_insert_with(|| {
                    let off = Rc::new(Off { last: RefCell::new(None) });
                    slint::platform::set_platform(Box::new(Shared(off.clone()))).expect("the tests' platform");
                    off
                })
                .clone()
        })
    }

    /// An Options controller on `page` with its window (not shown), as `open` makes it, registered as
    /// the open one; nothing is wired to the Core.
    pub(crate) fn test_ctl(page: &str) -> (Rc<Ctl>, Rc<MinimalSoftwareWindow>) {
        let off = platform();
        let c = Ctl::new(Some(page.to_string()));
        let adapter = off.last.borrow().clone().expect("the window's adapter");
        OPEN.with(|o| *o.borrow_mut() = Some(c.clone()));
        (c, adapter)
    }

    /// Lay the window out as the app shows it: change handlers and timers run, then drawn with no pixel
    /// painted (undrawn, what stands behind an `if` is not made yet).
    pub(crate) fn settle(adapter: &MinimalSoftwareWindow) {
        struct NoPixels;
        impl LineBufferProvider for NoPixels {
            type TargetPixel = Rgb8Pixel;
            fn process_line(&mut self, _line: usize, _range: core::ops::Range<usize>, _render_fn: impl FnOnce(&mut [Rgb8Pixel])) {}
        }
        for _ in 0..3 {
            slint::platform::update_timers_and_animations();
            adapter.request_redraw();
            adapter.draw_if_needed(|r| {
                r.render_by_line(NoPixels);
            });
        }
        slint::platform::update_timers_and_animations();
    }

    /// Show the window at Options' own size, in front.
    fn show(c: &Ctl, adapter: &MinimalSoftwareWindow) {
        c.win.show().expect("shown");
        adapter.set_size(PhysicalSize::new(736, 554));
        adapter.dispatch_event(WindowEvent::WindowActiveChanged(true));
        settle(adapter);
    }

    fn key(adapter: &MinimalSoftwareWindow, text: impl Into<SharedString>) {
        let text: SharedString = text.into();
        adapter.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        adapter.dispatch_event(WindowEvent::KeyReleased { text });
        settle(adapter);
    }

    fn click(adapter: &MinimalSoftwareWindow, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        adapter.dispatch_event(WindowEvent::PointerMoved { position });
        adapter.dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
        adapter.dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
        settle(adapter);
    }

    /// What the controls send from here on, in place of the pages; `also` sees each event too.
    fn record(also: impl Fn(&Rc<Ctl>, &str, &str) + 'static) -> Rc<RefCell<Vec<(String, String)>>> {
        let sent = Rc::new(RefCell::new(Vec::new()));
        let s = sent.clone();
        TEST_DISPATCH.with(|d| {
            *d.borrow_mut() = Some(Rc::new(move |c: &Rc<Ctl>, id: &str, v: &str| {
                s.borrow_mut().push((id.to_string(), v.to_string()));
                also(c, id, v);
                true
            }))
        });
        sent
    }

    fn is_open() -> bool {
        OPEN.with(|o| o.borrow().is_some())
    }

    fn has_ctl(rows: &[OptRow], id: &str) -> bool {
        rows.iter().any(|r| r.ctls.iter().chain(r.ctls_b.iter()).any(|c| c.id == id))
    }

    fn pair(id: &str, v: &str) -> (String, String) {
        (id.to_string(), v.to_string())
    }

    // ── O3 ──

    /// Round 98 (O3): the sites that download without asking are read back, so the page lists each with
    /// its Forget. `read_prefs` dropped the key (as the reference does): the list always said "None yet"
    /// while those sites went on downloading at once, and nothing anywhere could turn one off.
    #[test]
    fn the_sites_that_download_without_asking_are_listed_with_forget() {
        let mut raw = Map::new();
        raw.insert("quickDownloadSites".into(), json!(["files.example", 7, "cdn.example"]));
        let prefs = read_prefs(raw);
        assert_eq!(prefs.get("quickDownloadSites"), Some(&json!(["files.example", "cdn.example"])), "the stored sites, strings only");
        let t = Lang::new("en");
        let (snap, data, st) = (json!({ "settings": {} }), HashMap::new(), St::default());
        let page = |prefs: &Map<String, Value>| {
            let cx = Cx { t: &t, snap: &snap, s: snap.at("settings"), prefs, level: 1, data: &data, st: &st, busy: false, page: "browser" };
            let mut p = Page::new();
            pages_sources::browser(&mut p, &cx);
            p.rows
        };
        let rows = page(&prefs);
        assert!(has_ctl(&rows, "quick.forget:files.example") && has_ctl(&rows, "quick.forget:cdn.example"), "each site has its Forget");
        assert!(!rows.iter().any(|r| r.text == t.s("quick.empty")), "the list is not said to be empty");
        // none stored: the page says so, and has nothing to forget
        let rows = page(&read_prefs(Map::new()));
        assert!(rows.iter().any(|r| r.text == t.s("quick.empty")));
        assert!(!rows.iter().any(|r| r.ctls.iter().any(|c| c.id.starts_with("quick.forget:"))));
    }

    // ── O4 ──

    /// Round 98 (O4): Close (the button, the X, Escape, Alt+F4: all come to `close`) commits the box being
    /// typed in as leaving it would, then closes. Before, the window closed at once and the port, the
    /// quiet hour, the exclusions or the limit typed was gone without a word.
    #[test]
    fn close_commits_the_box_being_typed_in() {
        let (c, _a) = test_ctl("torrents");
        let sent = record(|_, _, _| {});
        c.act("torrent.port", "edit:51413");
        assert_eq!(c.st.borrow().drafts.get("torrent.port").map(String::as_str), Some("51413"));
        close();
        assert_eq!(sent.borrow().last(), Some(&pair("torrent.port", "blur:51413")), "the typed port is committed: {:?}", sent.borrow());
        assert!(!is_open(), "then the window closes");

        // a box already left has committed: nothing is sent a second time
        let (c, _a) = test_ctl("torrents");
        let sent = record(|_, _, _| {});
        c.act("torrent.port", "edit:51413");
        c.act("torrent.port", "blur:51413");
        let n = sent.borrow().len();
        close();
        assert_eq!(sent.borrow().len(), n);
        assert!(!is_open());

        // nothing typed: Close only closes
        let (_c, _a) = test_ctl("torrents");
        let sent = record(|_, _, _| {});
        close();
        assert!(sent.borrow().is_empty() && !is_open());
    }

    /// The value on its way to the Core: the window waits for the answer. Taken, it closes; refused, it
    /// stays (the reason is at the field or in the toast) and Close is no longer pending.
    #[test]
    fn close_waits_for_the_value_it_committed() {
        // the commit starts a command, as `run` and `field_run` count one
        let starts = |c: &Rc<Ctl>, _: &str, v: &str| {
            if v.starts_with("blur:") {
                c.busy.set(c.busy.get() + 1);
            }
        };
        let (c, _a) = test_ctl("torrents");
        let _sent = record(starts);
        c.act("torrent.port", "edit:99999");
        close();
        assert!(is_open() && c.closing.get(), "open while the Core has the value");
        c.busy.set(0);
        c.settled(false);
        assert!(is_open() && !c.closing.get(), "refused: the window stays");

        c.act("torrent.port", "edit:51413");
        close();
        assert!(is_open() && c.closing.get());
        // another command still runs: not yet
        c.settled(true);
        assert!(is_open());
        c.busy.set(0);
        c.settled(true);
        assert!(!is_open(), "taken: the window closes");
    }

    /// A page's name pressed while a box is being typed in: the box commits before its page goes.
    #[test]
    fn leaving_a_page_commits_the_box_being_typed_in() {
        let (c, _a) = test_ctl("torrents");
        let sent = record(|_, _, _| {});
        // a form of the page holds unsaved input, so leaving asks first (and this test stops there:
        // entering a page reads from the Core)
        c.st.borrow_mut().forms.insert("g:alt".into(), json!({ "mode": "normal", "windows": [] }));
        c.act("seed.ratio", "edit:2.5");
        c.go("notifications", None);
        assert_eq!(sent.borrow().last(), Some(&pair("seed.ratio", "blur:2.5")), "{:?}", sent.borrow());
        assert!(c.win.get_dialog().shown, "then the unsaved form is asked about");
        assert_eq!(c.current(), "torrents");
        // the same page asked for again commits nothing
        let (c, _a) = test_ctl("torrents");
        let sent = record(|_, _, _| {});
        c.act("seed.ratio", "edit:2.5");
        c.go("torrents", None);
        assert_eq!(sent.borrow().len(), 1, "only the edit: {:?}", sent.borrow());
    }

    // ── O6 ──

    /// Round 98 (O6): while a question is shown, no control behind it acts and the page does not change;
    /// the question asked first is the one answered.
    #[test]
    fn nothing_behind_a_question_acts() {
        assert!(held_by_question(true, "1") && held_by_question(true, "edit:x") && held_by_question(true, "click"));
        assert!(!held_by_question(true, "blur:x"), "a box that lost the keyboard to the question still commits");
        assert!(!held_by_question(false, "1"));

        let (c, _a) = test_ctl("torrents");
        let sent = record(|_, _, _| {});
        let answered = Rc::new(Cell::new(-1));
        let a2 = answered.clone();
        c.ask(Ask { title: "Turn it off?".into(), buttons: vec![("Cancel".into(), 0), ("Turn off".into(), 3)], cancel: 0, ..Default::default() }, Box::new(move |i| a2.set(i)));
        c.act("pref:soundOnDone", "0");
        c.act("torrent.forwarding", "1");
        c.act("hit:0", "");
        c.act("nav-more", "");
        assert!(sent.borrow().is_empty(), "{:?}", sent.borrow());
        c.go("notifications", None);
        assert_eq!(c.current(), "torrents", "the page under the question stays");
        assert!(c.win.get_dialog().shown);
        c.act("torrent.port", "blur:51413");
        assert_eq!(sent.borrow().as_slice(), &[pair("torrent.port", "blur:51413")]);
        c.answer(1);
        assert_eq!(answered.get(), 1, "the first question's answer, not a second one's");
        assert!(!c.win.get_dialog().shown);
    }

    /// Rendered: Tab and Shift+Tab go round the question's own buttons. Before, the second Tab left the
    /// question for the search box and the page under the backdrop.
    #[test]
    fn tab_stays_inside_a_question() {
        let (c, a) = test_ctl("notifications");
        c.refresh_nav(&app::lang());
        let mut p = Page::new();
        p.check("pref:notifications", "Show notifications", "", true, true);
        p.check("pref:quietHours", "Quiet hours", "", false, true);
        build::apply(&c.rows, p.rows);
        // what the window says: a control behind the question, a page, the search box, an answer
        let said = Rc::new(RefCell::new(Vec::<String>::new()));
        let s = said.clone();
        c.win.on_act(move |id, v| s.borrow_mut().push(format!("act {id} {v}")));
        let s = said.clone();
        c.win.on_page(move |p| s.borrow_mut().push(format!("page {p}")));
        let s = said.clone();
        c.win.on_searched(move |q| s.borrow_mut().push(format!("search {q}")));
        let s = said.clone();
        c.win.on_dialog_answer(move |i| s.borrow_mut().push(format!("answer {i}")));
        show(&c, &a);
        c.ask(Ask { title: "Turn it off?".into(), body: "Programs that use it stop working.".into(), buttons: vec![("Cancel".into(), 0), ("Turn off".into(), 3)], cancel: 0, ..Default::default() }, Box::new(|_| {}));
        settle(&a);
        // Space presses the button the keyboard is on (the question stays: nothing here answers it)
        key(&a, " ");
        assert_eq!(said.borrow().as_slice(), ["answer 0"], "the cancel button has the keyboard first");
        let mut want = vec!["answer 0".to_string()];
        // Tab by Tab: the other button, the first again, and so on; never out of the question
        for step in 1..=7 {
            key(&a, Key::Tab);
            key(&a, " ");
            want.push(format!("answer {}", step % 2));
            assert_eq!(*said.borrow(), want, "after {step} Tab");
        }
        // Shift+Tab goes back (7 Tabs left the keyboard on the second button)
        key(&a, Key::Backtab);
        key(&a, " ");
        want.push("answer 0".to_string());
        assert_eq!(*said.borrow(), want);
        // Escape answers with the cancel button
        key(&a, Key::Escape);
        want.push("answer 0".to_string());
        assert_eq!(*said.borrow(), want);
    }

    // ── O5 ──

    /// Rendered (O5): the list of 26 languages opened in the 554 px Options window. Every choice can be
    /// reached with the pointer: the list fits the window and scrolls. Before, it ran 180 px off the
    /// bottom and a press on its last visible row picked the twentieth language.
    #[test]
    fn a_long_list_fits_its_window_and_scrolls() {
        let (c, a) = test_ctl("general");
        let picked = Rc::new(RefCell::new(Vec::<String>::new()));
        let p2 = picked.clone();
        c.win.on_act(move |id, v| p2.borrow_mut().push(format!("{id} {v}")));
        let langs: Vec<String> = (0..26).map(|i| format!("Language {i}")).collect();
        let put = |current: usize| {
            let mut p = Page::new();
            p.field("Language", vec![build::select("language", "Language", langs.clone(), current)], "", "");
            p.rows[0].focus = true;
            build::apply(&c.rows, p.rows);
        };
        put(0);
        show(&c, &a);
        // the keyboard on the list's box, then Space opens it
        let open = || {
            c.win.set_row_focus_req(c.win.get_row_focus_req() + 1);
            settle(&a);
            key(&a, " ");
        };
        // the list's box is in the page's control column; the open list is at most 546 px, so it lies
        // from 8 px to the window's foot, its rows 3 px inside
        let x = 460.0;
        open();
        click(&a, x, 25.0);
        assert_eq!(picked.borrow().as_slice(), ["language 0"], "the first row, at the list's top");
        // the wheel to the list's end, then the row at its foot: the last choice
        open();
        let position = LogicalPosition::new(x, 300.0);
        a.dispatch_event(WindowEvent::PointerMoved { position });
        a.dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: -4000.0 });
        settle(&a);
        click(&a, x, 554.0 - 3.0 - 14.0);
        assert_eq!(picked.borrow().last().map(String::as_str), Some("language 25"), "{:?}", picked.borrow());
        // and back up to the first
        open();
        a.dispatch_event(WindowEvent::PointerMoved { position });
        a.dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: -4000.0 });
        a.dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: 4000.0 });
        settle(&a);
        click(&a, x, 25.0);
        assert_eq!(picked.borrow().last().map(String::as_str), Some("language 0"));
        // the list opens with the current choice in view: the last one is at its foot without any wheel
        put(25);
        settle(&a);
        open();
        click(&a, x, 554.0 - 3.0 - 14.0);
        assert_eq!(picked.borrow().last().map(String::as_str), Some("language 25"));
        assert_eq!(picked.borrow().len(), 4, "{:?}", picked.borrow());
    }

    // ── O7 ──

    /// Round 98 (O7): a time box reads back what it shows, in every regional format, and an hour edited
    /// in place keeps its half of the day.
    #[test]
    fn a_time_box_reads_back_what_it_shows_in_every_regional_format() {
        let mut bad = Vec::new();
        for l in ["en-US", "en-GB", "de-DE", "fr-FR", "fr-CA", "es-ES", "es-MX", "pt-BR", "it-IT", "nl-NL", "pl-PL", "ru-RU", "uk-UA", "tr-TR", "el-GR", "bg-BG", "fi-FI", "sq-AL", "ar-EG", "ar-SA", "fa-IR", "he-IL", "hi-IN", "th-TH", "vi-VN", "id-ID", "ja-JP", "ko-KR", "zh-CN", "zh-TW"] {
            for m in [0, 5, 7 * 60 + 5, 11 * 60 + 59, 12 * 60, 12 * 60 + 30, 13 * 60, 22 * 60, 23 * 60 + 59] {
                let shown = crate::dates::time_of_day(m, l);
                if read_time(&shown, l) != Some(m) {
                    bad.push(format!("{l}: {shown:?} for {m} read as {:?}", read_time(&shown, l)));
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("; "));
        // the hour changed in place (10 PM to 11 PM), the words for the half of the day as they stand
        // (a format that writes 22:00 has its 22 changed to 23)
        let mut twelve_hour = 0;
        for l in ["en-US", "ko-KR", "zh-TW", "el-GR", "es-MX", "ar-EG", "hi-IN", "de-DE", "fa-IR"] {
            let ten: String = crate::dates::time_of_day(22 * 60, l).chars().map(ascii_digit).collect();
            if ten.contains("10") {
                twelve_hour += 1;
                assert_eq!(read_time(&ten.replace("10", "11"), l), Some(23 * 60), "{l}: {ten}");
            } else {
                assert!(ten.contains("22"), "{l}: {ten}");
                assert_eq!(read_time(&ten.replace("22", "23"), l), Some(23 * 60), "{l}: {ten}");
            }
        }
        assert!(twelve_hour >= 3, "formats with words for the half of the day were read: {twelve_hour}");
        // plain digits are read in any format, as before
        assert_eq!(read_time("23:00", "ko-KR"), Some(23 * 60));
        assert_eq!(read_time("10 pm", "ar-EG"), Some(22 * 60));
        assert_eq!(read_time("7:05", "en-US"), Some(7 * 60 + 5));
        // what is not a time is still not one
        for junk in ["", "x", "25:00", "10:75", "ten", "10 xx"] {
            assert_eq!(read_time(junk, "en-US"), None, "{junk:?}");
            assert_eq!(read_time(junk, "ko-KR"), None, "{junk:?}");
        }
    }

    // ── O8 ──

    /// Rendered (O8): a page's name too long for the list's column wraps to a second line. Before, every
    /// page's row was one line whatever its name, so the list was exactly as tall in Russian as in English
    /// and "Конфиденциальность и безопасность" was cut at the column's edge.
    #[test]
    fn a_long_page_name_wraps_in_the_page_list() {
        // the tests' platform before anything of Slint's is touched (the fonts are)
        platform();
        let list_height = |locale: &'static str| {
            crate::app::set_look_for_test(locale, false);
            let (c, a) = test_ctl("general");
            c.refresh_nav(&app::lang());
            show(&c, &a);
            let h = c.win.get_nav_content_h();
            c.win.hide().ok();
            h
        };
        let en = list_height("en");
        assert!(en > 300.0, "{en}");
        for l in ["ru", "pt-BR", "el"] {
            let h = list_height(l);
            assert!(h >= en + 15.0, "{l}: the list is {h} px, {en} px in English: no name wrapped");
        }
    }

    // ── O10 ──

    /// Round 98 (O10): a search result inside a closed fold opens that fold, and no other.
    #[test]
    fn a_search_result_in_a_closed_fold_opens_the_fold() {
        TEST_LEVEL.with(|l| l.set(Some(0)));
        let t = app::lang();
        let ctl = || {
            let (c, a) = test_ctl("privacy");
            *c.snap.borrow_mut() = json!({ "settings": {} });
            (c, a)
        };
        // Simple level: Site logins is folded away under "More settings"
        let (c, _a) = ctl();
        let logins = t.s("options.connections.logins");
        assert!(!c.find_result(&logins, None).0, "the page does not show the section while the fold is closed");
        c.unfold(&logins, None);
        assert_eq!(c.st.borrow().open.get("more:privacy"), Some(&true));
        assert!(c.find_result(&logins, None).0);
        assert_eq!(c.st.borrow().open.get("scanner"), None, "the custom scanner's form stays as it was");
        // a section the page shows already: nothing opens
        let (c, _a) = ctl();
        c.unfold(&t.s("options.scan.title"), None);
        assert!(c.st.borrow().open.is_empty(), "{:?}", c.st.borrow().open);
        // a control inside the custom scanner's closed form: that form opens, More settings does not
        c.unfold(&t.s("options.scan.title"), Some(&t.s("options.scan.custom.clean")));
        assert_eq!(c.st.borrow().open.get("scanner"), Some(&true));
        assert_eq!(c.st.borrow().open.get("more:privacy"), None);
        // a label no fold holds leaves every fold as it was
        let (c, _a) = ctl();
        c.unfold(&t.s("options.scan.title"), Some("no such control"));
        assert!(c.st.borrow().open.is_empty(), "{:?}", c.st.borrow().open);
        // the way a result arrives: its page is switched to with the result as the target
        let (c, _a) = ctl();
        c.switch("privacy", Some(("privacy".to_string(), logins.clone(), None)));
        assert_eq!(c.st.borrow().open.get("more:privacy"), Some(&true), "the fold is open when the page is drawn");
        assert_eq!(c.hit.borrow().as_deref(), Some(logins.as_str()), "and the section is the one outlined");
        TEST_LEVEL.with(|l| l.set(None));
    }

    // ── O12, O13, O15 (source text: their handlers ask the Core, their markup has no state to read) ──

    #[test]
    fn the_update_box_is_redrawn_after_it_is_changed() {
        let src = include_str!("pages_general.rs").replace("\r\n", "\n");
        let arm = &src[src.find("_ if id.starts_with(\"updateMode:\") =>").expect("the arm")..src.find("\"resetColumns\" | \"resetToolbar\" =>").expect("the next arm")];
        assert!(arm.contains("c.refresh()"), "the box shows what was just chosen");
    }

    #[test]
    fn the_quota_bar_fills_from_the_start_of_the_line() {
        let ui = include_str!("../../ui/options.slint").replace("\r\n", "\n");
        let at = ui.find(".quota-bar (6 px").expect("the meter");
        let bar = &ui[at..at + ui[at..].find("Rectangle { height: 3px; }").expect("the bar's end")];
        assert!(bar.contains("x: I18n.rtl ? parent.width - self.width : 0; width: parent.width * clamp(c.fraction, 0, 1)"), "{bar}");
        assert!(!bar.contains("Rectangle { x: 0; width: parent.width * clamp(c.fraction"));
    }

    /// Round 98 (O13): choosing "Close automatically after" stores the seconds the list shows when none
    /// were ever chosen, so the 5 shown is the 5 used.
    #[test]
    fn choosing_auto_close_stores_the_seconds_shown() {
        let shown = default_pref("completionCloseSeconds");
        assert_eq!(shown, json!(5));
        assert_eq!(pages_general::seconds_to_store(&Map::new()), Some(shown.clone()));
        let stored = |v: Value| {
            let mut m = Map::new();
            m.insert("completionCloseSeconds".into(), v);
            m
        };
        assert_eq!(pages_general::seconds_to_store(&stored(json!(30))), None, "a chosen number is kept");
        assert_eq!(pages_general::seconds_to_store(&stored(json!(3600))), Some(shown), "one Options would not show is replaced by the one it shows");
    }
}
