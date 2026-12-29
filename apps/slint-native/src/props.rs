// SPDX-License-Identifier: AGPL-3.0-only
//! A download's Properties, "Advanced Settings" (windows/PropertiesWindow.tsx):
//! one window per download, its sections in a sidebar (General, Transfer;
//! a torrent's own), Open, Open Folder and Close. Fed by the main window's
//! summaries (the same Core events as the list) and the Core's details, read
//! again when the state changes and every 3 s while it moves. A torrent's
//! peers are read every 2 s and its trackers' answers every 3 s while their
//! section is open and it runs. An HTTP download's Connections and Network
//! follow its progress events while it runs (RC2 issue 10), its details
//! otherwise; Connections' table of requests in flight is collected by the
//! Core only while that section shows it (`set_request_rows`).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use voltget_app_api::{
    Acceleration, CoreEvent, DownloadDetails, DownloadId, DownloadState, DownloadSummary, FilePriority, InterfaceContribution, PieceMode, Priority, TorrentPeer, TorrentTracker, VoltBoostState, VoltBoostTelemetry,
};

use crate::app::{self, UiEvent};
use crate::frame::FrameSpec;
use crate::i18n::I18n;
use crate::notice::NoticeKind;
use crate::{Dialog, ExportRow, PeerLine, PropRow, PropTab, PropToast, PropsWindow, TorFile, TrackerLine};

/// PROPERTY_TABS, in display order: id, label, glyph (props.slint `Glyphs.section`).
pub const TABS: &[(&str, &str, i32)] = &[
    ("general", "props.tab.general", 0),
    ("transfer", "props.tab.transfer", 1),
    ("connections", "props.tab.connections", 6),
    ("network", "props.tab.network", 7),
    ("files", "props.tab.files", 2),
    ("peers", "props.tab.peers", 3),
    ("trackers", "props.tab.trackers", 4),
    ("seeding", "props.tab.seeding", 5),
];

/// `PIECE_MODES`, `FILE_PRIORITIES` (PropertiesWindow.tsx).
const PIECE_MODES: [(PieceMode, &str); 3] = [(PieceMode::Rarest, "torrent.order.rarest"), (PieceMode::Sequential, "torrent.order.sequential"), (PieceMode::FirstLast, "torrent.order.firstLast")];
const FILE_PRIORITIES: [(FilePriority, &str); 4] =
    [(FilePriority::Low, "torrent.priority.low"), (FilePriority::Normal, "torrent.priority.normal"), (FilePriority::High, "torrent.priority.high"), (FilePriority::Max, "torrent.priority.max")];

/// `PRIORITIES` (model/downloads.ts).
const PRIORITIES: [Priority; 3] = [Priority::High, Priority::Normal, Priority::Low];

/// Two minutes of history, one sample a second.
const SAMPLES: usize = 120;

struct Pw {
    id: u64,
    win: PropsWindow,
    tab: RefCell<String>,
    details: RefCell<Option<DownloadDetails>>,
    /// When `details` was read (Unix ms): a running run's time goes on from there.
    details_at: Cell<u64>,
    samples: RefCell<VecDeque<u64>>,
    tabs: Rc<VecModel<PropTab>>,
    rows: Rc<VecModel<PropRow>>,
    exports: Rc<VecModel<ExportRow>>,
    /// The speed-limit select's values, in its order (`None` unlimited).
    limits: RefCell<Vec<Option<u64>>>,
    tick: slint::Timer,
    poll: slint::Timer,
    copied: slint::Timer,
    /// Takes down what the window says after a few seconds ([`say_in`]).
    toast_timer: slint::Timer,
    // ── a torrent's sections ──
    files: Rc<VecModel<TorFile>>,
    peers: Rc<VecModel<PeerLine>>,
    trackers: Rc<VecModel<TrackerLine>>,
    /// The upload-limit select's values (`None`: the global one).
    uploads: RefCell<Vec<Option<u64>>>,
    /// A command for it is running (the buttons wait).
    busy: Cell<bool>,
    /// The file being renamed.
    renaming: Cell<Option<usize>>,
    /// The trackers being edited.
    editing: Cell<bool>,
    /// The peers as last read (`None`: not yet), and each one's counters then, for its rates.
    peer_list: RefCell<Option<Vec<PeerLine>>>,
    /// Some peer's rates were worked out here (the Core did not report the engine's own).
    peers_observed: Cell<bool>,
    /// An HTTP download's Volt Boost telemetry and per-network bytes as its
    /// last progress event said them (this run's; cleared when its state changes).
    live_net: RefCell<Option<(Option<VoltBoostTelemetry>, Vec<InterfaceContribution>)>>,
    nets: Rc<VecModel<PeerLine>>,
    /// Connections' table: each request in flight (RC2 issue 10).
    reqs: Rc<VecModel<PeerLine>>,
    /// The Core was last asked to collect them (`set_request_rows`).
    rows_asked: Cell<bool>,
    /// What the Core is told, in order: the latest wish and what it was last
    /// told, with the turn each call waits for ([`RowsTold`]).
    rows_told: std::sync::Arc<(std::sync::Mutex<RowsTold>, tokio::sync::Mutex<()>)>,
    peer_seen: RefCell<HashMap<String, (u64, u64, std::time::Instant)>>,
    /// How each tracker last answered, by its (masked) address.
    tracker_live: RefCell<Option<HashMap<String, TorrentTracker>>>,
    /// Its v1 and v2 info hashes, for Copy v1 / v2 Hash.
    ids: RefCell<(Option<String>, Option<String>)>,
    /// The peer limits as the Core last said them (the boxes follow a change).
    limits_seen: Cell<Option<(Option<u32>, Option<u32>)>>,
    /// What the question this window asks does on OK.
    ask: RefCell<Option<Box<dyn Fn()>>>,
    seconds: Cell<u32>,
}

thread_local! {
    static OPEN: RefCell<HashMap<u64, Rc<Pw>>> = RefCell::new(HashMap::new());
    static PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Move data running, by download, and whether its Cancel was asked.
    /// The move is the Core's and runs for minutes: it outlives the window
    /// that asked for it, so its state is the download's, not a window's
    /// (round 98, R6: a window closed meanwhile lost the move's result, and
    /// one opened meanwhile offered a second move with no Cancel).
    static MOVES: RefCell<HashMap<u64, bool>> = RefCell::new(HashMap::new());
}

/// Whether download `id`'s data is being moved now.
fn move_running(id: u64) -> bool {
    MOVES.with(|m| m.borrow().contains_key(&id))
}

fn move_started(id: u64) {
    MOVES.with(|m| m.borrow_mut().insert(id, false));
}

/// The running move's Cancel was asked (or, `false`, the Core refused it:
/// the move stands). Nothing for a move that is over.
fn move_cancel_asked(id: u64, asked: bool) {
    MOVES.with(|m| {
        if let Some(c) = m.borrow_mut().get_mut(&id) {
            *c = asked;
        }
    });
}

/// The move is over: whether its Cancel had been asked (its failure is then
/// the cancelling, which its Cancel says, not an error).
fn move_finished(id: u64) -> bool {
    MOVES.with(|m| m.borrow_mut().remove(&id)).unwrap_or(false)
}

/// How long what a window says stays (windows.rs `in_app_toast`).
const TOAST_FOR: Duration = Duration::from_secs(8);

/// Say it in a Properties window itself (ui/Toasts.tsx: each window has its
/// own), gone after a few seconds; `detail` is a second line (a path).
/// Round 98 (R9): a command's answer and every refusal were put in the main
/// window only, which is hidden in the notification area by default when
/// Properties is opened from a completion window, or behind this one.
pub(crate) fn say_in(win: &PropsWindow, timer: &slint::Timer, text: String, detail: String, kind: NoticeKind) {
    let kind = match kind {
        NoticeKind::Success => 0,
        NoticeKind::Info => 1,
        NoticeKind::Warn => 2,
    };
    win.set_toast(PropToast { shown: true, kind, text: text.into(), detail: detail.into(), dismiss: app::lang().s("clipboard.dismiss").into() });
    let w = win.as_weak();
    timer.start(slint::TimerMode::SingleShot, TOAST_FOR, move || {
        if let Some(w) = w.upgrade() {
            w.set_toast(PropToast::default());
        }
    });
}

/// What is said of download `id`: in its Properties window while one is
/// open, else in the main window (a move that ended after its window closed).
/// There a failure brings the main window forward first, as an Open that was
/// refused does (shellops.rs): it is in the notification area by default,
/// where a line of it is read by nobody.
fn say(id: u64, text: String, detail: String, kind: NoticeKind) {
    match OPEN.with(|m| m.borrow().get(&id).cloned()) {
        Some(p) => say_in(&p.win, &p.toast_timer, text, detail, kind),
        None => {
            if say_brings_main(false, &kind) {
                crate::windows::show_main();
            }
            crate::windows::in_app_toast(text, detail, kind, None, |_| {});
        }
    }
}

/// Whether what is said has to bring the main window forward to be read:
/// only a failure, and only with no Properties window open to say it in.
fn say_brings_main(window_open: bool, kind: &NoticeKind) -> bool {
    !window_open && matches!(kind, NoticeKind::Warn)
}

/// `fail(e)`: a refusal in the user's language (tools.rs `command_failed`),
/// said where [`say`] says it. The Core's own sentence goes to the log only.
pub(crate) fn failed(id: u64, e: &crate::error::UiError) {
    crate::tools::log_refusal(e);
    say(id, app::lang().s(crate::tools::command_error_key(e.kind)), String::new(), NoticeKind::Warn);
}

/// Open (or bring forward) download `id`'s Properties, on section `tab` when
/// one is asked for (Torrent Tools › Trackers).
pub fn open(id: u64, tab: Option<&str>) {
    let tab = tab.filter(|t| TABS.iter().any(|x| x.0 == *t)).map(str::to_string);
    if let Some(p) = OPEN.with(|m| m.borrow().get(&id).cloned()) {
        if let Some(t) = tab {
            p.choose(&t);
        }
        let _ = p.win.show();
        crate::windows::bring_forward(p.win.window());
        return;
    }
    let win = PropsWindow::new().expect("a Properties window");
    crate::globals!(win);
    let p = Rc::new(Pw {
        id,
        win,
        tab: RefCell::new(tab.unwrap_or_else(|| "general".into())),
        details: RefCell::new(None),
        details_at: Cell::new(0),
        samples: RefCell::new(VecDeque::new()),
        tabs: Rc::new(VecModel::default()),
        rows: Rc::new(VecModel::default()),
        exports: Rc::new(VecModel::default()),
        limits: RefCell::new(Vec::new()),
        tick: slint::Timer::default(),
        poll: slint::Timer::default(),
        copied: slint::Timer::default(),
        toast_timer: slint::Timer::default(),
        files: Rc::new(VecModel::default()),
        peers: Rc::new(VecModel::default()),
        trackers: Rc::new(VecModel::default()),
        uploads: RefCell::new(Vec::new()),
        busy: Cell::new(false),
        renaming: Cell::new(None),
        editing: Cell::new(false),
        peer_list: RefCell::new(None),
        peers_observed: Cell::new(false),
        live_net: RefCell::new(None),
        nets: Rc::new(VecModel::default()),
        reqs: Rc::new(VecModel::default()),
        rows_asked: Cell::new(false),
        rows_told: Default::default(),
        peer_seen: RefCell::new(HashMap::new()),
        tracker_live: RefCell::new(None),
        ids: RefCell::new((None, None)),
        limits_seen: Cell::new(None),
        ask: RefCell::new(None),
        seconds: Cell::new(0),
    });
    p.win.set_files(ModelRc::from(p.files.clone()));
    p.win.set_peers(ModelRc::from(p.peers.clone()));
    p.win.set_nets(ModelRc::from(p.nets.clone()));
    p.win.set_reqs(ModelRc::from(p.reqs.clone()));
    p.win.set_trackers(ModelRc::from(p.trackers.clone()));
    p.win.set_tabs(ModelRc::from(p.tabs.clone()));
    p.win.set_rows(ModelRc::from(p.rows.clone()));
    p.win.set_exports(ModelRc::from(p.exports.clone()));
    p.wire();
    if let Some(m) = crate::windows::main() {
        crate::windows::center_on(p.win.window(), m.win.window(), (640.0, 518.0));
    }
    let _ = p.win.show();
    let w = p.win.as_weak();
    crate::frame::attach(&p.win, FrameSpec { caption: 34.0, buttons: 3, max_index: Some(1), resizable: true, start_hole: 0.0 }, app::dark(), move |s| {
        if let Some(w) = w.upgrade() {
            w.set_inactive(!s.active);
            w.set_is_max(s.maximized);
            w.set_max_hot(s.max_hot);
            w.set_max_down(s.max_down);
        }
    });
    OPEN.with(|m| m.borrow_mut().insert(id, p.clone()));
    p.render();
    p.read_details();
    p.read_ids();
    // one sample a second while it runs (bounded, cheap)
    let me = Rc::downgrade(&p);
    p.tick.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        if let Some(p) = me.upgrade() {
            p.sample();
            p.live();
        }
    });
    // the details again every 3 s while it transfers or seeds, and not while minimised (GUI-070)
    let me = Rc::downgrade(&p);
    p.poll.start(slint::TimerMode::Repeated, Duration::from_secs(3), move || {
        if let Some(p) = me.upgrade() {
            if p.moving() && !p.win.window().is_minimized() {
                p.read_details();
            }
        }
    });
}

pub fn close(id: u64) {
    if let Some(p) = OPEN.with(|m| m.borrow_mut().remove(&id)) {
        p.tick.stop();
        p.poll.stop();
        // nobody shows its requests any more: the Core stops collecting them
        p.ask_requests(false);
        let _ = p.win.hide();
    }
}

/// Whether the Core is to be asked to start (`Some(true)`) or stop
/// (`Some(false)`) collecting a download's per-request rows, given what it
/// was last asked (`asked`, updated) and whether a window shows them now.
/// `None`: nothing to say, it was asked that already.
fn rows_change(asked: &Cell<bool>, want: bool) -> Option<bool> {
    (asked.replace(want) != want).then_some(want)
}

/// The window's latest wish for the request rows and what the Core was last
/// told (RC2 issue 10 review D5). Each change is sent by a task of its own
/// on a multi-threaded runtime, so two sent in one turn (on, then off) can
/// run in either order: each call takes its turn and sends the latest wish,
/// not its own, so whatever the order, the Core ends with the last one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RowsTold {
    want: bool,
    told: Option<bool>,
}

impl RowsTold {
    /// What a call taking its turn now sends: the latest wish, unless the
    /// Core was told it already.
    fn next(&mut self) -> Option<bool> {
        (self.told != Some(self.want)).then(|| {
            self.told = Some(self.want);
            self.want
        })
    }
}

/// The language or the theme changed.
pub fn refresh_look() {
    let all: Vec<Rc<Pw>> = OPEN.with(|m| m.borrow().values().cloned().collect());
    for p in all {
        crate::globals!(p.win);
        crate::frame::restyle(p.win.window(), app::dark());
        p.render();
    }
}

/// Core events: once the list has read them, every open window shows its
/// download again (coalesced); a change of state reads the details again.
pub fn on_events(batch: &[UiEvent]) {
    if OPEN.with(|m| m.borrow().is_empty()) {
        return;
    }
    for ev in batch {
        match ev {
            UiEvent::Core(CoreEvent::DownloadStateChanged { id, state, .. }) => {
                if let Some(p) = OPEN.with(|m| m.borrow().get(&id.0).cloned()) {
                    // a new run's telemetry is its own: nothing of the last one is shown
                    *p.live_net.borrow_mut() = None;
                    p.read_details();
                    // the Core's record of a failure or a cancel can trail the event that
                    // says it (the vault writes it on its own task): read once more after it
                    if matches!(state, DownloadState::Failed | DownloadState::Cancelled) {
                        let me = Rc::downgrade(&p);
                        slint::Timer::single_shot(Duration::from_secs(1), move || {
                            if let Some(p) = me.upgrade() {
                                p.read_details();
                            }
                        });
                    }
                }
            }
            // Connections and Network: what the transfer says now, with each event
            UiEvent::Core(CoreEvent::DownloadProgress(e)) => {
                if let Some(p) = OPEN.with(|m| m.borrow().get(&e.id.0).cloned()) {
                    *p.live_net.borrow_mut() = Some((e.volt_boost.clone(), e.per_interface.clone()));
                }
            }
            _ => {}
        }
    }
    if PENDING.with(|p| p.replace(true)) {
        return;
    }
    slint::Timer::single_shot(Duration::from_millis(120), || {
        PENDING.with(|p| p.set(false));
        let all: Vec<Rc<Pw>> = OPEN.with(|m| m.borrow().values().cloned().collect());
        for p in all {
            p.render();
        }
    });
}

/// Download `id`'s window shows it again, if one is open (its login box).
pub fn rerender(id: u64) {
    if let Some(p) = OPEN.with(|m| m.borrow().get(&id).cloned()) {
        p.render();
    }
}

/// The store has read the Core again (`MainCtl::reload`): every open window
/// shows its download as the store has it now, and reads its details again
/// (a finished download's final timing, a failure's record).
pub fn refresh_all() {
    let all: Vec<Rc<Pw>> = OPEN.with(|m| m.borrow().values().cloned().collect());
    for p in all {
        p.render();
        p.read_details();
    }
}

/// `isRunning` (model/downloads.ts).
fn is_running(d: &DownloadSummary) -> bool {
    matches!(d.state, DownloadState::Downloading | DownloadState::Probing | DownloadState::Verifying)
}

impl Pw {
    fn download(&self) -> Option<DownloadSummary> {
        crate::windows::main().and_then(|m| m.download(self.id))
    }

    fn moving(&self) -> bool {
        self.download().is_some_and(|d| is_running(&d) || crate::model::status_of(&d, None) == crate::model::Status::Seeding)
    }

    /// Ask the Core to collect this download's per-request rows while
    /// Connections shows them, and to stop when it does not (RC2 issue 10):
    /// told only when that changes. Clearing never fails; a refused start (a
    /// download just removed) leaves the table empty, nothing more.
    fn ask_requests(&self, want: bool) {
        let Some(on) = rows_change(&self.rows_asked, want) else { return };
        self.rows_told.0.lock().unwrap().want = on;
        let told = self.rows_told.clone();
        let core = app::core();
        let id = DownloadId(self.id);
        app::spawn(
            async move {
                // one call at a time, each with the latest wish (`RowsTold`)
                let _turn = told.1.lock().await;
                let next = told.0.lock().unwrap().next();
                match next {
                    Some(on) => core.set_request_rows(id, on).await,
                    None => Ok(()),
                }
            },
            |_| {},
        );
    }

    fn wire(self: &Rc<Self>) {
        let id = self.id;
        let w = &self.win;
        w.on_close_request(move || close(id));
        w.window().on_close_requested(move || {
            close(id);
            slint::CloseRequestResponse::HideWindow
        });
        let ww = w.as_weak();
        w.on_minimize(move || {
            if let Some(w) = ww.upgrade() {
                w.window().set_minimized(true);
            }
        });
        let ww = w.as_weak();
        w.on_toggle_maximize(move || {
            if let Some(w) = ww.upgrade() {
                let m = w.window().is_maximized();
                w.window().set_maximized(!m);
            }
        });
        let me = Rc::downgrade(self);
        w.on_tab_chosen(move |i: i32| {
            if let Some(p) = me.upgrade() {
                if let Some(t) = p.tabs.row_data(i as usize) {
                    p.choose(&t.id);
                }
            }
        });
        let me = Rc::downgrade(self);
        w.on_priority_chosen(move |i| {
            let (Some(p), Some(pr)) = (me.upgrade(), PRIORITIES.get(i as usize).copied()) else { return };
            let Some(d) = p.download().filter(|d| crate::commands::allows(d, "setPriority")) else { return };
            let core = app::core();
            refused_or(p.id, async move { core.set_download_priority(d.id, pr).await });
        });
        let me = Rc::downgrade(self);
        w.on_limit_chosen(move |i| {
            let Some(p) = me.upgrade() else { return };
            let Some(bps) = p.limits.borrow().get(i as usize).copied() else { return };
            let Some(d) = p.download().filter(|d| crate::commands::allows(d, "setLimit")) else { return };
            let core = app::core();
            refused_or(p.id, async move { core.set_download_limit(d.id, bps).await });
        });
        let me = Rc::downgrade(self);
        w.on_copy_path(move || {
            let Some(p) = me.upgrade() else { return };
            let Some(d) = p.download() else { return };
            // the check mark and "Path copied" only when it is on the clipboard (round 98, R14)
            if !crate::shellops::copy_text(&d.destination) {
                say(p.id, app::lang().s("error.command.generic"), String::new(), NoticeKind::Warn);
                return;
            }
            p.win.set_copied(true);
            let ww = p.win.as_weak();
            p.copied.start(slint::TimerMode::SingleShot, Duration::from_secs(2), move || {
                if let Some(w) = ww.upgrade() {
                    w.set_copied(false);
                }
            });
        });
        let me = Rc::downgrade(self);
        w.on_export_act(move |what, seq| {
            let Some(p) = me.upgrade() else { return };
            let core = app::core();
            let id = DownloadId(p.id);
            match what.as_str() {
                "reconnect" => crate::options::open(Some("cloud")),
                "cancel" => refused_or(p.id, async move { core.cancel_export(id, seq as u32).await }),
                "retry" => refused_or(p.id, async move { core.retry_export(id, seq as u32).await }),
                _ => {}
            }
        });
        let me = Rc::downgrade(self);
        w.on_rescan(move || {
            let Some(p) = me.upgrade() else { return };
            let core = app::core();
            let id = DownloadId(p.id);
            refused_or(p.id, async move { core.rescan(id).await });
        });
        // what the window says goes when it is dismissed
        let me = Rc::downgrade(self);
        w.on_toast_dismiss(move || {
            if let Some(p) = me.upgrade() {
                p.toast_timer.stop();
                p.win.set_toast(PropToast::default());
            }
        });
        // Open: the finished file, as the list's Open does (`useOpenDownload`): through the Core's scan gate (SEC-05)
        let me = Rc::downgrade(self);
        w.on_open(move || {
            if let Some(p) = me.upgrade() {
                if p.download().is_some_and(|d| crate::commands::allows(&d, "open")) {
                    crate::shellops::open_download(p.id);
                }
            }
        });
        self.wire_torrent();
        // the login box (RC2 issue 07): the password leaves the box as it goes to the Core
        let me = Rc::downgrade(self);
        w.on_login_submit(move || {
            let Some(p) = me.upgrade() else { return };
            // a user name of spaces only is refused before the password leaves its box
            if !crate::login::user_ok(p.win.get_login_user().as_str()) {
                p.win.set_login_user("".into());
                return;
            }
            let password = p.win.get_login_pass().to_string();
            p.win.set_login_pass("".into());
            let Some(d) = p.download() else { return };
            let ww = p.win.as_weak();
            crate::login::submit(&d, p.win.get_login_user().as_str(), password, p.win.get_login_for_site(), move || {
                if let Some(w) = ww.upgrade() {
                    w.set_login_user("".into());
                }
            });
        });
        let me = Rc::downgrade(self);
        w.on_login_cancel(move || {
            let Some(p) = me.upgrade() else { return };
            p.win.set_login_pass("".into());
            p.win.set_login_user("".into());
            p.win.set_login_for_site(false);
            crate::login::cancel(p.id);
        });
        w.on_login_proxy_settings(|| crate::options::open(Some("proxy")));
        let me = Rc::downgrade(self);
        w.on_open_folder(move || {
            if let Some(d) = me.upgrade().and_then(|p| p.download()) {
                crate::shellops::show_in_folder(&d.destination);
            }
        });
    }

    fn choose(self: &Rc<Self>, tab: &str) {
        if *self.tab.borrow() != tab {
            *self.tab.borrow_mut() = tab.to_string();
            self.win.invoke_reset_scroll();
            self.editing.set(false);
            self.renaming.set(None);
        }
        self.render();
        // its live lists at once, not after the first interval
        self.seconds.set(0);
        self.live();
    }

    fn read_details(self: &Rc<Self>) {
        let core = app::core();
        let id = DownloadId(self.id);
        let me = Rc::downgrade(self);
        app::spawn(async move { core.get_download(id).await }, move |d| {
            if let Some(p) = me.upgrade() {
                *p.details.borrow_mut() = d;
                p.details_at.set(crate::progress::unix_now_ms());
                p.render();
            }
        });
    }

    fn sample(&self) {
        let Some(d) = self.download() else { return };
        if !is_running(&d) {
            // a paused, queued or waiting download's Elapsed runs to now: it moves each second too
            if *self.tab.borrow() == "transfer" && elapsed_runs(d.state) {
                self.render();
            }
            return;
        }
        {
            let mut s = self.samples.borrow_mut();
            s.push_back(d.speed_bps);
            while s.len() > SAMPLES {
                s.pop_front();
            }
        }
        if *self.tab.borrow() == "transfer" {
            self.render();
        }
    }

    fn render(&self) {
        let t = app::lang();
        let Some(d) = self.download() else {
            self.win.set_missing(true);
            self.win.set_gone(t.s(if crate::windows::main().is_some() { "props.gone" } else { "table.loading" }).into());
            self.win.set_name("".into());
            return;
        };
        self.win.set_missing(false);
        self.win.set_name(d.file_name.as_str().into());
        self.win.set_state(t.s(transfer_status(&d).def().label).into());
        self.win.set_can_open(crate::commands::allows(&d, "open"));
        // the scan line, when the scan is not clean
        let scan = if d.state == DownloadState::Completed { scan_view(&d) } else { None };
        match scan.filter(|s| s.tone != Tone::Ok) {
            Some(s) => {
                self.win.set_scan_line(t.s(s.label).into());
                self.win.set_scan_sub(s.reason.map(|r| t.s(r)).unwrap_or_default().into());
                self.win.set_scan_tone(match s.tone {
                    Tone::Warn => 1,
                    Tone::Error => 2,
                    _ => 0,
                });
                self.win.set_can_rescan(crate::commands::allows(&d, "rescan"));
            }
            None => {
                self.win.set_scan_line("".into());
                self.win.set_scan_sub("".into());
            }
        }
        // the sections this download has; an asked-for one it lacks shows the first
        let tabs: Vec<PropTab> = tabs_for(&d).into_iter().map(|(id, label, icon)| PropTab { id: id.into(), label: t.s(label).into(), icon }).collect();
        let current = tabs.iter().position(|x| x.id.as_str() == self.tab.borrow().as_str()).unwrap_or(0);
        sync(&self.tabs, tabs);
        self.win.set_current(current as i32);
        let tab = self.tabs.row_data(current).map(|x| x.id.to_string()).unwrap_or_default();
        let details = self.details.borrow();
        self.win.set_section(tab.as_str().into());
        // an HTTP download's telemetry: its last event's while it runs, else its details'
        let running = is_running(&d);
        let live = self.live_net.borrow();
        let (vb, per_interface) = telemetry_of(running, live.as_ref(), details.as_ref());
        let nets = if tab == "network" { network_lines(running, vb, per_interface, &|id| crate::windows::main().and_then(|m| m.interface_kind(id)), &t) } else { Vec::new() };
        self.win.set_nets_note(match tab.as_str() {
            "network" if nets.is_empty() => t.s(if running { "props.networkWaiting" } else { "props.networkNone" }).into(),
            _ => "".into(),
        });
        // by content: each row's cells are a new model each time, equal only to itself
        sync_by(&self.nets, nets, same_line);
        // Connections' requests: collected by the Core only while this section shows them
        let connections = tab == "connections";
        self.ask_requests(connections);
        sync_by(&self.reqs, if connections { request_lines(running, vb, &t) } else { Vec::new() }, same_line);
        self.win.set_reqs_note(if connections { request_note(running, vb, &t).into() } else { "".into() });
        let (rows, graph) = match tab.as_str() {
            "transfer" => (transfer_rows(&d, details.as_ref(), self.details_at.get(), crate::progress::unix_now_ms(), &t), true),
            "connections" => (connection_rows(&d, vb, &t), false),
            "network" => (Vec::new(), false),
            "files" => (Vec::new(), false),
            "peers" => (peer_rows(&d, details.as_ref(), &t), false),
            "trackers" => (tracker_rows(details.as_ref(), &t), false),
            "seeding" => (seeding_rows(&d, &t), false),
            _ => (general_rows(&d, details.as_ref(), &t), false),
        };
        sync(&self.rows, rtl_base(rows, &t));
        self.win.set_graph(graph);
        self.win.set_graph_path(if graph { graph_path(&self.samples.borrow()).into() } else { "".into() });
        // the selects' choices
        self.win.set_priorities(ModelRc::new(VecModel::from(PRIORITIES.iter().map(|p| SharedString::from(t.s(priority_key(*p)))).collect::<Vec<_>>())));
        self.win.set_priority(PRIORITIES.iter().position(|p| *p == d.priority).unwrap_or(1) as i32);
        let limits = limit_choices(d.limit_bps);
        self.win.set_limits(ModelRc::new(VecModel::from(limits.iter().map(|l| SharedString::from(l.map(|b| t.limit_speed(b)).unwrap_or_else(|| t.s("speed.unlimited")))).collect::<Vec<_>>())));
        self.win.set_limit(limits.iter().position(|l| *l == d.limit_bps).unwrap_or(0) as i32);
        *self.limits.borrow_mut() = limits;
        sync(&self.exports, if tab == "general" { export_rows(&d, &t) } else { Vec::new() });
        self.render_login(&d, &tab, &t);
        self.render_torrent(&d, details.as_ref(), &tab, &t);
    }
}

impl Pw {
    /// General's login box while the download waits for a login (RC2 issue
    /// 07); gone, its boxes are emptied: nothing typed stays in the window.
    fn render_login(&self, d: &DownloadSummary, tab: &str, t: &I18n) {
        let v = if tab == "general" { crate::login::current(d, t) } else { crate::login::View::default() };
        if !v.shown {
            self.win.set_login_pass("".into());
            if crate::login::wait_of(d).is_none() {
                self.win.set_login_user("".into());
                self.win.set_login_for_site(false);
            }
        }
        self.win.set_login_shown(v.shown);
        self.win.set_login_proxy(v.proxy);
        self.win.set_login_busy(v.busy);
        self.win.set_login_can_cancel(v.can_cancel);
        self.win.set_login_help(v.help.into());
        self.win.set_login_site(v.site.into());
        self.win.set_login_note(v.note.into());
    }
}

/// A command the Core refused for download `id` is said, never dropped.
fn refused_or<E: Into<crate::error::UiError> + Send + 'static>(id: u64, fut: impl std::future::Future<Output = Result<(), E>> + Send + 'static) {
    app::spawn(fut, move |r| {
        if let Err(e) = r {
            failed(id, &e.into());
        }
    });
}

/// Update a model in place: rows that did not change keep their elements (a
/// select stays open, the keyboard stays where it was).
fn sync<T: Clone + PartialEq + 'static>(m: &VecModel<T>, want: Vec<T>) {
    sync_by(m, want, |a, b| a == b)
}

/// [`sync`] with rows compared by `same`: a row the model holds that is the
/// same as the one wanted is left as it is (its elements are not made again).
fn sync_by<T: Clone + 'static>(m: &VecModel<T>, want: Vec<T>, same: impl Fn(&T, &T) -> bool) {
    for (i, r) in want.iter().enumerate() {
        if i < m.row_count() {
            if !m.row_data(i).is_some_and(|x| same(&x, r)) {
                m.set_row_data(i, r.clone());
            }
        } else {
            m.push(r.clone());
        }
    }
    while m.row_count() > want.len() {
        m.remove(m.row_count() - 1);
    }
}

/// Two table lines say the same: their texts and every cell (a `ModelRc`
/// compares by the model, not its rows: a new one is never equal to the last;
/// batch 2 review: every Network and Peers row was set again on each render).
fn same_line(a: &PeerLine, b: &PeerLine) -> bool {
    a.address == b.address && a.detail == b.detail && a.cells.row_count() == b.cells.row_count() && a.cells.iter().zip(b.cells.iter()).all(|(x, y)| x == y)
}

/// The Volt Boost telemetry and per-network bytes Connections and Network
/// show: the last progress event's while the download runs (`live`, cleared
/// at every change of state), else the Core's details; never a stopped run's
/// live figures.
fn telemetry_of<'a>(running: bool, live: Option<&'a (Option<VoltBoostTelemetry>, Vec<InterfaceContribution>)>, details: Option<&'a DownloadDetails>) -> (Option<&'a VoltBoostTelemetry>, &'a [InterfaceContribution]) {
    match live.filter(|_| running) {
        Some((vb, per)) => (vb.as_ref(), per.as_slice()),
        None => (details.and_then(|x| x.volt_boost.as_ref()), details.map(|x| x.per_interface.as_slice()).unwrap_or_default()),
    }
}

/// `tabsFor`: the sections a download has. An HTTP download has its
/// Connections and Network; a torrent has its files, peers and trackers; one
/// the engine runs (not fetched for it by a debrid account) gives back, and
/// has Seeding.
pub fn tabs_for(d: &DownloadSummary) -> Vec<(&'static str, &'static str, i32)> {
    let torrent = crate::model::protocol_group(d) == "torrent";
    // `connections` and `multiLink` are HTTP's (model/transfer.ts HTTP_CAPS): FTP, media and a torrent have neither
    let http = matches!(crate::columns::protocol_id(d), "http" | "https");
    TABS.iter()
        .copied()
        .filter(|(id, _, _)| match *id {
            "connections" | "network" => http,
            "files" | "peers" | "trackers" => torrent,
            "seeding" => torrent && d.torrent.is_some(),
            _ => true,
        })
        .collect()
}

/// `transferStatusOf`: the transfer's own status, whatever its scan says.
fn transfer_status(d: &DownloadSummary) -> crate::model::Status {
    use crate::model::Status::*;
    let st = crate::model::status_of(d, None);
    if matches!(st, Threat | Scanning | ScanUnverified) {
        let mut x = d.clone();
        x.scan = None;
        return crate::model::status_of(&x, None);
    }
    st
}

fn priority_key(p: Priority) -> &'static str {
    match p {
        Priority::High => "priority.high",
        Priority::Low => "priority.low",
        _ => "priority.normal",
    }
}

/// SpeedLimitSelect: Unlimited, the presets, and a value of its own among them.
fn limit_choices(current: Option<u64>) -> Vec<Option<u64>> {
    let mut v: Vec<u64> = crate::commands::SPEED_PRESETS.to_vec();
    if let Some(c) = current.filter(|c| !v.contains(c)) {
        v.push(c);
        v.sort_unstable();
    }
    std::iter::once(None).chain(v.into_iter().map(Some)).collect()
}

/// The cells' direction (td under dir=rtl): a value with no letter of its own
/// (a date, a dash) reads right to left in Arabic and Farsi. A left-to-right
/// run (`ltr`, a path) keeps its own.
fn rtl_base(rows: Vec<PropRow>, t: &I18n) -> Vec<PropRow> {
    if !t.rtl() {
        return rows;
    }
    rows.into_iter()
        .map(|mut r| {
            if matches!(r.kind, 0 | 1 | 5) && !r.v.starts_with('\u{2066}') {
                r.v = format!("\u{200F}{}", r.v).into();
            }
            r
        })
        .collect()
}

fn row(k: String, v: String) -> PropRow {
    PropRow { k: k.into(), v: v.into(), kind: 0, lead: "".into(), detail: "".into() }
}

/// `splitPath`: what leads to a path's last part (separator kept), and that part.
pub fn split_path(path: &str) -> (&str, &str) {
    match path.rfind(['\\', '/']) {
        Some(at) if at + 1 < path.len() => (&path[..=at], &path[at + 1..]),
        _ => ("", path),
    }
}

fn snake(v: impl serde::Serialize) -> String {
    serde_json::to_value(v).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// General: what it is, where it went, how it runs (`General`).
pub fn general_rows(d: &DownloadSummary, details: Option<&DownloadDetails>, t: &I18n) -> Vec<PropRow> {
    let waiting = d.waiting.as_ref().map(snake).unwrap_or_default();
    let queued = d.state == DownloadState::Queued;
    // a download waiting to try again, or for a login, still has the failure it waits after
    let waiting_to_retry = queued && matches!(waiting.as_str(), "retrying" | "offline" | "credentials");
    // the name as a <bdi>: its own direction
    let mut v = vec![row(t.s("props.fileName"), if t.rtl() { format!("\u{2068}{}\u{2069}", d.file_name) } else { d.file_name.clone() }), row(t.s("props.status"), t.s(crate::model::status_of(d, None).def().label))];
    if let Some(e) = d.error.as_ref().filter(|_| matches!(d.state, DownloadState::Failed | DownloadState::Cancelled) || waiting_to_retry) {
        v.push(PropRow { kind: 1, detail: e.message.as_str().into(), ..row(t.s("props.error"), t.s(download_error_key(e))) });
    }
    let until = d.waiting_until_unix_ms.map(|ms| crate::dates::date_time(ms as i64, t.locale));
    let next = if !queued {
        None
    } else {
        match waiting.as_str() {
            "credentials" => None,
            "scheduled" if until.is_some() => Some(t.t("status.waitingReason.scheduledAt", &[("time", until.as_deref().unwrap_or_default().into())])),
            "quota" => Some(match &until {
                Some(u) => t.t("status.waitingReason.quotaUntil", &[("time", u.as_str().into())]),
                None => t.s("status.waitingReason.quota"),
            }),
            "excluded_route" => Some(t.s("status.waitingReason.excludedRoute")),
            _ if waiting_to_retry => Some(match d.retry.as_ref().and_then(|r| r.next_at_unix_ms.map(|ms| (r.attempt, ms))) {
                Some((attempt, ms)) => {
                    let time = crate::dates::date_time(ms as i64, t.locale);
                    t.t("status.waitingReason.retryAt", &[("attempt", (attempt as i64).into()), ("time", time.as_str().into())])
                }
                None => t.s("status.waitingReason.offline"),
            }),
            _ => None,
        }
    };
    if let Some(n) = next {
        v.push(row(t.s(if matches!(waiting.as_str(), "retrying" | "offline") { "props.nextRetry" } else { "props.whyWaiting" }), n));
    }
    v.push(row(t.s("props.size"), d.total_bytes.map(|b| t.ltr(&t.bytes(b))).unwrap_or_else(|| t.s("props.unknown"))));
    // the list's and the Progress window's fraction: 100 % only once Completed
    let pct = d.total_bytes.filter(|b| *b > 0).and_then(|_| crate::model::fraction(d)).map(|f| format!(" ({})", t.percent(f))).unwrap_or_default();
    v.push(row(t.s("props.downloaded"), t.ltr(&format!("{}{pct}", t.bytes(d.downloaded_bytes)))));
    let (lead, last) = split_path(&d.destination);
    v.push(PropRow { kind: 2, lead: lead.into(), ..row(t.s("props.saveTo"), last.to_string()) });
    // a server only where there is one: a torrent or magnet link has none
    if let Some(h) = host(&d.url) {
        v.push(row(t.s("props.host"), t.ltr(&h)));
    }
    let (cats, queues, _) = crate::windows::main().and_then(|m| m.snapshot_view()).unwrap_or_default();
    v.push(row(t.s("props.category"), cats.into_iter().find(|c| c.0 == d.category).map(|c| c.1).unwrap_or_else(|| d.category.clone())));
    v.push(row(t.s("props.queue"), queues.into_iter().find(|q| q.0 == d.queue_id).map(|q| q.1).unwrap_or_else(|| "—".into())));
    v.push(if crate::commands::allows(d, "setPriority") { PropRow { kind: 3, ..row(t.s("priority.label"), t.s(priority_key(d.priority))) } } else { row(t.s("priority.label"), t.s(priority_key(d.priority))) });
    let limit = d.limit_bps.map(|b| t.ltr(&t.limit_speed(b))).unwrap_or_else(|| t.s("speed.unlimited"));
    v.push(if crate::commands::allows(d, "setLimit") { PropRow { kind: 4, ..row(t.s("props.speedLimit"), limit) } } else { row(t.s("props.speedLimit"), limit) });
    v.push(row(t.s("props.added"), crate::dates::date_time(d.created_at_unix as i64 * 1000, t.locale)));
    v.push(row(t.s("props.protocol"), t.s(&format!("protocol.{}", crate::columns::protocol_id(d)))));
    // range support is an HTTP server's answer; a torrent resumes by its pieces
    if crate::model::protocol_group(d) != "torrent" {
        let r = match details {
            None => "props.unknown",
            Some(x) if !x.range_capable => "props.resumeNo",
            Some(_) if d.restarts_on_resume => "props.resumeRestarts",
            Some(_) => "props.resumeYes",
        };
        v.push(row(t.s("props.resume"), t.s(r)));
    }
    v.extend(details.map(|x| integrity_rows(d, x, t)).unwrap_or_default());
    if !d.tags.is_empty() {
        v.push(row(t.s("props.tags"), d.tags.join(", ")));
    }
    // `ruleRows`: each field a rule set, and which rule
    for r in details.map(|x| x.rules_applied.as_slice()).unwrap_or_default() {
        v.push(row(t.s(&format!("rules.field.{}", snake(&r.field))), t.t("rules.setBy", &[("name", r.name.as_str().into()), ("version", (r.version as i64).into())])));
    }
    v
}

/// What the file was checked against and by whose word, or that it was not
/// (F05, F07). Never what a scan said: that has its own line. A finished
/// download nothing is recorded for (an older one) is "not verified", and no
/// more is said of it.
fn integrity_rows(d: &DownloadSummary, x: &DownloadDetails, t: &I18n) -> Vec<PropRow> {
    use voltget_app_api::{ChecksumTrust, FileConsistency as C};
    let done = d.state == DownloadState::Completed;
    let verdict = |v: String| row(t.s("integrity.verdict"), v);
    if d.torrent.is_some() && !by_debrid(Some(x)) {
        let mut v = Vec::new();
        if done {
            v.push(verdict(t.s("integrity.pieces")));
            // complete, and part of it could not be confirmed (F06): the Core's own words
            if let Some(why) = x.torrent.as_ref().and_then(|d| d.unconfirmed.clone()) {
                v.push(PropRow { kind: 1, detail: why.into(), ..row(t.s("integrity.transfer"), t.t("torrent.unconfirmed", &[("name", d.file_name.as_str().into())])) });
            }
        }
        return v;
    }
    let mut v = Vec::new();
    if let Some(c) = &x.checksum {
        let name = match c.spec.algorithm {
            voltget_app_api::ChecksumAlgorithm::Sha256 => "SHA-256",
            voltget_app_api::ChecksumAlgorithm::Sha512 => "SHA-512",
            voltget_app_api::ChecksumAlgorithm::Md5 => "MD5",
        };
        v.push(verdict(match c.verified {
            Some(true) => t.s("integrity.matched"),
            Some(false) => t.s("integrity.mismatch"),
            None if done => t.s("integrity.transfer.unverified"),
            None => t.s("integrity.notYet"),
        }));
        v.push(row(t.t("integrity.expected", &[("algorithm", name.into())]), t.ltr(&c.spec.value)));
        if let Some(a) = c.actual.as_ref().filter(|_| c.verified == Some(false)) {
            v.push(row(t.s("integrity.actual"), t.ltr(a)));
        }
        v.push(row(t.s("integrity.trust"), t.s(match c.spec.trust {
            ChecksumTrust::User => "integrity.trustUser",
            ChecksumTrust::SameSource => "integrity.trustSameSource",
        })));
        return v;
    }
    if !done {
        return v;
    }
    let (said, transfer) = match &x.consistency {
        Some(C::DigestVerified) => ("integrity.server", None),
        Some(C::ValidatorConsistent) => ("integrity.none", Some("integrity.transfer.validator")),
        Some(C::SampleConsistent) => ("integrity.none", Some("integrity.transfer.sample")),
        Some(C::OneResponse) => ("integrity.none", Some("integrity.transfer.oneResponse")),
        Some(C::Unverified { .. }) => ("integrity.none", Some("integrity.transfer.unverified")),
        None => ("integrity.none", None),
    };
    v.push(verdict(t.s(said)));
    if let Some(k) = transfer {
        v.push(row(t.s("integrity.transfer"), t.s(k)));
    }
    v
}

/// Transfer (`Transfer`, RC2 issue 04): its speed now; from the Core's own
/// record of every run, never what this window happened to see: the average
/// over the time it transferred, its peak, that time, and the time since it
/// first started; an HTTP download's requests in flight against Volt Boost's
/// target; time left, what is in and what is left, and how far it is.
/// `details` is the Core's reading, taken at `read_ms` (Unix ms); `now_ms`
/// carries a running run's time on between readings. A value the Core has not
/// given is a dash, never 0; nothing live (speed, requests, time left) for a
/// download that does not run or is finishing (Verifying: every byte is in,
/// and the Core saves, checks and publishes it; RC2 issue 11). Time
/// transferring stops at the last byte; the finishing time follows it
/// ("0:24, plus 0:11 finishing") once it is a second or more.
pub fn transfer_rows(d: &DownloadSummary, details: Option<&DownloadDetails>, read_ms: u64, now_ms: u64, t: &I18n) -> Vec<PropRow> {
    let running = is_running(d);
    // finishing runs, but moves nothing: no speed, requests or time left
    let moving = running && d.state != DownloadState::Verifying;
    let dash = || "—".to_string();
    let rate = |bps: u64| t.ltr(&t.rate(bps));
    // the clock left to right; past 99 h the words in the reader's direction, only the numbers isolated
    let time = |secs: u64| crate::progress::span_ltr(secs, t);
    // the same rounding as the completion window's "Completed in", and its finishing
    let transferring = transfer_ms(details, running, read_ms, now_ms).map(|ms| {
        let secs = time(crate::progress::whole_secs(ms));
        match crate::progress::finishing_shown(finishing_ms(details, running, read_ms, now_ms)) {
            Some(f) => t.t("props.timeWithFinishing", &[("time", secs.into()), ("finishing", time(crate::progress::whole_secs(f)).into())]),
            None => secs,
        }
    });
    let mut v = vec![
        row(t.s("props.speedNow"), if moving { rate(d.speed_bps) } else { dash() }),
        row(t.s("props.speedAverage"), details.and_then(average_bps).map(rate).unwrap_or_else(dash)),
        row(t.s("props.speedPeak"), details.and_then(|x| x.peak_bps).map(rate).unwrap_or_else(dash)),
        row(t.s("props.timeTransferring"), transferring.unwrap_or_else(dash)),
        row(t.s("props.elapsed"), elapsed_secs(d, details, now_ms).map(time).unwrap_or_else(dash)),
    ];
    // requests, not sockets: over HTTP/2 several share one (More Details says both)
    if crate::model::protocol_group(d) != "torrent" {
        let level = details.and_then(|x| x.volt_boost.as_ref()).filter(|_| moving).map(|b| crate::progress::connection_level(b.active_connections, b.target_connections, t));
        v.push(row(t.s("progress.requestsLevel"), level.unwrap_or_else(dash)));
    }
    v.extend([
        // past the 99 hours of the clock still a time, never an empty cell
        row(t.s("props.eta"), d.eta_seconds.filter(|_| moving).map(time).unwrap_or_else(dash)),
        row(t.s("props.downloaded"), t.ltr(&t.bytes(d.downloaded_bytes))),
        row(t.s("props.remaining"), d.total_bytes.map(|b| t.ltr(&t.bytes(b.saturating_sub(d.downloaded_bytes)))).unwrap_or_else(|| t.s("props.unknown"))),
        row(t.s("props.progress"), d.total_bytes.filter(|b| *b > 0).and_then(|_| crate::model::fraction(d)).map(|f| t.percent(f)).unwrap_or_else(dash)),
    ]);
    v
}

/// The download's honest average: the bytes it moved from the network over
/// exactly the runs the Core timed (`transfer_bytes / transfer_millis`), over
/// a second at least. `None` when either is not known (a media or debrid
/// run, a record from before they were kept).
fn average_bps(x: &DownloadDetails) -> Option<u64> {
    let (bytes, ms) = (x.transfer_bytes?, x.transfer_millis?);
    (ms >= 1000).then(|| (bytes as u128 * 1000 / ms as u128) as u64)
}

/// The time it has transferred, in ms: the Core's reading (every run, the one
/// going on included up to it), plus the time since the reading while that
/// run still transfers. Not while it is finishing: its last byte is in.
fn transfer_ms(x: Option<&DownloadDetails>, running: bool, read_ms: u64, now_ms: u64) -> Option<u64> {
    let x = x?;
    let ms = x.transfer_millis?;
    let live = running && x.run_started_unix_ms.is_some() && x.finishing_since_unix_ms.is_none();
    Some(if live { ms + now_ms.saturating_sub(read_ms) } else { ms })
}

/// The time its finishing work has taken, in ms (RC2 issue 11): the Core's
/// reading, plus the time since it while the run is finishing. `None` when
/// the Core never measured one: unknown, never 0.
fn finishing_ms(x: Option<&DownloadDetails>, running: bool, read_ms: u64, now_ms: u64) -> Option<u64> {
    let x = x?;
    let ms = x.finishing_millis?;
    Some(if running && x.finishing_since_unix_ms.is_some() { ms + now_ms.saturating_sub(read_ms) } else { ms })
}

/// From its first start to its completion, or to now while it is not
/// finished; a failed or cancelled one's to the change of state that ended
/// it. Pauses and waits included: it is not the time transferring. A failed
/// or cancelled one whose record does not end in that state yet (the Core
/// writes it on its own task, so a reading can come first) has no Elapsed
/// until it does: a dash, never a time cut short (batch 2 review).
fn elapsed_secs(d: &DownloadSummary, x: Option<&DownloadDetails>, now_ms: u64) -> Option<u64> {
    let x = x?;
    let start = x.started_at_unix?;
    let end = match d.state {
        DownloadState::Completed => x.completed_at_unix?,
        DownloadState::Failed | DownloadState::Cancelled => x.history.last().filter(|h| h.state == d.state)?.at_unix,
        _ => now_ms / 1000,
    };
    Some(end.saturating_sub(start))
}

/// Elapsed runs to now in this state (the window shows it moving).
fn elapsed_runs(state: DownloadState) -> bool {
    !matches!(state, DownloadState::Completed | DownloadState::Failed | DownloadState::Cancelled)
}

/// `props.boost.*`: Volt Boost's state in words.
fn boost_key(s: VoltBoostState) -> &'static str {
    match s {
        VoltBoostState::Active => "props.boost.active",
        VoltBoostState::Standby => "props.boost.standby",
        VoltBoostState::SingleConnection => "props.boost.single_connection",
        VoltBoostState::Unavailable => "props.boost.unavailable",
    }
}

/// Connections (`Connections`, RC2 issue 10): an HTTP download's acceleration
/// and Volt Boost's state, then the facts More Details shows, in its words:
/// useful and wire speed, efficiency, redundant traffic, requests in flight
/// against the target (requests, not sockets: over HTTP/2 several share one),
/// byte ranges assigned, the sockets the transport has open, the last level
/// change. From `vb` (the last event's while it runs, the Core's details
/// otherwise); what the Core has not given, and anything live of a download
/// that does not run, is a dash, never 0. Each request in flight is a row of
/// the table below them ([`request_lines`]).
pub fn connection_rows(d: &DownloadSummary, vb: Option<&VoltBoostTelemetry>, t: &I18n) -> Vec<PropRow> {
    let running = is_running(d);
    let dash = || "—".to_string();
    let mut v = vec![
        row(
            t.s("props.acceleration"),
            vb.map(|b| t.s(if b.mode == Acceleration::SingleConnection { "options.connections.single" } else { "options.connections.automatic" })).unwrap_or_else(dash),
        ),
        row(t.s("props.boostState"), vb.filter(|_| running).map(|b| t.s(boost_key(b.state))).unwrap_or_else(dash)),
    ];
    // More Details' own rows past its first two (downloaded and remaining: Transfer has them)
    v.extend(crate::progress::detail_rows(d, running, vb, None, t).into_iter().skip(2).map(|(k, x)| row(k, x)));
    v
}

/// Network (`NetworkTab`, RC2 issue 10): one row per network an HTTP download
/// was given, as Volt Boost reports it: the name and local address, its kind,
/// its state (More Details' words; a degraded one says so), its OWN speed,
/// its share of what they carry together, the requests in flight on it
/// against its target, what it has transferred, its errors, and its failovers
/// and rejoins. While the download does not run, each network it used with
/// what it transferred and dashes for the rest (none of it is live). Cells
/// are `props.slint` NetCols' nine; `kind_of` names a kind the event did not.
/// Each network's speed is the Core's own figure for it (its useful bytes
/// over three seconds), as in the event: the Progress window smooths its
/// networks for its graph, this table does not, so the two can differ for a
/// moment (the total, "Speed now", is the list's in both).
pub fn network_lines(running: bool, vb: Option<&VoltBoostTelemetry>, per_interface: &[InterfaceContribution], kind_of: &dyn Fn(u32) -> Option<String>, t: &I18n) -> Vec<PeerLine> {
    let dash = || "—".to_string();
    let count = |n: u64| t.ltr(&t.num(n as f64, 0));
    let vb = vb.filter(|_| running);
    let mut nets = crate::progress::nets_from(vb, per_interface);
    for n in nets.iter_mut().filter(|n| n.kind.is_empty()) {
        n.kind = kind_of(n.id).unwrap_or_default();
    }
    let shared = crate::progress::network_rows(&nets, t);
    nets.iter()
        .zip(shared)
        .map(|(n, l)| {
            let link = vb.and_then(|b| b.interfaces.iter().find(|i| i.interface_id == n.id));
            // the name as a <bdi>, its address left to right after it
            let name = if t.rtl() { format!("\u{2068}{}\u{2069}", n.name) } else { n.name.clone() };
            let first = if l.ip.is_empty() { name } else { format!("{name} {}", l.ip) };
            // degraded is said whether it carries now or has stalled (batch 2 review: a
            // stalled one read "Idle" beside its requests in flight); a network out or
            // busy getting ready says that instead
            let state = match link {
                Some(i) if i.state == "degraded" && matches!(l.tone, crate::progress::Tone::Active | crate::progress::Tone::Idle) => t.s("props.link.degraded"),
                _ => l.state.clone(),
            };
            let cells: Vec<String> = if running {
                vec![
                    first,
                    l.kind.clone(),
                    state.clone(),
                    l.speed.clone(),
                    l.share.clone(),
                    // requests in flight on it, against what Volt Boost allows it now
                    match (link, n.connections) {
                        (Some(i), _) if i.target_connections > 0 => t.ltr(&format!("{} / {}", t.num(i.connections as f64, 0), t.num(i.target_connections as f64, 0))),
                        (_, Some(c)) => count(c as u64),
                        _ => dash(),
                    },
                    t.ltr(&t.bytes(n.bytes)),
                    link.map(|i| count(i.errors)).unwrap_or_else(dash),
                    link.map(|i| t.ltr(&format!("{} / {}", t.num(i.failovers as f64, 0), t.num(i.rejoins as f64, 0)))).unwrap_or_else(dash),
                ]
            } else {
                vec![first, l.kind.clone(), dash(), dash(), dash(), dash(), t.ltr(&t.bytes(n.bytes)), dash(), dash()]
            };
            let mut said = vec![n.name.clone()];
            said.extend(n.ip.clone());
            if running {
                said.push(state);
            }
            PeerLine { address: n.name.as_str().into(), detail: said.join(" · ").into(), cells: ModelRc::new(VecModel::from(cells.into_iter().map(SharedString::from).collect::<Vec<_>>())) }
        })
        .collect()
}

/// Connections' table (RC2 issue 10): each request in flight, one row per
/// segment as the Core lists them while this section shows them (in file
/// order, at most 256): its number, the network carrying it, its byte range,
/// what it received of it, its own speed, its protocol, how long it has been
/// open and since it last delivered. Requests, not sockets. Only a running
/// download's, from its last progress event; cells are `props.slint`
/// ReqCols' eight, every number left to right isolated.
pub fn request_lines(running: bool, vb: Option<&VoltBoostTelemetry>, t: &I18n) -> Vec<PeerLine> {
    let Some(vb) = vb.filter(|_| running) else { return Vec::new() };
    let dash = || "—".to_string();
    vb.requests
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let net = vb.interfaces.iter().find(|n| n.interface_id == r.interface_id).map(|n| n.name.clone());
            let shown = match &net {
                Some(n) if t.rtl() => format!("\u{2068}{n}\u{2069}"),
                Some(n) => n.clone(),
                None => dash(),
            };
            let len = r.range_end.saturating_sub(r.range_start);
            let cells = vec![
                t.ltr(&t.num((i + 1) as f64, 0)),
                shown,
                t.ltr(&format!("{} – {}", t.bytes(r.range_start), t.bytes(r.range_end))),
                t.ltr(&format!("{} / {}", t.bytes(r.received_bytes.min(len)), t.bytes(len))),
                r.speed_bps.map(|b| t.ltr(&t.rate(b))).unwrap_or_else(dash),
                match r.http.as_deref() {
                    Some("http/1.1") => t.ltr("HTTP/1.1"),
                    Some("h2") => t.ltr("HTTP/2"),
                    Some("h3") => t.ltr("HTTP/3"),
                    _ => dash(),
                },
                t.ltr(&t.duration(r.age_ms / 1000)),
                t.ltr(&t.duration(r.idle_ms / 1000)),
            ];
            let mut said = vec![format!("{} {}", t.s("props.req.segment"), t.num((i + 1) as f64, 0))];
            said.extend(net);
            said.push(cells[3].clone());
            PeerLine {
                address: format!("{}:{}", r.range_start, r.interface_id).into(),
                detail: said.join(" · ").into(),
                cells: ModelRc::new(VecModel::from(cells.into_iter().map(SharedString::from).collect::<Vec<_>>())),
            }
        })
        .collect()
}

/// What Connections says under its table: the requests are listed while the
/// download runs; none yet (the first reading after the table opened, or a
/// download that is not split); or the first of more than are listed.
pub fn request_note(running: bool, vb: Option<&VoltBoostTelemetry>, t: &I18n) -> String {
    let shown = vb.filter(|_| running).map_or(0, |b| b.requests.len());
    match vb.filter(|_| running) {
        None => t.s("props.requestsNotRunning"),
        Some(_) if shown == 0 => t.s("props.requestsNone"),
        Some(b) if b.active_segments > shown => t.t("props.requestsMore", &[("shown", shown.into()), ("total", b.active_segments.into())]),
        Some(_) => String::new(),
    }
}

/// `Graph`: the samples as one line across 480 x 64, its top the highest.
pub fn graph_path(samples: &VecDeque<u64>) -> String {
    if samples.len() < 2 {
        return String::new();
    }
    let max = samples.iter().copied().max().unwrap_or(0).max(1) as f64;
    let last = (samples.len() - 1) as f64;
    samples
        .iter()
        .enumerate()
        .map(|(i, v)| format!("{}{:.1},{:.1}", if i == 0 { "M" } else { " L" }, i as f64 / last * 480.0, 64.0 - (*v as f64 / max) * 60.0 - 2.0))
        .collect()
}

/// `host`: the URL's host name, when it has one.
fn host(u: &str) -> Option<String> {
    url::Url::parse(u).ok().and_then(|x| x.host_str().map(|h| h.trim_start_matches('[').trim_end_matches(']').to_string())).filter(|h| !h.is_empty())
}

// ── a download's failure, in the user's language (app/errors.ts) ──

/// `ERROR_CODES`: each specific failure the Core reports, by its stable code.
const ERROR_CODES: &[(&str, &str)] = &[
    ("unspecified", "error.download.internal"),
    ("cancelled", "error.download.cancelled"),
    ("internal", "error.download.internal"),
    ("invalid_url", "error.download.invalidRequest"),
    ("unsupported_scheme", "error.download.invalidRequest"),
    ("http_unauthorized", "error.download.authRequired"),
    ("http_forbidden", "error.http.forbidden"),
    ("http_not_found", "error.http.notFound"),
    ("http_gone", "error.http.gone"),
    ("http_rejected", "error.download.rejected"),
    ("http_range_not_satisfiable", "error.download.rejected"),
    ("http_server_error", "error.http.serverError"),
    ("http_throttled", "error.http.throttled"),
    ("http_protocol", "error.download.network"),
    ("ftp_not_logged_in", "error.download.authRequired"),
    ("dns_failed", "error.net.dns"),
    ("timeout", "error.download.network"),
    ("stalled", "error.download.network"),
    ("tls_failed", "error.net.tls"),
    ("connection_failed", "error.download.network"),
    ("no_adapter", "error.download.noInterface"),
    ("proxy_auth_rejected", "error.proxy.auth"),
    ("proxy_failed", "error.proxy.failed"),
    ("insecure_redirect", "error.security.insecureRedirect"),
    ("blocked_destination", "error.security.blockedDestination"),
    ("resource_changed", "error.download.resourceChanged"),
    ("integrity_mismatch", "error.download.integrity"),
    ("storage_failed", "error.download.storage"),
    ("resume_unusable", "error.download.storage"),
    ("torrent_invalid", "error.torrent.invalid"),
    ("torrent_unsafe_path", "error.torrent.unsafePath"),
    ("torrent_no_peers", "error.torrent.metadata"),
    ("torrent_proxy_no_discovery", "error.torrent.proxyNoDiscovery"),
    ("torrent_multi_wan_no_discovery", "error.torrent.multiWanNoDiscovery"),
    ("torrent_engine_failed", "error.torrent.engine"),
    ("torrent_already_added", "error.torrent.alreadyAdded"),
    ("torrent_secret_unavailable", "error.torrent.secretUnavailable"),
    ("debrid_not_connected", "error.debrid.notConnected"),
    ("debrid_token_rejected", "error.debrid.badToken"),
    ("debrid_not_permitted", "error.debrid.forbidden"),
    ("debrid_unsupported_host", "error.debrid.unsupportedHost"),
    ("debrid_host_unavailable", "error.debrid.hostUnavailable"),
    ("debrid_rate_limited", "error.debrid.rateLimited"),
    ("debrid_active_limit", "error.debrid.activeLimit"),
    ("debrid_refused", "error.debrid.refused"),
    ("debrid_unreachable", "error.debrid.unreachable"),
    ("debrid_malformed", "error.debrid.malformed"),
    ("debrid_unsupported", "error.debrid.unsupported"),
    ("debrid_source_invalid", "error.debrid.failedInvalid"),
    ("debrid_no_sources", "error.debrid.failedNoSources"),
    ("debrid_malware", "error.debrid.failedMalware"),
    ("debrid_content_refused", "error.debrid.failedRefused"),
    ("debrid_remote_error", "error.debrid.remoteFailed"),
    ("debrid_task_gone", "error.debrid.gone"),
    ("debrid_stalled", "error.debrid.stalled"),
    ("debrid_file_mismatch", "error.debrid.mismatch"),
    ("debrid_link_expired", "error.debrid.linkExpired"),
    ("media_unsupported", "error.download.unsupported"),
    ("media_drm_protected", "error.media.drmProtected"),
    ("media_no_audio_track", "error.download.unsupported"),
    ("media_unsafe_url", "error.media.unsafeUrl"),
    ("media_manifest_invalid", "error.media.manifest"),
    ("media_helper_missing", "error.download.needsHelper"),
    ("media_helper_rejected", "error.download.needsHelper"),
    ("media_helper_failed", "error.media.helperFailed"),
    ("media_extraction_failed", "error.download.rejected"),
    ("media_not_playable", "error.media.notPlayable"),
    ("media_mixed_content", "error.media.mixedContent"),
    ("media_not_a_stream", "error.media.notAStream"),
    ("media_choice_gone", "error.media.choiceGone"),
    ("media_live_nothing_captured", "error.media.nothingCaptured"),
    ("provider_failed", "error.provider.failed"),
    ("source_unresolved", "error.source.unresolved"),
    ("source_sign_in_required", "error.source.signIn"),
    ("source_needs_browser", "error.source.needsBrowser"),
];

/// `DOWNLOAD_ERROR`: the broad kind's sentence, when the code says nothing more.
fn kind_key(kind: &str) -> &'static str {
    match kind {
        "network" => "error.download.network",
        "rejected" => "error.download.rejected",
        "auth_required" => "error.download.authRequired",
        "resource_changed" => "error.download.resourceChanged",
        "storage" => "error.download.storage",
        "integrity" => "error.download.integrity",
        "no_interface" => "error.download.noInterface",
        "invalid_request" => "error.download.invalidRequest",
        "unsupported" => "error.download.unsupported",
        "needs_helper" => "error.download.needsHelper",
        "cancelled" => "error.download.cancelled",
        _ => "error.download.internal",
    }
}

/// `downloadError`: by its code, else by its kind; a certificate VoltGet
/// refused is said as that.
pub fn download_error_key(e: &voltget_app_api::DownloadError) -> &'static str {
    let code = snake(&e.code);
    if code == "tls_failed" && e.security.is_some() {
        return "error.net.certificate";
    }
    if code != "unspecified" {
        if let Some((_, k)) = ERROR_CODES.iter().find(|(c, _)| *c == code) {
            return k;
        }
    }
    kind_key(&snake(&e.kind))
}

// ── the scan (model/scanView.ts) ──

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Tone {
    Ok,
    Active,
    Warn,
    Error,
    Neutral,
}

pub(crate) struct ScanView {
    pub(crate) tone: Tone,
    pub(crate) label: &'static str,
    /// A second line: why, or what happened to the file.
    pub(crate) reason: Option<&'static str>,
    /// VoltGet's Open may be offered (the Core's scan gate still decides, SEC-05).
    pub(crate) can_open: bool,
}

/// `scanView`: `None` when the scan has nothing to say (no record: scanning
/// is off, or the scan has not been queued).
pub(crate) fn scan_view(d: &DownloadSummary) -> Option<ScanView> {
    let s = serde_json::to_value(d.scan.as_ref()?).ok()?;
    let f = |k: &str| s.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let (state, extracted) = (f("state"), f("extracted"));
    if state == "threat" || extracted == "threat" {
        let removed = s.get("removed").and_then(|v| v.as_bool()).unwrap_or(false);
        return Some(ScanView { tone: Tone::Error, label: if state == "threat" { "scan.threat" } else { "scan.extractedThreat" }, reason: removed.then_some("scan.threatRemoved"), can_open: false });
    }
    let v = |tone, label| Some(ScanView { tone, label, reason: None, can_open: true });
    match state.as_str() {
        "queued" | "scanning" => Some(ScanView { can_open: false, ..v(Tone::Active, "scan.scanning")? }),
        "clean" if matches!(extracted.as_str(), "queued" | "scanning") => v(Tone::Active, "scan.scanningExtracted"),
        "clean" => v(Tone::Ok, "scan.clean"),
        "failed" => {
            let reason = match f("fault").as_str() {
                "access_denied" => Some("scan.fault.accessDenied"),
                "missing" => Some("scan.fault.missing"),
                "process_failed" => Some("scan.fault.processFailed"),
                "timeout" => Some("scan.fault.timeout"),
                "unknown" => Some("scan.fault.unknown"),
                _ => None,
            };
            Some(ScanView { reason, ..v(Tone::Warn, "scan.failed")? })
        }
        "interrupted" => v(Tone::Warn, "scan.interrupted"),
        "changed" => v(Tone::Warn, "scan.changed"),
        "unavailable" => v(Tone::Neutral, "scan.unavailable"),
        "cancelled" => v(Tone::Neutral, "scan.notScanned"),
        _ => None,
    }
}

// ── its exports (Exports) ──

/// `exportActive` (tauri/cloud.ts).
fn export_active(state: &str) -> bool {
    matches!(state, "waiting" | "preparing" | "authenticating" | "uploading" | "verifying" | "retrying")
}

/// `KNOWN_ERRORS` (model/cloud.ts): an export failure's sentence.
fn export_error_key(code: &str) -> String {
    const KNOWN: [&str; 16] = [
        "not_configured", "auth_required", "quota_exceeded", "rate_limited", "invalid_destination", "too_large", "already_exists", "local_file_changed",
        "local_file", "mismatch", "temporary", "permanent", "cancelled", "destination_removed", "scan", "untrusted",
    ];
    if KNOWN.contains(&code) { format!("cloud.error.{code}") } else { "cloud.error.permanent".into() }
}

pub fn export_rows(d: &DownloadSummary, t: &I18n) -> Vec<ExportRow> {
    d.exports
        .iter()
        .map(|e| {
            let state = snake(&e.state);
            let mut st = t.s(&format!("export.state.{state}"));
            if export_active(&state) && e.total > 0 {
                st = format!("{st} {}", t.ltr(&t.percent(e.committed as f64 / e.total as f64)));
            }
            let mut notes = Vec::new();
            if state == "completed" && e.checked_by.is_some() {
                notes.push(t.s("export.verified"));
            }
            if e.local_removed {
                notes.push(t.s("export.localRemoved"));
            }
            if let Some(k) = &e.local_kept {
                notes.push(t.s(&format!("export.kept.{}", snake(k))));
            }
            let err = e.error.as_ref().filter(|_| state != "completed");
            ExportRow {
                seq: e.seq as i32,
                label: e.label.as_str().into(),
                state: st.into(),
                tone: if state == "completed" { 1 } else if matches!(state.as_str(), "failed" | "auth_required" | "quota_exceeded") { 2 } else { 0 },
                notes: notes.join(" · ").into(),
                error: err.map(|x| t.s(&export_error_key(&x.code))).unwrap_or_default().into(),
                detail: err.map(|x| x.message.as_str()).unwrap_or_default().into(),
                reconnect: state == "auth_required",
                cancel: export_active(&state) || state == "auth_required",
                // a removed service cannot be sent to again
                retry: matches!(state.as_str(), "failed" | "retrying" | "quota_exceeded" | "cancelled") && e.error.as_ref().map(|x| x.code.as_str()) != Some("destination_removed"),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary() -> DownloadSummary {
        serde_json::from_value(serde_json::json!({
            "id": 7, "url": "https://user:pw@example.com:8443/files/a.zip?token=x", "file_name": "a.zip",
            "destination": "C:\\Users\\me\\Downloads\\a.zip", "state": "completed", "total_bytes": 2048,
            "downloaded_bytes": 2048, "speed_bps": 0, "eta_seconds": null, "created_at_unix": 1_700_000_000,
            "error": null, "queue_id": 0, "category": "archives", "priority": "normal", "exports": []
        }))
        .expect("a summary")
    }

    #[test]
    fn every_core_error_code_has_a_sentence() {
        // a code the Core adds must not reach the user as a vaguer sentence by accident
        let src = include_str!("../../../crates/voltget-app-api/src/dto.rs");
        let body = src.split("pub enum ErrorCode {").nth(1).and_then(|s| s.split('}').next()).expect("ErrorCode");
        let t = I18n::new("en");
        let mut n = 0;
        for line in body.lines().map(str::trim).filter(|l| !l.starts_with("//") && !l.starts_with('#') && !l.is_empty()) {
            let name = line.trim_end_matches(',').split(['(', ' ', '=']).next().unwrap_or("");
            if name.is_empty() || !name.chars().next().is_some_and(char::is_uppercase) {
                continue;
            }
            let mut code = String::new();
            for (i, c) in name.chars().enumerate() {
                if c.is_uppercase() && i > 0 {
                    code.push('_');
                }
                code.push(c.to_ascii_lowercase());
            }
            let hit = ERROR_CODES.iter().find(|(c, _)| *c == code);
            assert!(hit.is_some(), "no sentence for {code}");
            assert!(t.has(hit.map(|h| h.1).unwrap_or_default()), "{code}");
            n += 1;
        }
        assert!(n > 60, "{n} codes read");
        for k in ["network", "rejected", "storage", "whatever"] {
            assert!(t.has(kind_key(k)), "{k}");
        }
    }

    #[test]
    fn a_path_splits_at_its_last_separator() {
        assert_eq!(split_path("C:\\a\\b.iso"), ("C:\\a\\", "b.iso"));
        assert_eq!(split_path("/x/y"), ("/x/", "y"));
        assert_eq!(split_path("C:\\a\\"), ("", "C:\\a\\"));
        assert_eq!(split_path("b.iso"), ("", "b.iso"));
    }

    #[test]
    fn general_says_what_the_reference_says() {
        let t = I18n::new("en");
        let d = summary();
        let rows = general_rows(&d, None, &t);
        let keys: Vec<String> = rows.iter().map(|r| r.k.to_string()).collect();
        assert_eq!(keys, ["File name", "Status", "Size", "Downloaded", "Saved to", "Server", "Category", "Queue", "Priority", "Speed limit", "Added", "Protocol", "Resume support"]);
        // the host only: no login, no port, no query
        assert_eq!(rows[5].v.as_str(), "example.com");
        assert_eq!(rows[3].v.as_str(), format!("{} ({})", t.bytes(2048), t.percent(1.0)));
        assert_eq!((rows[4].kind, rows[4].lead.as_str(), rows[4].v.as_str()), (2, "C:\\Users\\me\\Downloads\\", "a.zip"));
        // details not read yet: resume support is not known
        assert_eq!(rows[12].v.as_str(), t.s("props.unknown"));
        // a finished download's priority and limit cannot change: text, not selects
        assert_eq!((rows[8].kind, rows[9].kind), (0, 0));
    }

    /// F05, F07: what a finished file was checked against is said with whose
    /// word it was, and nothing is claimed that was not checked.
    #[test]
    fn general_says_what_the_file_was_checked_against_and_what_was_not() {
        let t = I18n::new("en");
        let d = summary();
        assert_eq!(d.state, DownloadState::Completed);
        let said = |d: &DownloadSummary, extra: serde_json::Value| -> Vec<(String, String)> { integrity_rows(d, &details_of(d, extra), &t).iter().map(|r| (r.k.to_string(), r.v.to_string())).collect() };
        let sum = "ab".repeat(32);
        let user = said(&d, serde_json::json!({ "checksum": { "spec": { "algorithm": "sha256", "value": sum, "trust": "user" }, "verified": true, "actual": sum } }));
        assert_eq!(user, [("Checksum".into(), "Matched: the file is the one expected".into()), ("Expected SHA-256".into(), sum.clone()), ("Expected value from".into(), "You".into())]);
        let site = said(&d, serde_json::json!({ "checksum": { "spec": { "algorithm": "md5", "value": "00".repeat(16), "trust": "same_source" }, "verified": true } }));
        assert!(site[1].0.contains("MD5") && site[2].1.contains("not tampering"), "{site:?}");
        assert_eq!(said(&d, serde_json::json!({ "consistency": { "state": "digest_verified" } })), [("Checksum".into(), t.s("integrity.server"))]);
        // An older record, and each lesser check: "not verified" first, always.
        assert_eq!(said(&d, serde_json::json!({})), [("Checksum".into(), t.s("integrity.none"))]);
        for state in ["validator_consistent", "sample_consistent", "one_response", "unverified"] {
            let s = said(&d, serde_json::json!({ "consistency": { "state": state, "reason": "busy" } }));
            assert_eq!((s.len(), s[0].1.as_str()), (2, t.s("integrity.none").as_str()), "{state}");
            assert!(!s[1].1.to_lowercase().contains("matched"), "{state}: {s:?}");
        }
        // Not finished: nothing to say, unless a checksum waits for its end.
        let running = DownloadSummary { state: DownloadState::Downloading, ..d.clone() };
        assert!(said(&running, serde_json::json!({})).is_empty());
        assert_eq!(said(&running, serde_json::json!({ "checksum": { "spec": { "algorithm": "sha256", "value": sum } } }))[0].1, t.s("integrity.notYet"));
    }

    /// A-12: a finished torrent is called unconfirmed where the Core says so
    /// of its completion, not for whatever was last noted of it since: that it
    /// seeds, waits for its turn to, or was moved.
    #[test]
    fn a_finished_torrent_is_unconfirmed_only_by_its_own_completion() {
        let t = I18n::new("en");
        let hash = "4d479660992273955aa9d4dd047eb04f80164d9a";
        let torrent = serde_json::json!({ "phase": "complete", "info_hash": hash, "uploaded_bytes": 0, "upload_bps": 0, "peers_connected": 0, "peers_known": 0 });
        let d = DownloadSummary { torrent: serde_json::from_value(torrent).expect("a torrent"), ..summary() };
        let rows = |unconfirmed: serde_json::Value| {
            let x = serde_json::json!({
                "history": [{ "at_unix": 1, "state": "completed", "reason": unconfirmed }, { "at_unix": 2, "state": "completed", "reason": "seeding" }],
                "torrent": { "info_hash": hash, "files": [], "trackers": [], "total_bytes": 2048, "piece_length": 16384, "uploaded_bytes": 0, "unconfirmed": unconfirmed },
            });
            integrity_rows(&d, &details_of(&d, x), &t)
        };
        let whole = rows(serde_json::Value::Null);
        assert_eq!(whole.iter().map(|r| r.v.to_string()).collect::<Vec<_>>(), [t.s("integrity.pieces")], "seeding is no doubt about the files");
        let doubt = rows("a file could not be written to the disk".into());
        assert_eq!((doubt.len(), doubt[1].detail.as_str()), (2, "a file could not be written to the disk"), "still said once it seeds");
        assert!(doubt[1].v.contains("not everything could be confirmed"), "{}", doubt[1].v);
    }

    #[test]
    fn a_failure_is_said_by_its_code_and_a_waiting_one_says_when() {
        let t = I18n::new("en");
        let mut d = summary();
        d.state = DownloadState::Failed;
        d.error = serde_json::from_value(serde_json::json!({ "kind": "network", "code": "http_not_found", "message": "404 from example.com", "retryable": false })).ok();
        let rows = general_rows(&d, None, &t);
        let e = rows.iter().find(|r| r.kind == 1).expect("an error row");
        assert_eq!(e.v.as_str(), t.s("error.http.notFound"));
        assert_eq!(e.detail.as_str(), "404 from example.com");
        // still a failure while it waits to retry, with the time it tries again
        d.state = DownloadState::Queued;
        d.waiting = serde_json::from_value(serde_json::json!("retrying")).ok();
        d.retry = serde_json::from_value(serde_json::json!({ "attempt": 2, "next_at_unix_ms": 1_700_000_100_000u64 })).ok();
        let rows = general_rows(&d, None, &t);
        assert!(rows.iter().any(|r| r.kind == 1));
        let n = rows.iter().find(|r| r.k.as_str() == t.s("props.nextRetry")).expect("next retry");
        assert!(n.v.contains('2'), "{}", n.v);
        // a queued download can change its priority and limit
        let rows = general_rows(&d, None, &t);
        assert!(rows.iter().any(|r| r.kind == 3) && rows.iter().any(|r| r.kind == 4));
    }

    /// The Core's details for `d`, with `extra` fields (RC2 issue 04 timing and so on).
    fn details_of(d: &DownloadSummary, extra: serde_json::Value) -> DownloadDetails {
        let mut v = serde_json::json!({
            "summary": d, "final_url": null, "content_type": null, "range_capable": true, "segmentation_note": null,
            "validator": null, "resumed_bytes": 0, "sha256": null, "per_interface": [], "multi_link_active": false,
            "multi_link_reason": null
        });
        for (k, x) in extra.as_object().expect("an object") {
            v[k] = x.clone();
        }
        serde_json::from_value(v).expect("details")
    }

    fn val<'a>(rows: &'a [PropRow], label: &str) -> &'a str {
        rows.iter().find(|r| r.k.as_str() == label).map(|r| r.v.as_str()).unwrap_or_else(|| panic!("no {label} in {rows:?}"))
    }

    /// A reading taken at this Unix time (ms).
    const READ: u64 = 1_700_000_100_000;

    // Requirement change (RC2 issue 04): average and peak now come from the
    // Core's record (transfer_bytes / transfer_millis, peak_bps), not from the
    // window's own samples, and the rows are looked up by label because Time
    // transferring, Elapsed and the requests row joined them.
    #[test]
    fn transfer_and_its_graph() {
        let t = I18n::new("en");
        let mut d = summary();
        d.state = DownloadState::Downloading;
        d.total_bytes = Some(4096);
        d.downloaded_bytes = 1024;
        d.speed_bps = 1000;
        d.eta_seconds = Some(65);
        let vb = serde_json::json!({ "mode": "automatic", "state": "active", "active_connections": 5, "target_connections": 4, "active_segments": 5,
            "active_interfaces": 1, "useful_bps": 1000, "interfaces": [], "reason": null });
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 4000, "transfer_bytes": 8192, "peak_bps": 3072, "run_started_unix_ms": READ - 1500,
            "started_at_unix": READ / 1000 - 65, "volt_boost": vb }));
        // 2.4 s after the reading: the run goes on
        let rows = transfer_rows(&d, Some(&x), READ, READ + 2400, &t);
        let keys: Vec<&str> = rows.iter().map(|r| r.k.as_str()).collect();
        assert_eq!(keys, ["Current speed", "Average speed", "Peak speed", "Time transferring", "Elapsed (from first start)", "Requests in flight (now / target)", "Time left", "Downloaded", "Remaining", "Progress"]);
        // speeds in the one live-speed format: three decimals
        assert_eq!(val(&rows, "Current speed"), "0.977 KB/s");
        // 8 KB over 4 s, whatever the window saw
        assert_eq!(val(&rows, "Average speed"), "2.000 KB/s");
        assert_eq!(val(&rows, "Peak speed"), "3.000 KB/s");
        // 4 s at the reading and 2.4 s since: 6.4 s
        assert_eq!(val(&rows, "Time transferring"), "0:06");
        // first started 65 s before the reading, read 2.4 s ago
        assert_eq!(val(&rows, "Elapsed (from first start)"), "1:07");
        // requests in flight against Volt Boost's target, one past it closing
        assert_eq!(val(&rows, "Requests in flight (now / target)"), "5 / 4 · 1 closing");
        assert_eq!(val(&rows, "Time left"), I18n::clock(65));
        assert_eq!(val(&rows, "Remaining"), t.bytes(3072));
        assert_eq!(val(&rows, "Progress"), "25%");
        // every byte in but not Completed: as the list and the Progress window, never 100 %
        d.downloaded_bytes = 4096;
        let rows = transfer_rows(&d, Some(&x), READ, READ, &t);
        assert_eq!(val(&rows, "Progress"), "99.9%");
        assert_eq!(val(&rows, "Progress"), t.percent(crate::model::fraction(&d).expect("a total")));
        let g = general_rows(&d, None, &t);
        assert_eq!(g[3].v.as_str(), format!("{} (99.9%)", t.bytes(4096)));
        d.downloaded_bytes = 4;
        assert_eq!(val(&transfer_rows(&d, Some(&x), READ, READ, &t), "Progress"), "<0.1%");
        // the graph: this window's samples (props.graphNote says so)
        let s: VecDeque<u64> = [0, 1000, 3000].into_iter().collect();
        assert_eq!(graph_path(&s), "M0.0,62.0 L240.0,42.0 L480.0,2.0");
        assert!(graph_path(&VecDeque::from([5])).is_empty());
    }

    #[test]
    fn a_finishing_download_stops_its_transfer_time_and_counts_its_finishing() {
        // RC2 issue 11: the last byte came 4 s into the run, and the Core has been
        // saving it to disk for 3 s at the reading (Verifying)
        let t = I18n::new("en");
        let mut d = summary();
        d.state = DownloadState::Verifying;
        d.total_bytes = Some(8192);
        d.downloaded_bytes = 8192;
        // a late speed and time left are never shown while it finishes
        d.speed_bps = 1000;
        d.eta_seconds = Some(3);
        let vb = serde_json::json!({ "mode": "automatic", "state": "active", "active_connections": 5, "target_connections": 4, "active_segments": 5,
            "active_interfaces": 1, "useful_bps": 1000, "interfaces": [], "reason": null });
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 4000, "transfer_bytes": 8192, "finishing_millis": 3000,
            "run_started_unix_ms": READ - 7000, "finishing_since_unix_ms": READ - 3000, "volt_boost": vb }));
        // 2.4 s after the reading: the transfer stays at 4 s, the finishing is 5.4 s
        let rows = transfer_rows(&d, Some(&x), READ, READ + 2400, &t);
        assert_eq!(val(&rows, "Time transferring"), "0:04, plus 0:05 finishing");
        assert_eq!(val(&rows, "Average speed"), "2.000 KB/s", "over the transfer alone");
        assert_eq!(val(&rows, "Current speed"), "—");
        assert_eq!(val(&rows, "Time left"), "—");
        assert_eq!(val(&rows, "Requests in flight (now / target)"), "—");
        // once Completed: the record, nothing added
        d.state = DownloadState::Completed;
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 4000, "transfer_bytes": 8192, "finishing_millis": 11_400 }));
        assert_eq!(val(&transfer_rows(&d, Some(&x), READ, READ + 9000, &t), "Time transferring"), "0:04, plus 0:11 finishing");
        // under a second of finishing, or none measured: the transfer time alone, never "plus 0"
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 4000, "finishing_millis": 400 }));
        assert_eq!(val(&transfer_rows(&d, Some(&x), READ, READ, &t), "Time transferring"), "0:04");
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 4000 }));
        assert_eq!(val(&transfer_rows(&d, Some(&x), READ, READ, &t), "Time transferring"), "0:04");
        // a transfer that goes on still counts on between readings
        d.state = DownloadState::Downloading;
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 4000, "run_started_unix_ms": READ - 4000 }));
        assert_eq!(val(&transfer_rows(&d, Some(&x), READ, READ + 2400, &t), "Time transferring"), "0:06");
        // right to left: both times left to right in the sentence
        let ar = I18n::new("ar");
        d.state = DownloadState::Completed;
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 4000, "finishing_millis": 11_400 }));
        let v = val(&transfer_rows(&d, Some(&x), READ, READ, &ar), &ar.s("props.timeTransferring")).to_string();
        assert!(v.contains("\u{2066}0:04\u{2069}") && v.contains("\u{2066}0:11\u{2069}"), "{v:?}");
    }

    #[test]
    fn a_stopped_or_finished_download_keeps_its_record_and_shows_nothing_live() {
        let t = I18n::new("en");
        let mut d = summary();
        d.total_bytes = Some(4096);
        d.downloaded_bytes = 2048;
        d.speed_bps = 0;
        let vb = serde_json::json!({ "mode": "automatic", "state": "active", "active_connections": 5, "active_segments": 5,
            "active_interfaces": 1, "useful_bps": 0, "interfaces": [], "reason": null });
        let timed = serde_json::json!({ "transfer_millis": 25_000, "transfer_bytes": 25 * 1024, "peak_bps": 4096,
            "started_at_unix": 1_700_000_000, "completed_at_unix": 1_700_000_090, "volt_boost": vb,
            "history": [{ "at_unix": 1_700_000_000, "state": "downloading" }, { "at_unix": 1_700_000_050, "state": "failed" }] });
        for state in [DownloadState::Paused, DownloadState::Failed, DownloadState::Completed, DownloadState::Queued] {
            d.state = state;
            d.eta_seconds = Some(30);
            let x = details_of(&d, timed.clone());
            // long after the reading: a run that is not going on does not count on
            let rows = transfer_rows(&d, Some(&x), READ, READ + 60_000, &t);
            // nothing live of a transfer that does not run, even with telemetry at hand
            for k in ["Current speed", "Requests in flight (now / target)", "Time left"] {
                assert_eq!(val(&rows, k), "—", "{state:?} {k}");
            }
            // its record stays: average, peak and time transferring are the Core's, not "—"
            assert_eq!(val(&rows, "Average speed"), "1.000 KB/s", "{state:?}");
            assert_eq!(val(&rows, "Peak speed"), "4.000 KB/s", "{state:?}");
            assert_eq!(val(&rows, "Time transferring"), "0:25", "{state:?}");
        }
        // elapsed: to completion, to the last change of a failed one, to now for one that waits
        let mut at = |state, now_ms| {
            d.state = state;
            let x = details_of(&d, timed.clone());
            val(&transfer_rows(&d, Some(&x), READ, now_ms, &t), "Elapsed (from first start)").to_string()
        };
        assert_eq!(at(DownloadState::Completed, READ), "1:30");
        assert_eq!(at(DownloadState::Failed, READ), "0:50");
        assert_eq!(at(DownloadState::Paused, 1_700_000_200_000), "3:20");
        // a run going on but stopped since the reading: the reading's time, no more
        d.state = DownloadState::Paused;
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 4000, "run_started_unix_ms": READ - 1000 }));
        assert_eq!(val(&transfer_rows(&d, Some(&x), READ, READ + 9000, &t), "Time transferring"), "0:04");
    }

    /// Batch 2 review: a failure read before the Core's record ends in it has
    /// no Elapsed yet (a dash, and the window reads again), never one cut
    /// short; a waiting download's Elapsed runs on with the window's second
    /// tick; past the 99 hours, Time left is a time, never an empty cell.
    #[test]
    fn elapsed_is_never_cut_short_and_time_left_never_empty() {
        let t = I18n::new("en");
        let mut d = summary();
        d.state = DownloadState::Failed;
        let early = serde_json::json!({ "started_at_unix": 1_700_000_000,
            "history": [{ "at_unix": 1_700_000_000, "state": "probing" }, { "at_unix": 1_700_000_001, "state": "downloading" }] });
        let x = details_of(&d, early);
        assert_eq!(val(&transfer_rows(&d, Some(&x), READ, READ, &t), "Elapsed (from first start)"), "—", "the Failed entry is not in yet");
        let done = serde_json::json!({ "started_at_unix": 1_700_000_000,
            "history": [{ "at_unix": 1_700_000_000, "state": "downloading" }, { "at_unix": 1_700_000_065, "state": "failed" }] });
        assert_eq!(val(&transfer_rows(&d, Some(&details_of(&d, done)), READ, READ, &t), "Elapsed (from first start)"), "1:05");
        // cancelled reads the same way
        d.state = DownloadState::Cancelled;
        let cancelled = serde_json::json!({ "started_at_unix": 1_700_000_000, "history": [{ "at_unix": 1_700_000_030, "state": "cancelled" }] });
        assert_eq!(val(&transfer_rows(&d, Some(&details_of(&d, cancelled)), READ, READ, &t), "Elapsed (from first start)"), "0:30");
        // Elapsed runs to now in every state but the three that end a download: the window renders it each second
        for s in [DownloadState::Paused, DownloadState::Queued, DownloadState::Probing, DownloadState::Downloading, DownloadState::Verifying] {
            assert!(elapsed_runs(s), "{s:?}");
        }
        for s in [DownloadState::Completed, DownloadState::Failed, DownloadState::Cancelled] {
            assert!(!elapsed_runs(s), "{s:?}");
        }
        // time left past the 99 hours of the clock
        let mut r = running_http();
        r.eta_seconds = Some(100 * 3600 + 60);
        let left = val(&transfer_rows(&r, None, READ, READ, &t), "Time left").to_string();
        assert!(!left.is_empty() && left != "—" && left.contains("100"), "{left:?}");
        r.eta_seconds = Some(75);
        assert_eq!(val(&transfer_rows(&r, None, READ, READ, &t), "Time left"), "1:15");
        // one rounding with the completion window: 300 ms transferred is 0:01 in both
        let x = details_of(&r, serde_json::json!({ "transfer_millis": 300 }));
        r.state = DownloadState::Completed;
        assert_eq!(val(&transfer_rows(&r, Some(&x), READ, READ, &t), "Time transferring"), "0:01");
    }

    #[test]
    fn what_the_core_has_not_measured_is_a_dash_and_a_measured_zero_is_zero() {
        let t = I18n::new("en");
        let mut d = summary();
        d.state = DownloadState::Queued;
        // never started, or the details not read yet: dashes, never 0
        let x = details_of(&d, serde_json::json!({}));
        for rows in [transfer_rows(&d, Some(&x), READ, READ, &t), transfer_rows(&d, None, READ, READ, &t)] {
            for k in ["Current speed", "Average speed", "Peak speed", "Time transferring", "Elapsed (from first start)", "Requests in flight (now / target)", "Time left"] {
                assert_eq!(val(&rows, k), "—", "{k}");
            }
        }
        // a media run times but cannot count its bytes: no average, its time still shown
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 3000 }));
        let rows = transfer_rows(&d, Some(&x), READ, READ, &t);
        assert_eq!((val(&rows, "Average speed"), val(&rows, "Time transferring")), ("—", "0:03"));
        // under a second: too short for an average
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 500, "transfer_bytes": 4096 }));
        assert_eq!(val(&transfer_rows(&d, Some(&x), READ, READ, &t), "Average speed"), "—");
        // nothing moved from the network over two seconds (all found on disk): a real 0
        let x = details_of(&d, serde_json::json!({ "transfer_millis": 2000, "transfer_bytes": 0 }));
        assert_eq!(val(&transfer_rows(&d, Some(&x), READ, READ, &t), "Average speed"), "0.000 KB/s");
        // a torrent has no requests row: its peers are in its own section
        d.url = "magnet:?xt=urn:btih:abc".into();
        d.torrent = serde_json::from_value(serde_json::json!({ "phase": "downloading", "info_hash": "abc", "uploaded_bytes": 0, "upload_bps": 0,
            "peers_connected": 0, "peers_known": 0, "seeded_secs": 0, "seed_waiting": false })).ok();
        assert!(transfer_rows(&d, None, READ, READ, &t).iter().all(|r| !r.k.contains("Requests")));
    }

    #[test]
    fn right_to_left_keeps_the_transfer_numbers_left_to_right() {
        for lang in ["ar", "fa"] {
            let t = I18n::new(lang);
            let mut d = summary();
            d.state = DownloadState::Completed;
            let x = details_of(&d, serde_json::json!({ "transfer_millis": 24_400, "transfer_bytes": 2048 * 24, "peak_bps": 4096,
                "started_at_unix": 1_700_000_000, "completed_at_unix": 1_700_000_090 }));
            let rows = rtl_base(transfer_rows(&d, Some(&x), READ, READ, &t), &t);
            for k in ["props.speedAverage", "props.speedPeak", "props.timeTransferring", "props.elapsed"] {
                let v = val(&rows, &t.s(k));
                assert!(v.starts_with('\u{2066}') && v.ends_with('\u{2069}'), "{lang}: {k} {v:?}");
                assert!(!t.s(k).is_ascii(), "{lang}: {k} is the catalog's");
            }
        }
    }

    // ── RC2 issue 10: Connections and Network ──

    const MIB: u64 = 1024 * 1024;

    fn running_http() -> DownloadSummary {
        let mut d = summary();
        d.state = DownloadState::Downloading;
        d.downloaded_bytes = 1024;
        d.speed_bps = 3 * MIB;
        d
    }

    /// Volt Boost's telemetry as the Core sends it: two networks, Ethernet
    /// carrying 2 MiB/s on 3 of its 4 requests, Wi-Fi 1 MiB/s, degraded.
    fn telemetry() -> VoltBoostTelemetry {
        serde_json::from_value(serde_json::json!({
            "mode": "automatic", "state": "active", "active_connections": 5, "active_segments": 6, "active_interfaces": 2,
            "useful_bps": 3 * MIB, "reason": null, "target_connections": 6, "wire_bps": 4 * MIB,
            "wire": { "useful_bytes": 750, "received_bytes": 1000, "redundant_bytes": 250, "abandoned_estimate_bytes": 0, "lease_splits": 0, "tail_steals": 0 },
            "transport": { "open": 3, "warm": 1 },
            "interfaces": [
                { "interface_id": 1, "name": "Ethernet", "kind": "ethernet", "local_ip": "192.168.1.2", "connections": 3, "target_connections": 4,
                  "useful_bps": 2 * MIB, "state": "healthy", "bytes": 900, "errors": 2, "failovers": 1, "rejoins": 1, "last_error": "raw engine text" },
                { "interface_id": 2, "name": "Wi-Fi", "kind": "wifi", "local_ip": "10.0.0.5", "connections": 2, "target_connections": 2,
                  "useful_bps": MIB, "state": "degraded", "bytes": 300, "errors": 0, "failovers": 0, "rejoins": 0 }
            ]
        }))
        .expect("telemetry")
    }

    fn per(id: u32, name: &str, bytes: u64) -> InterfaceContribution {
        InterfaceContribution { interface_id: id, interface_name: name.into(), bytes, speed_bps: 0, received_bytes: 0 }
    }

    fn cells(l: &PeerLine) -> Vec<String> {
        l.cells.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn an_http_download_has_connections_and_network_and_a_torrent_or_ftp_has_neither() {
        let ids = |d: &DownloadSummary| tabs_for(d).into_iter().map(|x| x.0).collect::<Vec<_>>();
        let mut d = summary();
        assert_eq!(ids(&d), ["general", "transfer", "connections", "network"]);
        d.url = "ftp://example.com/a.zip".into();
        assert_eq!(ids(&d), ["general", "transfer"]);
        d.url = "magnet:?xt=urn:btih:abc".into();
        assert!(!ids(&d).contains(&"connections") && !ids(&d).contains(&"network"));
    }

    #[test]
    fn connections_count_requests_and_sockets_apart_in_more_details_words() {
        let t = I18n::new("en");
        let d = running_http();
        let vb = telemetry();
        let rows = connection_rows(&d, Some(&vb), &t);
        assert_eq!(val(&rows, &t.s("props.acceleration")), t.s("options.connections.automatic"));
        assert_eq!(val(&rows, &t.s("props.boostState")), t.s("props.boost.active"));
        assert_eq!(rows[2].k.as_str(), t.s("progress.usefulSpeed"), "More Details' rows past downloaded and remaining");
        assert!(!rows.iter().any(|r| r.k.as_str() == t.s("props.downloaded") || r.k.as_str() == t.s("props.remaining")));
        // requests in flight, against Volt Boost's target: never called connections or sockets
        assert_eq!(val(&rows, &t.s("progress.requestsLevel")), "5 / 6");
        assert_eq!(val(&rows, &t.s("props.segments")), "6");
        // the transport's own sockets beside them
        assert_eq!(val(&rows, &t.s("progress.socketsOpen")), format!("3 · {}", t.t("progress.socketsIdle", &[("count", 1u64.into())])));
        assert_eq!(val(&rows, &t.s("progress.wireSpeed")), t.rate(4 * MIB));
        assert_eq!(val(&rows, &t.s("progress.wireSpeed")), "4.000 MB/s", "three decimals");
        assert_eq!(val(&rows, &t.s("progress.efficiency")), t.percent(0.75));
        let mut single = vb.clone();
        single.mode = Acceleration::SingleConnection;
        single.state = VoltBoostState::SingleConnection;
        let rows = connection_rows(&d, Some(&single), &t);
        assert_eq!(val(&rows, &t.s("props.acceleration")), t.s("options.connections.single"));
        assert_eq!(val(&rows, &t.s("props.boostState")), t.s("props.boost.single_connection"));
    }

    #[test]
    fn connections_the_core_has_not_given_are_dashes_never_zero() {
        let t = I18n::new("en");
        // no telemetry yet: nothing at all is made up
        let rows = connection_rows(&running_http(), None, &t);
        for k in ["props.acceleration", "props.boostState", "progress.wireSpeed", "progress.efficiency", "progress.requestsLevel", "props.segments", "progress.socketsOpen", "progress.lastChange"] {
            assert_eq!(val(&rows, &t.s(k)), "—", "{k}");
        }
        // sockets the engine did not count (a single stream): a dash beside the requests
        let mut vb = telemetry();
        vb.transport = None;
        let rows = connection_rows(&running_http(), Some(&vb), &t);
        assert_eq!(val(&rows, &t.s("progress.socketsOpen")), "—");
        assert_eq!(val(&rows, &t.s("progress.requestsLevel")), "5 / 6");
        // a download that does not run shows nothing live, whatever was last said
        let mut d = running_http();
        d.state = DownloadState::Paused;
        let rows = connection_rows(&d, Some(&telemetry()), &t);
        for k in ["props.boostState", "progress.usefulSpeed", "progress.requestsLevel", "props.segments", "progress.socketsOpen"] {
            assert_eq!(val(&rows, &t.s(k)), "—", "{k}");
        }
    }

    #[test]
    fn each_network_row_has_its_own_speed_share_requests_and_failures() {
        let t = I18n::new("en");
        let vb = telemetry();
        let none = |_: u32| -> Option<String> { None };
        let lines = network_lines(true, Some(&vb), &[per(1, "Ethernet", 1200), per(2, "Wi-Fi", 400)], &none, &t);
        assert_eq!(lines.len(), 2);
        let eth = cells(&lines[0]);
        assert_eq!(eth.len(), 9, "NetCols' nine columns");
        assert_eq!(eth[0], "Ethernet 192.168.1.2");
        assert_eq!(eth[1], t.s("netx.kind.ethernet"));
        assert_eq!(eth[2], t.s("progress.net.active"));
        // its OWN speed, never the download's total
        assert_eq!(eth[3], "2.000 MB/s");
        assert_eq!(eth[4], t.percent(2.0 / 3.0));
        assert_eq!(eth[5], "3 / 4", "requests in flight on it / its target");
        // what it put in the file (the event's per-network bytes)
        assert_eq!(eth[6], t.bytes(1200));
        assert_eq!(eth[7], "2");
        assert_eq!(eth[8], "1 / 1");
        let wifi = cells(&lines[1]);
        assert_eq!((wifi[2].as_str(), wifi[3].as_str(), wifi[5].as_str()), (t.s("props.link.degraded").as_str(), "1.000 MB/s", "2 / 2"));
        assert!(!lines.iter().any(|l| l.detail.contains("raw engine text")), "the engine's raw error is never shown");
        assert!(lines[0].detail.contains("192.168.1.2"));
    }

    /// Batch 2 review: a degraded network that has stalled (nothing carried,
    /// requests still in flight) says it is degraded, never "Idle".
    #[test]
    fn a_degraded_network_says_so_even_when_it_carries_nothing() {
        let t = I18n::new("en");
        let mut vb = telemetry();
        vb.interfaces[1].useful_bps = 0;
        assert_eq!(vb.interfaces[1].state, "degraded");
        assert!(vb.interfaces[1].connections > 0);
        let lines = network_lines(true, Some(&vb), &[], &|_| None, &t);
        let wifi = cells(&lines[1]);
        assert_eq!(wifi[2], t.s("props.link.degraded"));
        assert_eq!(wifi[5], "2 / 2", "beside its requests in flight");
        // out with a reason, or getting ready: that is said instead
        vb.interfaces[1].failure = Some("refused".into());
        vb.interfaces[1].state = "offline".into();
        assert_eq!(cells(&network_lines(true, Some(&vb), &[], &|_| None, &t)[1])[2], t.s("progress.link.refused"));
    }

    /// Batch 2 review: a table line is set again only when what it says
    /// changed; a new cells model with the same texts keeps the row as it is.
    #[test]
    fn a_table_row_is_kept_while_its_texts_stay_the_same() {
        let line = |c: &[&str]| PeerLine { address: "Ethernet".into(), detail: "Ethernet · Active".into(), cells: ModelRc::new(VecModel::from(c.iter().map(|s| SharedString::from(*s)).collect::<Vec<_>>())) };
        let m = VecModel::from(vec![line(&["a", "1.000 MB/s"])]);
        let kept = m.row_data(0).unwrap().cells;
        sync_by(&m, vec![line(&["a", "1.000 MB/s"])], same_line);
        assert!(m.row_data(0).unwrap().cells == kept, "the same texts: the row and its cells model are kept");
        sync_by(&m, vec![line(&["a", "2.000 MB/s"])], same_line);
        assert!(m.row_data(0).unwrap().cells != kept, "a changed cell sets the row");
        assert_eq!(m.row_data(0).unwrap().cells.row_data(1).as_deref(), Some("2.000 MB/s"));
        // the plain comparison would have set it every time (ModelRc compares by the model)
        assert!(line(&["a"]) != line(&["a"]));
        assert!(same_line(&line(&["a"]), &line(&["a"])) && !same_line(&line(&["a"]), &line(&["a", "b"])));
    }

    /// Batch 2 review: Connections and Network read the last event's
    /// telemetry only while the download runs; otherwise the Core's details,
    /// never a stopped run's live figures.
    #[test]
    fn the_live_telemetry_is_read_only_while_the_download_runs() {
        let mut live_vb = telemetry();
        live_vb.active_connections = 9;
        let live = (Some(live_vb), vec![per(1, "Ethernet", 10)]);
        let mut d = running_http();
        let mut core_vb = telemetry();
        core_vb.active_connections = 2;
        let x = details_of(&d, serde_json::json!({ "volt_boost": core_vb, "per_interface": [per(1, "Ethernet", 77)] }));
        // running, with an event: the event's
        let (vb, per_if) = telemetry_of(true, Some(&live), Some(&x));
        assert_eq!((vb.map(|b| b.active_connections), per_if[0].bytes), (Some(9), 10));
        // running, no event since the last change of state: the Core's details
        let (vb, per_if) = telemetry_of(true, None, Some(&x));
        assert_eq!((vb.map(|b| b.active_connections), per_if[0].bytes), (Some(2), 77));
        // not running, a stale event kept: ignored
        d.state = DownloadState::Paused;
        let (vb, per_if) = telemetry_of(is_running(&d), Some(&live), Some(&x));
        assert_eq!((vb.map(|b| b.active_connections), per_if[0].bytes), (Some(2), 77));
        // nothing read yet: nothing made up
        let (vb, per_if) = telemetry_of(false, Some(&live), None);
        assert!(vb.is_none() && per_if.is_empty());
    }

    #[test]
    fn a_network_out_says_why_and_shares_nothing() {
        let t = I18n::new("en");
        let mut vb = telemetry();
        vb.interfaces[1].state = "offline".into();
        vb.interfaces[1].useful_bps = 0;
        vb.interfaces[1].connections = 0;
        vb.interfaces[1].failure = Some("connection_failed".into());
        let lines = network_lines(true, Some(&vb), &[], &|_| None, &t);
        let wifi = cells(&lines[1]);
        assert_eq!(wifi[2], t.s("progress.link.connectionFailed"));
        assert_eq!(wifi[4], "—", "no share for a network carrying nothing");
        assert_eq!(cells(&lines[0])[4], t.percent(1.0));
    }

    #[test]
    fn a_stopped_download_lists_what_each_network_transferred_and_nothing_live() {
        let t = I18n::new("en");
        let kind = |id: u32| (id == 1).then(|| "ethernet".to_string());
        // stale telemetry is not shown once it stops
        let lines = network_lines(false, Some(&telemetry()), &[per(1, "Ethernet", 4096), per(9, "Phone", 10)], &kind, &t);
        assert_eq!(lines.len(), 2);
        let eth = cells(&lines[0]);
        assert_eq!(eth[0], "Ethernet");
        assert_eq!(eth[1], t.s("netx.kind.ethernet"));
        assert_eq!(eth[6], t.bytes(4096));
        for i in [2, 3, 4, 5, 7, 8] {
            assert_eq!(eth[i], "—", "column {i}");
        }
        assert_eq!(cells(&lines[1])[1], "—", "a kind nobody said is a dash");
        // running without Volt Boost's telemetry: the event's networks, nothing invented for the rest
        let mut p = per(1, "Ethernet", 4096);
        p.speed_bps = MIB;
        let lines = network_lines(true, None, &[p], &kind, &t);
        let eth = cells(&lines[0]);
        assert_eq!((eth[3].as_str(), eth[5].as_str(), eth[7].as_str(), eth[8].as_str()), ("1.000 MB/s", "—", "—", "—"));
        assert!(network_lines(true, None, &[], &kind, &t).is_empty());
    }

    #[test]
    fn right_to_left_keeps_each_networks_numbers_left_to_right() {
        for lang in ["ar", "fa"] {
            let t = I18n::new(lang);
            let lines = network_lines(true, Some(&telemetry()), &[], &|_| None, &t);
            let eth = cells(&lines[0]);
            assert!(eth[0].starts_with("\u{2068}Ethernet\u{2069}") && eth[0].contains("\u{2066}192.168.1.2\u{2069}"), "{lang}: {:?}", eth[0]);
            for i in [3, 4, 5, 6, 7, 8] {
                assert!(eth[i].starts_with('\u{2066}') && eth[i].ends_with('\u{2069}'), "{lang}: column {i} {:?}", eth[i]);
            }
            let rows = rtl_base(connection_rows(&running_http(), Some(&telemetry()), &t), &t);
            for k in ["progress.requestsLevel", "props.segments", "progress.wireSpeed"] {
                assert!(val(&rows, &t.s(k)).starts_with('\u{2066}'), "{lang}: {k}");
            }
        }
    }

    #[test]
    fn the_sections_say_their_notes_and_have_their_icons() {
        let src = include_str!("../ui/props.slint");
        // one glyph per section icon index
        let glyphs = src.split("out property <[image]> section: [").nth(1).and_then(|s| s.split("];").next()).expect("glyphs");
        let n = glyphs.matches("@image-url(").count();
        assert!(TABS.iter().all(|x| (x.2 as usize) < n), "{n} glyphs");
        // requests are not sockets: a note says so, and that the table lists each one (RC2 issue 10)
        assert!(src.contains(r#"if root.section == "connections": Help { text: I18n.t("props.requestsNote"); }"#));
        let t = I18n::new("en");
        assert!(!t.s("props.requestsNote").contains("not available") && t.s("props.requestsNote").contains("lists each segment"));
        for lang in ["ar", "fa", "de", "ja"] {
            assert_ne!(I18n::new(lang).s("props.requestsNote"), t.s("props.requestsNote"), "{lang} has its own");
        }
    }

    /// Volt Boost's telemetry with the requests the Core lists while
    /// Connections shows them: three on Ethernet and Wi-Fi of six segments.
    fn with_requests() -> VoltBoostTelemetry {
        let mut vb = telemetry();
        vb.requests = serde_json::from_value(serde_json::json!([
            { "interface_id": 1, "range_start": 0, "range_end": 4 * MIB, "received_bytes": MIB, "speed_bps": 2 * MIB, "http": "h2", "age_ms": 65_000, "idle_ms": 200 },
            { "interface_id": 2, "range_start": 4 * MIB, "range_end": 8 * MIB, "received_bytes": 0, "age_ms": 900, "idle_ms": 900 },
            { "interface_id": 9, "range_start": 8 * MIB, "range_end": 9 * MIB, "received_bytes": 512, "http": "http/1.1", "age_ms": 3_000, "idle_ms": 1_000 }
        ]))
        .expect("rows");
        vb
    }

    #[test]
    fn connections_lists_each_request_in_flight_while_it_runs() {
        let t = I18n::new("en");
        let vb = with_requests();
        let lines = request_lines(true, Some(&vb), &t);
        assert_eq!(lines.len(), 3, "one line a request");
        assert_eq!(cells(&lines[0]), ["1", "Ethernet", "0 B – 4.00 MB", "1.00 MB / 4.00 MB", "2.000 MB/s", "HTTP/2", "1 min 5 sec", "0 sec"]);
        // not measured yet, no protocol yet: a dash, never 0
        assert_eq!(cells(&lines[1])[1..], ["Wi-Fi", "4.00 MB – 8.00 MB", "0 B / 4.00 MB", "—", "—", "0 sec", "0 sec"]);
        // a network the telemetry does not name is a dash
        assert_eq!((cells(&lines[2])[1].as_str(), cells(&lines[2])[5].as_str()), ("—", "HTTP/1.1"));
        assert_eq!(lines[0].detail.as_str(), "Segment 1 · Ethernet · 1.00 MB / 4.00 MB");
        // nothing of a download that does not run, nor without telemetry
        assert!(request_lines(false, Some(&vb), &t).is_empty());
        assert!(request_lines(true, None, &t).is_empty());
        // under the table: listed while it runs, none yet, or the first of more
        assert_eq!(request_note(false, Some(&vb), &t), t.s("props.requestsNotRunning"));
        assert_eq!(request_note(true, Some(&telemetry()), &t), t.s("props.requestsNone"));
        assert_eq!(request_note(true, Some(&vb), &t), "The first segments are listed (3 of 6).");
        let all = VoltBoostTelemetry { active_segments: 3, ..vb };
        assert_eq!(request_note(true, Some(&all), &t), "", "every segment listed: nothing to add");
    }

    #[test]
    fn right_to_left_keeps_each_requests_numbers_left_to_right() {
        for lang in ["ar", "fa"] {
            let t = I18n::new(lang);
            let lines = request_lines(true, Some(&with_requests()), &t);
            let c = cells(&lines[0]);
            assert_eq!(c[1], "\u{2068}Ethernet\u{2069}", "{lang}: the name as a <bdi>");
            for i in [0, 2, 3, 4, 5, 6, 7] {
                assert!(c[i].starts_with('\u{2066}') && c[i].ends_with('\u{2069}'), "{lang}: column {i} {:?}", c[i]);
            }
        }
    }

    #[test]
    fn the_requests_are_asked_for_while_shown_and_no_longer_once_closed() {
        // told the Core only when it changes
        let asked = Cell::new(false);
        assert_eq!(rows_change(&asked, false), None, "never asked: nothing to clear");
        assert_eq!(rows_change(&asked, true), Some(true));
        assert_eq!(rows_change(&asked, true), None, "each render does not ask again");
        assert_eq!(rows_change(&asked, false), Some(false), "another section");
        assert_eq!(rows_change(&asked, true), Some(true));
        // two changes in one turn (on, then off) whose calls run out of
        // order: the Core still ends with the last wish (review D5)
        let mut r = RowsTold::default();
        r.want = true; // on: call A
        r.want = false; // off: call B, before A has run
        assert_eq!(r.next(), Some(false), "B runs first: the latest wish");
        assert_eq!(r.next(), None, "A runs after: nothing more to say, collection stays off");
        // in order, each says its own
        let mut r = RowsTold::default();
        r.want = true;
        assert_eq!(r.next(), Some(true));
        r.want = false;
        assert_eq!(r.next(), Some(false));
        // off, on, off before any runs: off once, then nothing
        let mut r = RowsTold { want: true, told: Some(true) };
        r.want = false;
        r.want = true;
        r.want = false;
        assert_eq!((r.next(), r.next(), r.next()), (Some(false), None, None));
        // the window asks while Connections shows, and its close clears it
        let rs = include_str!("props.rs");
        let close = rs.split("pub fn close(id: u64) {").nth(1).and_then(|s| s.split("\n}").next()).expect("close");
        assert!(close.contains("p.ask_requests(false);"), "{close}");
        assert!(rs.replace("\r\n", "\n").contains("let connections = tab == \"connections\";\n        self.ask_requests(connections);"));
        // the window's own close (its X, Alt+F4) goes through `close`
        assert!(rs.contains("w.window().on_close_requested(move || {\r\n            close(id);") || rs.contains("w.window().on_close_requested(move || {\n            close(id);"));
        // the table: its eight headings, its rows, its note
        let src = include_str!("../ui/props.slint");
        assert!(src.contains(r#"ReqCols { head: true; cells: [I18n.t("props.req.segment"), I18n.t("props.network"), I18n.t("props.req.range"), I18n.t("props.peers.received"), I18n.t("progress.speed"), I18n.t("props.protocol"), I18n.t("props.req.age"), I18n.t("props.req.idle")]; }"#));
        assert!(src.contains("for x in root.reqs: Rectangle {") && src.contains(r#"if root.section == "connections" && root.reqs-note != "": Help { text: root.reqs-note; }"#));
    }

    #[test]
    fn a_failed_scan_says_why_and_a_threat_is_not_offered_to_open() {
        let mut d = summary();
        d.scan = serde_json::from_value(serde_json::json!({ "state": "failed", "fault": "timeout" })).ok();
        let v = scan_view(&d).expect("a line");
        assert_eq!((v.tone, v.label, v.reason, v.can_open), (Tone::Warn, "scan.failed", Some("scan.fault.timeout"), true));
        d.scan = serde_json::from_value(serde_json::json!({ "state": "threat", "threat": "EICAR", "removed": true })).ok();
        let v = scan_view(&d).expect("a line");
        assert_eq!((v.tone, v.reason, v.can_open), (Tone::Error, Some("scan.threatRemoved"), false));
        d.scan = serde_json::from_value(serde_json::json!({ "state": "scanning" })).ok();
        assert!(!scan_view(&d).expect("a line").can_open);
        d.scan = None;
        assert!(scan_view(&d).is_none());
    }

    #[test]
    fn a_custom_limit_joins_the_presets_in_order() {
        let v = limit_choices(Some(3 << 20));
        assert_eq!(v[0], None);
        assert!(v.windows(2).skip(1).all(|w| w[0] < w[1]));
        assert!(v.contains(&Some(3 << 20)));
        assert_eq!(limit_choices(Some(1 << 20)).len(), 1 + crate::commands::SPEED_PRESETS.len());
    }

    #[test]
    fn exports_offer_what_their_state_allows() {
        let t = I18n::new("en");
        let mut d = summary();
        d.exports = serde_json::from_value(serde_json::json!([
            { "seq": 1, "destination": 3, "label": "Box", "provider": null, "state": "uploading", "committed": 50, "total": 100, "delete_local": false, "local_removed": false },
            { "seq": 2, "destination": 4, "label": "Gone", "provider": null, "state": "failed", "committed": 0, "total": 100, "delete_local": false, "local_removed": false,
              "error": { "code": "destination_removed", "message": "removed" } },
            { "seq": 3, "destination": 5, "label": "Drive", "provider": null, "state": "auth_required", "committed": 0, "total": 100, "delete_local": false, "local_removed": false }
        ]))
        .expect("exports");
        let r = export_rows(&d, &t);
        assert!(r[0].cancel && !r[0].retry && r[0].state.contains("50"));
        assert!(!r[1].retry && !r[1].cancel && r[1].error.as_str() == t.s("cloud.error.destination_removed") && r[1].tone == 2);
        assert!(r[2].reconnect && r[2].cancel);
    }
}

// ── a torrent's sections: Files, Peers, Trackers, Seeding ──

/// Whether a debrid account fetched it for the engine (its file list was
/// chosen once and is shown, not edited; it asks no tracker).
fn by_debrid(details: Option<&DownloadDetails>) -> bool {
    details.and_then(|x| x.debrid.as_ref()).is_some_and(|b| b.used)
}

/// Its files: the engine's list, else the debrid account's (whichever has entries).
fn files_of(details: Option<&DownloadDetails>) -> Vec<voltget_app_api::TorrentFileEntry> {
    let own = details.and_then(|x| x.torrent.as_ref()).map(|t| t.files.clone()).unwrap_or_default();
    if !own.is_empty() {
        return own;
    }
    details.and_then(|x| x.debrid.as_ref()).map(|b| b.files.clone()).unwrap_or_default()
}

/// Running or seeding: its peers and trackers answer.
fn active(d: &DownloadSummary) -> bool {
    is_running(d) || crate::model::status_of(d, None) == crate::model::Status::Seeding
}

impl Pw {
    fn wire_torrent(self: &Rc<Self>) {
        let w = &self.win;
        let me = Rc::downgrade(self);
        w.on_torrent_act(move |what| {
            if let Some(p) = me.upgrade() {
                p.act(&what);
            }
        });
        let me = Rc::downgrade(self);
        w.on_file_toggled(move |index| {
            let Some(p) = me.upgrade() else { return };
            let files = files_of(p.details.borrow().as_ref());
            let next: Vec<usize> = files.iter().filter(|f| if f.index == index as usize { !f.selected } else { f.selected }).map(|f| f.index).collect();
            if next.is_empty() {
                say(p.id, app::lang().s("torrent.keepOne"), String::new(), NoticeKind::Warn);
                return;
            }
            let (core, id) = (app::core(), DownloadId(p.id));
            p.run(async move { core.set_torrent_files(id, next).await });
        });
        let me = Rc::downgrade(self);
        w.on_file_prio(move |index, n| {
            let Some(p) = me.upgrade() else { return };
            let Some(want) = FILE_PRIORITIES.get(n as usize).map(|x| x.0) else { return };
            let files = files_of(p.details.borrow().as_ref());
            let list = priorities_for(&files, index as usize, want);
            let (core, id) = (app::core(), DownloadId(p.id));
            p.run(async move { core.set_torrent_file_priorities(id, list).await });
        });
        let me = Rc::downgrade(self);
        w.on_file_rename(move |index| {
            let Some(p) = me.upgrade() else { return };
            let path = files_of(p.details.borrow().as_ref()).into_iter().find(|f| f.index == index as usize).map(|f| f.path).unwrap_or_default();
            p.win.set_rename_draft(path.into());
            p.renaming.set(Some(index as usize));
            p.render();
        });
        let me = Rc::downgrade(self);
        w.on_rename_save(move |index| {
            let Some(p) = me.upgrade() else { return };
            let draft = p.win.get_rename_draft().trim().to_string();
            let now = files_of(p.details.borrow().as_ref()).into_iter().find(|f| f.index == index as usize).map(|f| f.path).unwrap_or_default();
            if draft.is_empty() || draft == now {
                p.renaming.set(None);
                p.render();
                // the box is gone, and the keyboard with it: the window takes it (round 98, R7)
                p.win.invoke_focus_window();
                return;
            }
            let (core, id) = (app::core(), DownloadId(p.id));
            let me2 = Rc::downgrade(&p);
            p.busy.set(true);
            p.render();
            app::spawn(async move { core.rename_torrent_file(id, index as usize, draft).await }, move |r| {
                let Some(p) = me2.upgrade() else { return };
                p.busy.set(false);
                match r {
                    Ok(()) => {
                        p.renaming.set(None);
                        p.win.invoke_focus_window();
                    }
                    Err(e) => failed(p.id, &e.into()),
                }
                p.read_details();
                p.render();
            });
        });
        let me = Rc::downgrade(self);
        w.on_rename_cancel(move || {
            if let Some(p) = me.upgrade() {
                p.renaming.set(None);
                p.render();
            }
        });
        let me = Rc::downgrade(self);
        w.on_piece_mode_chosen(move |n| {
            let Some(p) = me.upgrade() else { return };
            let Some(mode) = PIECE_MODES.get(n as usize).map(|x| x.0) else { return };
            let (core, id) = (app::core(), DownloadId(p.id));
            p.run(async move { core.set_torrent_piece_mode(id, mode).await });
        });
        let me = Rc::downgrade(self);
        w.on_upload_chosen(move |n| {
            let Some(p) = me.upgrade() else { return };
            let Some(bps) = p.uploads.borrow().get(n as usize).copied() else { return };
            let (core, id) = (app::core(), DownloadId(p.id));
            p.run(async move { core.set_torrent_upload_limit(id, bps).await });
        });
        let me = Rc::downgrade(self);
        w.on_limits_done(move || {
            let Some(p) = me.upgrade() else { return };
            let (c, s) = (parse_limit(&p.win.get_conns(), 2), parse_limit(&p.win.get_slots(), 1));
            let (Ok(c), Ok(s)) = (c, s) else {
                say(p.id, app::lang().s("torrent.limits.invalid"), String::new(), NoticeKind::Warn);
                return;
            };
            let tor = p.details.borrow().as_ref().and_then(|x| x.torrent.as_ref()).map(|t| (t.max_connections, t.max_uploads));
            if tor == Some((c, s)) {
                return;
            }
            let (core, id) = (app::core(), DownloadId(p.id));
            p.run(async move { core.set_torrent_peer_limits(id, c, s).await });
        });
        let me = Rc::downgrade(self);
        w.on_super_seeding_toggled(move || {
            let Some(p) = me.upgrade() else { return };
            let on = !p.details.borrow().as_ref().and_then(|x| x.torrent.as_ref()).is_some_and(|t| t.super_seeding);
            let (core, id) = (app::core(), DownloadId(p.id));
            p.run(async move { core.set_torrent_super_seeding(id, on).await });
        });
        let me = Rc::downgrade(self);
        w.on_dialog_answer(move |a| {
            let Some(p) = me.upgrade() else { return };
            let ok = p.ask.borrow_mut().take();
            p.win.set_dialog(Dialog::default());
            if a.as_str() == "ok" {
                if let Some(f) = ok {
                    f();
                }
            }
        });
    }

    /// A command for this torrent: the buttons wait, a refusal is said, the details are read again.
    fn run<E: Into<crate::error::UiError> + Send + 'static>(self: &Rc<Self>, fut: impl std::future::Future<Output = Result<(), E>> + Send + 'static) {
        self.then(fut, |_, _| {});
    }

    fn then<T: Send + 'static, E: Into<crate::error::UiError> + Send + 'static>(self: &Rc<Self>, fut: impl std::future::Future<Output = Result<T, E>> + Send + 'static, done: impl FnOnce(&Rc<Pw>, T) + 'static) {
        self.busy.set(true);
        self.render();
        let me = Rc::downgrade(self);
        app::spawn(fut, move |r| {
            let Some(p) = me.upgrade() else { return };
            p.busy.set(false);
            match r {
                Ok(v) => done(&p, v),
                Err(e) => failed(p.id, &e.into()),
            }
            p.read_details();
            p.render();
        });
    }

    /// `useConfirm`: a question over this window; `ok` runs on its OK.
    fn confirm(&self, d: Dialog, ok: impl Fn() + 'static) {
        *self.ask.borrow_mut() = Some(Box::new(ok));
        self.win.set_dialog(Dialog { shown: true, ..d });
    }

    /// Where to move the data was picked: asked about, then moved.
    fn move_to(self: &Rc<Self>, folder: String) {
        let t = app::lang();
        let me = Rc::downgrade(self);
        let f = folder.clone();
        self.confirm(
            Dialog { kind: 0, title: t.s("torrent.move.title").into(), body: t.s("torrent.move.body").into(), detail: folder.into(), ok: t.s("torrent.move.confirm").into(), ok_kind: 1, cancel: t.s("common.cancel").into(), ..Default::default() },
            move || {
                let Some(p) = me.upgrade() else { return };
                // one move at a time (a window opened while it runs shows it running)
                if move_running(p.id) {
                    return;
                }
                move_started(p.id);
                p.render();
                let (core, id, folder) = (app::core(), DownloadId(p.id), f.clone());
                let n = p.id;
                // its end is the download's, whichever window is open for it by then (round 98, R6)
                app::spawn(async move { core.move_torrent_data(id, folder).await }, move |r| {
                    let cancelled = move_finished(n);
                    match r {
                        Ok(()) => say(n, app::lang().s("torrent.move.done"), String::new(), NoticeKind::Success),
                        // a cancelled move is said by its Cancel, not as a failure
                        Err(e) if !cancelled => failed(n, &e.into()),
                        Err(_) => {}
                    }
                    if let Some(p) = OPEN.with(|m| m.borrow().get(&n).cloned()) {
                        p.read_details();
                        p.render();
                    }
                });
            },
        );
    }

    fn act(self: &Rc<Self>, what: &str) {
        let t = app::lang();
        let (core, id) = (app::core(), DownloadId(self.id));
        let name = self.download().map(|d| d.file_name).unwrap_or_default();
        match what {
            // MoveData: a folder, asked about, then moved (Cancel stops it between files and moves everything back)
            "move" => {
                let me = Rc::downgrade(self);
                crate::aside::pick(self.win.window(), rfd::FileDialog::new(), crate::aside::Ask::Folder, move |p| {
                    if let Some(w) = me.upgrade() {
                        w.move_to(p.to_string_lossy().into_owned());
                    }
                });
            }
            "cancel-move" => {
                let n = self.id;
                move_cancel_asked(n, true);
                app::spawn(async move { core.cancel_torrent_move(id).await }, move |r| match r {
                    Ok(()) => say(n, app::lang().s("torrent.move.cancelled"), String::new(), NoticeKind::Info),
                    // it finished first: the move stands, and its own toast says so
                    Err(e) => {
                        move_cancel_asked(n, false);
                        failed(n, &e.into());
                    }
                });
            }
            "recheck" => self.run(async move { core.recheck_torrent(id).await }),
            "copy-link" => self.copy_link(false),
            "copy-secrets" => {
                let me = Rc::downgrade(self);
                self.confirm(
                    Dialog { kind: 1, title: t.s("torrent.share.secretsTitle").into(), body: t.s("torrent.share.secretsBody").into(), ok: t.s("torrent.share.secretsCopy").into(), ok_kind: 3, cancel: t.s("common.cancel").into(), ..Default::default() },
                    move || {
                        if let Some(p) = me.upgrade() {
                            p.copy_link(true);
                        }
                    },
                );
            }
            "copy-v1" | "copy-v2" => {
                let ids = self.ids.borrow().clone();
                if let Some(h) = if what == "copy-v1" { ids.0 } else { ids.1 } {
                    if crate::shellops::copy_text(&h) {
                        say(self.id, t.s("torrent.share.hashCopied"), String::new(), NoticeKind::Success);
                    } else {
                        say(self.id, t.s("error.command.generic"), String::new(), NoticeKind::Warn);
                    }
                }
            }
            "export" => {
                let me = Rc::downgrade(self);
                let dialog = rfd::FileDialog::new().set_file_name(format!("{}.torrent", if name.is_empty() { "torrent" } else { name.as_str() })).add_filter("Torrent", &["torrent"]);
                crate::aside::pick(self.win.window(), dialog, crate::aside::Ask::Save, move |path| {
                    let Some(w) = me.upgrade() else { return };
                    let path = path.to_string_lossy().into_owned();
                    w.then(async move { core.export_torrent(id, path).await }, |p, done| {
                        let t = app::lang();
                        let text = if done.private {
                            t.s("torrent.share.exportedPrivate")
                        } else if done.omitted > 0 {
                            t.t("torrent.share.exportedWithout", &[("count", (done.omitted as i64).into())])
                        } else {
                            t.s("torrent.share.exported")
                        };
                        // with where it was written (the path was never shown anywhere)
                        say(p.id, text, done.path, NoticeKind::Success);
                    });
                });
            }
            "edit" => {
                let list = self.details.borrow().as_ref().and_then(|x| x.torrent.as_ref()).map(|t| t.trackers.join("\n")).unwrap_or_default();
                self.win.set_draft(list.into());
                self.editing.set(true);
                self.render();
            }
            "cancel-edit" => {
                self.editing.set(false);
                self.render();
            }
            "save" => {
                let list: Vec<String> = self.win.get_draft().lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
                self.then(async move { core.set_torrent_trackers(id, Some(list)).await }, |p, _| p.editing.set(false));
            }
            "use-own" => self.run(async move { core.set_torrent_trackers(id, None).await }),
            "announce" => self.then(async move { core.reannounce_torrent(id).await }, |p, _| say(p.id, app::lang().s("torrent.trackers.announced"), String::new(), NoticeKind::Info)),
            "seed" => self.run(async move { core.seed_torrent(id).await }),
            "stop-seeding" => self.run(async move { core.stop_seeding(id).await }),
            "seed-rule" => crate::options::open(Some("torrents")),
            _ => {}
        }
    }

    /// Copy Magnet Link: the link the Core builds, private trackers only when asked.
    fn copy_link(self: &Rc<Self>, with_secrets: bool) {
        let (core, id) = (app::core(), DownloadId(self.id));
        self.then(async move { core.torrent_link(id, with_secrets).await }, |p, got| {
            let t = app::lang();
            crate::clipboard::note_own_copy(&got.link);
            if crate::shellops::copy_text(&got.link) {
                say(p.id, if got.omitted > 0 { t.t("torrent.share.copiedWithout", &[("count", (got.omitted as i64).into())]) } else { t.s("torrent.share.copied") }, String::new(), NoticeKind::Success);
            } else {
                say(p.id, t.s("error.command.generic"), String::new(), NoticeKind::Warn);
            }
        });
    }

    fn read_ids(self: &Rc<Self>) {
        if !self.download().is_some_and(|d| crate::model::protocol_group(&d) == "torrent") {
            return;
        }
        let (core, id) = (app::core(), DownloadId(self.id));
        let me = Rc::downgrade(self);
        app::spawn(async move { core.torrent_identities(id).await }, move |r| {
            if let (Some(p), Ok(ids)) = (me.upgrade(), r) {
                *p.ids.borrow_mut() = (ids.v1, ids.v2);
                p.render();
            }
        });
    }

    /// Once a second: the peers every 2 s and the trackers' answers every 3 s while
    /// their section is open, it runs, and the window is not minimised.
    fn live(self: &Rc<Self>) {
        let n = self.seconds.get();
        self.seconds.set(n.wrapping_add(1));
        let Some(d) = self.download() else { return };
        let tab = self.tab.borrow().clone();
        if !active(&d) || self.win.window().is_minimized() {
            if self.peer_list.borrow().is_some() || self.tracker_live.borrow().is_some() {
                *self.peer_list.borrow_mut() = None;
                self.peer_seen.borrow_mut().clear();
                *self.tracker_live.borrow_mut() = None;
                self.render();
            }
            return;
        }
        let (core, id) = (app::core(), DownloadId(self.id));
        if tab == "peers" && n % 2 == 0 {
            let me = Rc::downgrade(self);
            app::spawn(async move { core.torrent_peers(id).await }, move |r| {
                let Some(p) = me.upgrade() else { return };
                let list = r.unwrap_or_default();
                p.peers_observed.set(rates_observed(&list));
                let lines = peer_lines(&list, &mut p.peer_seen.borrow_mut(), std::time::Instant::now(), &app::lang());
                *p.peer_list.borrow_mut() = Some(lines);
                p.render();
            });
        } else if tab == "trackers" && n % 3 == 0 {
            let me = Rc::downgrade(self);
            app::spawn(async move { core.torrent_trackers(id).await }, move |r| {
                let Some(p) = me.upgrade() else { return };
                *p.tracker_live.borrow_mut() = r.ok().map(|l| l.into_iter().map(|x| (x.url.clone(), x)).collect());
                p.render();
            });
        }
    }

    fn render_torrent(&self, d: &DownloadSummary, details: Option<&DownloadDetails>, tab: &str, t: &I18n) {
        let tor = details.and_then(|x| x.torrent.as_ref());
        let native = tor.is_some() && !by_debrid(details);
        self.win.set_native(native);
        self.win.set_busy(self.busy.get());
        self.win.set_moving(move_running(self.id));
        // Files
        let files = files_of(details);
        self.win.set_files_editable(!by_debrid(details));
        self.win.set_files_note(if tab == "files" && files.is_empty() { t.s("torrent.noFilesYet").into() } else { "".into() });
        sync(&self.files, if tab == "files" { file_lines(&files, self.renaming.get(), t) } else { Vec::new() });
        self.win.set_file_prios(ModelRc::new(VecModel::from(FILE_PRIORITIES.iter().map(|x| SharedString::from(t.s(x.1))).collect::<Vec<_>>())));
        self.win.set_piece_modes(ModelRc::new(VecModel::from(PIECE_MODES.iter().map(|x| SharedString::from(t.s(x.1))).collect::<Vec<_>>())));
        self.win.set_piece_mode(tor.and_then(|x| PIECE_MODES.iter().position(|m| m.0 == x.piece_mode)).unwrap_or(0) as i32);
        self.win.set_can_recheck(crate::commands::allows(d, "recheck"));
        // Peers
        let uploads = limit_choices(d.upload_limit_bps);
        self.win.set_uploads(ModelRc::new(VecModel::from(
            uploads.iter().map(|l| SharedString::from(l.map(|b| t.limit_speed(b)).unwrap_or_else(|| t.s("torrent.uploadFollowsGlobal")))).collect::<Vec<_>>(),
        )));
        self.win.set_upload(uploads.iter().position(|l| *l == d.upload_limit_bps).unwrap_or(0) as i32);
        *self.uploads.borrow_mut() = uploads;
        let limits = tor.map(|x| (x.max_connections, x.max_uploads));
        if limits.is_some() && limits != self.limits_seen.get() {
            self.limits_seen.set(limits);
            let (c, s) = limits.unwrap_or_default();
            self.win.set_conns(c.map(|v| v.to_string()).unwrap_or_default().into());
            self.win.set_slots(s.map(|v| v.to_string()).unwrap_or_default().into());
        }
        self.win.set_finished(d.state == DownloadState::Completed);
        self.win.set_super_seeding(tor.is_some_and(|x| x.super_seeding));
        let running = active(d);
        let peers = self.peer_list.borrow().clone();
        self.win.set_peers_note(match (tab, running, &peers) {
            ("peers", false, _) => t.s("props.peers.notRunning").into(),
            ("peers", true, None) => t.s("table.loading").into(),
            ("peers", true, Some(l)) if l.is_empty() => t.s("props.peers.none").into(),
            _ => "".into(),
        });
        self.win.set_peers_observed(self.peers_observed.get());
        sync_by(&self.peers, if tab == "peers" && running { peers.unwrap_or_default() } else { Vec::new() }, same_line);
        // Trackers
        let ids = self.ids.borrow().clone();
        self.win.set_has_v1(ids.0.is_some());
        self.win.set_has_v2(ids.1.is_some());
        let list = tor.map(|x| x.trackers.clone()).unwrap_or_default();
        let proxied = tor.is_some_and(|x| x.proxied);
        let live = self.tracker_live.borrow();
        let lines: Vec<TrackerLine> = list
            .iter()
            .enumerate()
            .map(|(i, u)| {
                // through a SOCKS5 proxy only what the engine sends through it is used (no answer: not used)
                let unused = proxied && tor.and_then(|x| x.trackers_proxyable.get(i)).copied() != Some(true);
                let answer = if unused { t.s("torrent.trackerNotProxied") } else { live.as_ref().and_then(|m| m.get(u)).map(|a| tracker_answer(a, t)).unwrap_or_default() };
                TrackerLine { url: mask_tracker(u).into(), answer: answer.into() }
            })
            .collect();
        sync(&self.trackers, if tab == "trackers" { lines } else { Vec::new() });
        self.win.set_trackers_note(if tab == "trackers" && list.is_empty() { t.s(if proxied { "torrent.noTrackersProxied" } else { "torrent.noTrackers" }).into() } else { "".into() });
        self.win.set_live_note(!list.is_empty() && !running);
        self.win.set_custom_trackers(tor.is_some_and(|x| x.custom_trackers));
        self.win.set_editing(self.editing.get());
        self.win.set_can_announce(running && !list.is_empty());
        // Seeding
        self.win.set_can_seed(crate::commands::allows(d, "seed"));
        self.win.set_can_stop_seeding(crate::commands::allows(d, "stopSeeding"));
    }
}

/// One priority per file shown, in their order: the one changed, the chosen
/// files their own (`skip` as normal), an unticked file skipped.
pub fn priorities_for(files: &[voltget_app_api::TorrentFileEntry], index: usize, want: FilePriority) -> Vec<FilePriority> {
    files
        .iter()
        .map(|f| {
            if f.index == index {
                want
            } else if f.selected {
                if f.priority == FilePriority::Skip { FilePriority::Normal } else { f.priority }
            } else {
                FilePriority::Skip
            }
        })
        .collect()
}

fn file_lines(files: &[voltget_app_api::TorrentFileEntry], renaming: Option<usize>, t: &I18n) -> Vec<TorFile> {
    files
        .iter()
        .map(|f| TorFile {
            index: f.index as i32,
            name: f.path.as_str().into(),
            tip: f.original_path.as_ref().map(|o| t.t("torrent.rename.was", &[("name", o.as_str().into())])).unwrap_or_default().into(),
            pct: t.percent(if f.length > 0 { f.downloaded_bytes as f64 / f.length as f64 } else { 0.0 }).into(),
            size: t.bytes(f.length).into(),
            selected: f.selected,
            prio: FILE_PRIORITIES.iter().position(|p| p.0 == f.priority).unwrap_or(1) as i32,
            editing: renaming == Some(f.index),
        })
        .collect()
}

/// `parseLimit`: a whole number from `min` to 65535, or empty (none of its own).
pub fn parse_limit(text: &str, min: u32) -> Result<Option<u32>, ()> {
    let s = text.trim();
    if s.is_empty() {
        return Ok(None);
    }
    match s.parse::<u32>() {
        Ok(n) if n >= min && n <= 65535 => Ok(Some(n)),
        _ => Err(()),
    }
}

/// Peers: who it is talking to, and what it has given back.
pub fn peer_rows(d: &DownloadSummary, details: Option<&DownloadDetails>, t: &I18n) -> Vec<PropRow> {
    let live = d.torrent.as_ref();
    let uploaded = live.map(|x| x.uploaded_bytes).or_else(|| details.and_then(|x| x.torrent.as_ref()).map(|x| x.uploaded_bytes)).unwrap_or(0);
    let dash = || "—".to_string();
    vec![
        row(
            t.s("props.tab.peers"),
            live.map(|x| t.t("torrent.peerCount", &[("connected", (x.peers_connected as i64).into()), ("known", (x.peers_known as i64).into())])).unwrap_or_else(dash),
        ),
        row(t.s("torrent.uploaded"), t.ltr(&t.bytes(uploaded))),
        row(t.s("torrent.ratio"), t.ltr(&t.num(crate::columns::share_ratio(d), 2))),
        row(t.s("column.speed"), live.filter(|x| x.upload_bps > 0).map(|x| t.ltr(&t.rate(x.upload_bps))).unwrap_or_else(dash)),
        // past the 99 hours the clock stops at, hours and minutes (batch 3 review: an empty cell)
        row(t.s("torrent.seeded"), live.filter(|x| x.seeded_secs > 0).map(|x| crate::progress::span_ltr(x.seeded_secs, t)).unwrap_or_else(dash)),
        PropRow { kind: 6, ..row(t.s("torrent.uploadLimit"), String::new()) },
    ]
}

/// `PEER_CONNECTION`: how a peer is reached, said plainly.
fn connection_key(c: &str) -> Option<&'static str> {
    match c {
        "tcp" => Some("props.peers.tcp"),
        "utp" => Some("props.peers.utp"),
        "web" => Some("props.peers.web"),
        "socks" => Some("props.peers.socks"),
        _ => None,
    }
}

/// `peerDetail`: what the engine says about a peer beyond its numbers.
pub fn peer_detail(p: &TorrentPeer, t: &I18n, show_adapter: bool) -> String {
    let mut parts = Vec::new();
    if p.seed {
        parts.push(t.s("props.peers.detail.seed"));
    }
    if p.encrypted {
        parts.push(t.s("props.peers.detail.encrypted"));
    }
    parts.push(t.s(if p.incoming { "props.peers.detail.incoming" } else { "props.peers.detail.outgoing" }));
    if p.snubbed {
        parts.push(t.s("props.peers.detail.snubbed"));
    }
    let via: Vec<String> = p
        .found_via
        .iter()
        .map(|s| match s.as_str() {
            "tracker" => t.s("props.peers.source.tracker"),
            "resume" => t.s("props.peers.source.resume"),
            other => other.to_uppercase(),
        })
        .collect();
    if !via.is_empty() {
        parts.push(t.t("props.peers.detail.foundVia", &[("sources", via.join(", ").as_str().into())]));
    }
    if let Some(a) = p.adapter.as_ref().filter(|_| show_adapter) {
        parts.push(t.t("props.peers.detail.adapter", &[("adapter", a.as_str().into())]));
    }
    parts.join(" · ")
}

/// `PeerList`: each peer with its payload rates as the engine measures them
/// (libtorrent's own, RC2 issue 10), the fastest first. From a Core that does
/// not report them, the rates worked out between this reading and the last
/// one ([`rates_observed`] says when the window's note is due).
pub fn peer_lines(list: &[TorrentPeer], seen: &mut HashMap<String, (u64, u64, std::time::Instant)>, now: std::time::Instant, t: &I18n) -> Vec<PeerLine> {
    let mut next = HashMap::new();
    let mut rows: Vec<(Option<f64>, Option<f64>, &TorrentPeer)> = list
        .iter()
        .map(|p| {
            let before = seen.get(&p.address).copied();
            next.insert(p.address.clone(), (p.downloaded_bytes, p.uploaded_bytes, now));
            let rate = |b: Option<(u64, u64, std::time::Instant)>, down: bool| {
                b.and_then(|(d, u, at)| {
                    let secs = now.duration_since(at).as_secs_f64();
                    (secs > 0.0).then(|| ((if down { p.downloaded_bytes as f64 - d as f64 } else { p.uploaded_bytes as f64 - u as f64 }) / secs).max(0.0))
                })
            };
            (rate(before, true), rate(before, false), p)
        })
        .collect();
    // the engine's rate where it gave one: the order follows it too
    let down_of = |r: &(Option<f64>, Option<f64>, &TorrentPeer)| r.2.download_bps.map(|b| b as f64).or(r.0);
    *seen = next;
    rows.sort_by(|a, b| {
        down_of(b).unwrap_or(0.0).total_cmp(&down_of(a).unwrap_or(0.0)).then(b.2.downloaded_bytes.cmp(&a.2.downloaded_bytes)).then(a.2.address.cmp(&b.2.address))
    });
    let adapters: std::collections::HashSet<&str> = list.iter().filter_map(|p| p.adapter.as_deref()).collect();
    // the engine's measured rate as it is, a measured 0 included; else the window's own as it is
    // (not cut to whole bytes), where none yet, or under 1 B/s as before, reads "—"
    let rate_of = |engine: Option<u64>, v: Option<f64>| match engine {
        Some(b) => t.rate3(b as f64),
        None => v.filter(|b| b.is_finite() && *b >= 1.0).map(|b| t.rate3(b)).unwrap_or_else(|| "—".into()),
    };
    rows.into_iter()
        .map(|(down, up, p)| {
            let cells: Vec<SharedString> = vec![
                p.address.as_str().into(),
                p.client.clone().unwrap_or_else(|| "—".into()).into(),
                p.connection.as_deref().and_then(connection_key).map(|k| t.s(k)).unwrap_or_else(|| "—".into()).into(),
                t.percent(p.progress_ppm as f64 / 1_000_000.0).into(),
                rate_of(p.download_bps, down).into(),
                rate_of(p.upload_bps, up).into(),
                t.bytes(p.downloaded_bytes).into(),
                t.bytes(p.uploaded_bytes).into(),
            ];
            PeerLine { address: p.address.as_str().into(), detail: peer_detail(p, t, adapters.len() > 1).into(), cells: ModelRc::new(VecModel::from(cells)) }
        })
        .collect()
}

/// Whether some peer's rate is the window's own (the Core did not report the
/// engine's): only then does the list say its rates were worked out here.
pub fn rates_observed(list: &[TorrentPeer]) -> bool {
    list.iter().any(|p| p.download_bps.is_none() || p.upload_bps.is_none())
}

/// `maskTracker`: a passkey-like run (16 or more letters and digits after a
/// `/` or `=`, up to the next `/ ? & #` or the end) is never shown.
pub fn mask_tracker(url: &str) -> String {
    let c: Vec<char> = url.chars().collect();
    let mut out = String::with_capacity(url.len());
    let mut i = 0;
    while i < c.len() {
        out.push(c[i]);
        if c[i] == '/' || c[i] == '=' {
            let mut j = i + 1;
            while j < c.len() && c[j].is_ascii_alphanumeric() {
                j += 1;
            }
            if j - (i + 1) >= 16 && (j == c.len() || matches!(c[j], '/' | '?' | '&' | '#')) {
                out.push_str("•••");
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `TrackerAnswer`: how one tracker last answered; its own words as given.
fn tracker_answer(a: &TorrentTracker, t: &I18n) -> String {
    match snake(&a.state).as_str() {
        "working" => {
            let mut s = t.s("torrent.tracker.working");
            if let (Some(seeds), Some(peers)) = (a.seeds, a.peers) {
                s += &format!(" · {}", t.t("torrent.tracker.counts", &[("seeds", (seeds as i64).into()), ("peers", (peers as i64).into())]));
            }
            s
        }
        "contacting" => t.s("torrent.tracker.contacting"),
        "failing" => {
            let mut s = t.s("torrent.tracker.failing");
            if let Some(m) = &a.message {
                s += &format!(" · \u{2068}{m}\u{2069}");
            }
            s
        }
        _ => t.s("torrent.tracker.notContacted"),
    }
}

/// Trackers: what identifies it.
pub fn tracker_rows(details: Option<&DownloadDetails>, t: &I18n) -> Vec<PropRow> {
    let tor = details.and_then(|x| x.torrent.as_ref());
    vec![
        PropRow { kind: 8, ..row(t.s("torrent.infoHash"), tor.map(|x| t.ltr(&x.info_hash)).unwrap_or_else(|| "—".into())) },
        row(t.s("props.size"), tor.map(|x| t.ltr(&t.bytes(x.total_bytes))).unwrap_or_else(|| "—".into())),
        row(t.s("torrent.pieceSize"), tor.filter(|x| x.piece_length > 0).map(|x| t.ltr(&t.bytes(x.piece_length))).unwrap_or_else(|| "—".into())),
    ]
}

/// `seedRule`: the rule a torrent follows when it finishes, as one line.
pub fn seed_rule(policy: &voltget_app_api::SeedPolicy, t: &I18n) -> String {
    let mode = snake(&policy.mode);
    let label = t.s(&format!("options.torrents.mode.{mode}"));
    match mode.as_str() {
        "ratio" => format!("{label} · {}", t.num(policy.ratio, 2)),
        "time" => format!("{label} · {}", t.duration(policy.minutes as u64 * 60)),
        _ => label,
    }
}

/// Seeding: what it has given back and is giving now, the rule it follows
/// when it finishes and where that rule is set.
pub fn seeding_rows(d: &DownloadSummary, t: &I18n) -> Vec<PropRow> {
    let tor = d.torrent.as_ref();
    let seeding = crate::model::status_of(d, None) == crate::model::Status::Seeding;
    let (policy, category) = crate::windows::main().and_then(|m| m.seed_rule(&d.category)).unwrap_or_default();
    vec![
        row(t.s("column.status"), t.s(crate::model::status_of(d, None).def().label)),
        row(t.s("progress.upload"), tor.filter(|_| seeding).map(|x| t.ltr(&t.rate(x.upload_bps))).unwrap_or_else(|| "—".into())),
        row(t.s("torrent.uploaded"), t.ltr(&t.bytes(tor.map(|x| x.uploaded_bytes).unwrap_or(0)))),
        row(t.s("torrent.ratio"), t.ltr(&t.num(crate::columns::share_ratio(d), 2))),
        row(t.s("torrent.seeded"), tor.filter(|x| x.seeded_secs > 0).map(|x| t.duration(x.seeded_secs)).unwrap_or_else(|| "—".into())),
        row(t.s("props.seed.rule"), seed_rule(&policy, t)),
        PropRow {
            kind: 7,
            ..row(String::new(), match category {
                Some(name) => t.t("props.seed.ruleCategory", &[("name", name.as_str().into())]),
                None => t.s("props.seed.ruleGlobal"),
            })
        },
    ]
}

#[cfg(test)]
mod torrent_tests {
    use super::*;

    fn file(index: usize, selected: bool, priority: &str) -> voltget_app_api::TorrentFileEntry {
        serde_json::from_value(serde_json::json!({ "index": index, "path": format!("f{index}"), "length": 100, "selected": selected, "priority": priority, "downloaded_bytes": 25 })).expect("a file")
    }

    /// Round 98 (R15): a renamed file's original name, which the shell has
    /// always worked out, reaches the row: it is what a screen reader says of
    /// the file's box (the reference's `title`). The row never read it.
    #[test]
    fn a_renamed_files_own_name_reaches_its_row() {
        let t = I18n::new("en");
        let renamed: voltget_app_api::TorrentFileEntry =
            serde_json::from_value(serde_json::json!({ "index": 0, "path": "new/name.bin", "length": 100, "selected": true, "priority": "normal", "downloaded_bytes": 0, "original_path": "old/name.bin" })).expect("a file");
        let l = file_lines(&[renamed, file(1, true, "normal")], None, &t);
        assert!(l[0].tip.contains("old/name.bin") && l[1].tip.is_empty(), "{:?} {:?}", l[0].tip, l[1].tip);
        let ui = include_str!("../ui/props.slint").replace("\r\n", "\n");
        let row = &ui[ui.find("component FileRowView ").expect("the file's row")..ui.find("component PeerCols ").expect("the peers' columns")];
        assert!(row.contains("help: root.f.tip;"), "the row gives the file's box its original name");
        let tick = &ui[ui.find("component Tick ").expect("the box")..ui.find("component FileRowView ").unwrap()];
        assert!(tick.contains("accessible-description: root.help;"), "the box says it");
    }

    /// Round 98 (R6): Move data is the Core's and runs for minutes; how it
    /// ended is said whether or not the window that asked for it is still
    /// open, and a window opened meanwhile shows it running, with its Cancel.
    /// Its result was dropped when the window had been closed, and a window
    /// reopened offered a second move.
    #[test]
    fn a_running_move_outlives_the_window_that_asked_for_it() {
        // the move's state is the download's: no window is needed to hold it
        assert!(!move_running(98_041));
        move_started(98_041);
        assert!(move_running(98_041) && !move_running(98_042));
        move_cancel_asked(98_041, true);
        assert!(move_running(98_041), "asking to cancel does not end it");
        assert!(move_finished(98_041), "it ended after its Cancel was asked");
        assert!(!move_running(98_041));
        move_started(98_041);
        move_cancel_asked(98_041, true);
        move_cancel_asked(98_041, false);
        assert!(!move_finished(98_041), "a Cancel the Core refused: the move's failure is a failure");
        // Cancel for a move that is over starts nothing
        move_cancel_asked(98_041, true);
        assert!(!move_running(98_041));
        let src = include_str!("props.rs").replace("\r\n", "\n");
        let arm = &src[src.find("            \"move\" => {").expect("Move data")..src.find("            \"cancel-move\" => {").expect("its Cancel")];
        assert!(arm.contains("w.move_to("), "the folder picked is asked about in `move_to`");
        // (RC4: the folder dialog runs off the UI thread, and what follows it is a method of its own.)
        let moved = &src[src.find("    fn move_to(").expect("what follows the folder")..src.find("    fn act(").expect("the next method")];
        let end = &moved[moved.find("core.move_torrent_data(").expect("the move")..];
        assert!(!end.contains(".upgrade()"), "the move's end does not wait on the window that asked for it");
        // with no window left a failure is still read: the main window comes forward for it, not for "moved"
        assert!(say_brings_main(false, &NoticeKind::Warn));
        assert!(!say_brings_main(false, &NoticeKind::Success) && !say_brings_main(false, &NoticeKind::Info) && !say_brings_main(true, &NoticeKind::Warn));
        assert!(end.contains("OPEN.with("), "the window open for the download now is the one refreshed");
    }

    #[test]
    fn a_files_priority_keeps_the_others() {
        let files = [file(0, true, "high"), file(1, false, "skip"), file(2, true, "skip")];
        assert_eq!(priorities_for(&files, 2, FilePriority::Max), [FilePriority::High, FilePriority::Skip, FilePriority::Max]);
        assert_eq!(priorities_for(&files, 0, FilePriority::Low), [FilePriority::Low, FilePriority::Skip, FilePriority::Normal]);
        let t = I18n::new("en");
        let l = file_lines(&files, Some(2), &t);
        assert_eq!((l[0].prio, l[1].prio, l[2].prio), (2, 1, 1));
        assert!(l[2].editing && !l[0].editing);
        assert_eq!(l[0].pct.as_str(), t.percent(0.25));
    }

    #[test]
    fn a_passkey_is_never_shown() {
        assert_eq!(mask_tracker("https://t.example/announce/0123456789abcdefXYZ"), "https://t.example/announce/•••");
        assert_eq!(mask_tracker("https://t.example/a?passkey=0123456789abcdef&x=1"), "https://t.example/a?passkey=•••&x=1");
        assert_eq!(mask_tracker("udp://tracker.invalid:80"), "udp://tracker.invalid:80");
        // short runs and runs that go on into other characters stay
        assert_eq!(mask_tracker("https://t.example/abc/0123456789abcdef.x"), "https://t.example/abc/0123456789abcdef.x");
    }

    #[test]
    fn limits_are_whole_numbers_in_range() {
        assert_eq!(parse_limit("", 2), Ok(None));
        assert_eq!(parse_limit(" 40 ", 2), Ok(Some(40)));
        assert!(parse_limit("1", 2).is_err());
        assert!(parse_limit("70000", 1).is_err());
        assert!(parse_limit("2.5", 1).is_err());
    }

    #[test]
    fn peers_rates_come_from_two_readings() {
        let t = I18n::new("en");
        let peer = |addr: &str, down: u64| -> TorrentPeer {
            serde_json::from_value(serde_json::json!({ "address": addr, "client": null, "connection": "utp", "downloaded_bytes": down, "uploaded_bytes": 0,
                "progress_ppm": 500000, "seed": false, "encrypted": true, "incoming": false, "snubbed": false, "found_via": ["dht", "tracker"], "adapter": null }))
            .expect("a peer")
        };
        let mut seen = HashMap::new();
        let t0 = std::time::Instant::now();
        let first = peer_lines(&[peer("1.1.1.1:1", 1000), peer("2.2.2.2:2", 0)], &mut seen, t0, &t);
        assert_eq!(first[0].cells.row_data(4).unwrap().as_str(), "—");
        let later = peer_lines(&[peer("1.1.1.1:1", 1000), peer("2.2.2.2:2", 4000)], &mut seen, t0 + Duration::from_secs(2), &t);
        // the one that moved 4000 B in 2 s comes first, at 2000 B/s
        assert_eq!(later[0].address.as_str(), "2.2.2.2:2");
        assert_eq!(later[0].cells.row_data(4).unwrap().as_str(), "1.953 KB/s");
        // nothing sent: a dash, not a made-up 0
        assert_eq!(later[0].cells.row_data(5).unwrap().as_str(), "—");
        assert_eq!(later[0].cells.row_data(2).unwrap().as_str(), t.s("props.peers.utp"));
        assert_eq!(later[0].cells.row_data(3).unwrap().as_str(), t.percent(0.5));
        assert!(later[0].detail.contains("DHT") && later[0].detail.contains(&t.s("props.peers.source.tracker")), "{}", later[0].detail);
    }

    #[test]
    fn peers_rates_are_the_engines_own_when_it_measured_them() {
        let t = I18n::new("en");
        let peer = |addr: &str, down: Option<u64>, up: Option<u64>| -> TorrentPeer {
            let mut v = serde_json::json!({ "address": addr, "client": "qBittorrent", "connection": "tcp", "downloaded_bytes": 5000, "uploaded_bytes": 100,
                "progress_ppm": 1000000, "seed": true, "encrypted": false, "incoming": true, "snubbed": false, "found_via": [], "adapter": null });
            if let Some(d) = down {
                v["download_bps"] = d.into();
            }
            if let Some(u) = up {
                v["upload_bps"] = u.into();
            }
            serde_json::from_value(v).expect("a peer")
        };
        let mut seen = HashMap::new();
        let t0 = std::time::Instant::now();
        let list = [peer("1.1.1.1:1", Some(1536), Some(0)), peer("2.2.2.2:2", Some(3 * 1024 * 1024), Some(512))];
        // the first reading already has rates: the engine's, not two readings apart
        let lines = peer_lines(&list, &mut seen, t0, &t);
        assert_eq!(lines[0].address.as_str(), "2.2.2.2:2", "the fastest first, by the engine's rate");
        assert_eq!(lines[0].cells.row_data(4).unwrap().as_str(), "3.000 MB/s");
        assert_eq!(lines[0].cells.row_data(5).unwrap().as_str(), "0.500 KB/s");
        assert_eq!(lines[1].cells.row_data(4).unwrap().as_str(), "1.500 KB/s");
        // a measured 0 is 0, not a dash
        assert_eq!(lines[1].cells.row_data(5).unwrap().as_str(), "0.000 KB/s");
        assert!(!rates_observed(&list), "no note that the window worked them out");
        // a Core without them: the window's own (and its note)
        let old = [peer("3.3.3.3:3", None, None)];
        assert!(rates_observed(&old));
        assert_eq!(peer_lines(&old, &mut seen, t0, &t)[0].cells.row_data(4).unwrap().as_str(), "—");
        let src = include_str!("../ui/props.slint");
        assert!(src.contains(r#"root.peers.length > 0 && root.peers-observed: Help { text: I18n.t("props.peers.observed"); }"#));
    }

    #[test]
    fn the_rule_says_its_numbers() {
        let t = I18n::new("en");
        let p: voltget_app_api::SeedPolicy = serde_json::from_value(serde_json::json!({ "mode": "ratio", "ratio": 1.5, "minutes": 60 })).expect("a policy");
        assert_eq!(seed_rule(&p, &t), format!("{} · {}", t.s("options.torrents.mode.ratio"), t.num(1.5, 2)));
        let p: voltget_app_api::SeedPolicy = serde_json::from_value(serde_json::json!({ "mode": "stop", "ratio": 1.0, "minutes": 60 })).expect("a policy");
        assert_eq!(seed_rule(&p, &t), t.s("options.torrents.mode.stop"));
    }

    #[test]
    fn a_torrent_has_its_own_sections() {
        let mut d: DownloadSummary = serde_json::from_value(serde_json::json!({
            "id": 1, "url": "magnet:?xt=urn:btih:abc", "file_name": "x", "destination": "C:\\x", "state": "queued", "total_bytes": null,
            "downloaded_bytes": 0, "speed_bps": 0, "eta_seconds": null, "created_at_unix": 0, "error": null
        }))
        .expect("a summary");
        let ids = |d: &DownloadSummary| tabs_for(d).into_iter().map(|x| x.0).collect::<Vec<_>>();
        // a magnet link not yet read: no Seeding until the engine has it
        assert_eq!(ids(&d), ["general", "transfer", "files", "peers", "trackers"]);
        d.torrent = serde_json::from_value(serde_json::json!({ "phase": "downloading", "info_hash": "abc", "uploaded_bytes": 0, "upload_bps": 0, "peers_connected": 0, "peers_known": 0, "seeded_secs": 0, "seed_waiting": false })).ok();
        assert_eq!(ids(&d), ["general", "transfer", "files", "peers", "trackers", "seeding"]);
        d.url = "https://example.com/a".into();
        d.torrent = None;
        // requirement change (RC2 issue 10): an HTTP download has its Connections and Network
        assert_eq!(ids(&d), ["general", "transfer", "connections", "network"]);
    }

    /// Batch 3 review: a torrent seeded for more than 99 hours shows how
    /// long, not an empty cell (the clock stops at 99:59:59).
    #[test]
    fn seeded_past_99_hours_is_said_in_hours_and_minutes() {
        let mut d: DownloadSummary = serde_json::from_value(serde_json::json!({
            "id": 1, "url": "magnet:?xt=urn:btih:abc", "file_name": "x", "destination": "C:\\x", "state": "completed", "total_bytes": 10,
            "downloaded_bytes": 10, "speed_bps": 0, "eta_seconds": null, "created_at_unix": 0, "error": null
        }))
        .expect("a summary");
        for lang in ["en", "ar", "fa"] {
            let t = I18n::new(lang);
            let seeded = |d: &DownloadSummary| peer_rows(d, None, &t).into_iter().find(|r| r.k.as_str() == t.s("torrent.seeded")).map(|r| r.v.to_string()).expect("a Seeded row");
            for secs in [24u64, 100 * 3600 + 120] {
                d.torrent = serde_json::from_value(serde_json::json!({ "phase": "seeding", "info_hash": "abc", "uploaded_bytes": 0, "upload_bps": 0, "peers_connected": 0, "peers_known": 0, "seeded_secs": secs, "seed_waiting": false })).ok();
                let v = seeded(&d);
                assert_eq!(v, crate::progress::span_ltr(secs, &t), "{lang} {secs}");
                assert!(!v.is_empty() && v != "—", "{lang} {secs}: {v:?}");
            }
        }
    }
}
