// SPDX-License-Identifier: AGPL-3.0-only
//! Secondary windows: Add Download, Batch, Options, Scheduler, Queue Manager,
//! Browser Integration, About, and the per-download Properties and Progress
//! windows.
//!
//! Every window is the same frontend bundle talking to the same Core through
//! the same commands and events; a window is a view, never a second engine.
//! What a window shows is decided by a small descriptor injected before the
//! page loads (`window.__VOLTGET_WINDOW__`), not by a URL the page could be
//! navigated away from.
//!
//! Rules the manager keeps:
//!
//! * **One of each tool window.** Opening Options while it is open brings the
//!   existing one forward; a second request with arguments (an Add window
//!   asked to show a new URL) is delivered to it as an event.
//! * **Owned by the main window.** On Windows an owned window stays above its
//!   owner, minimises with it and is destroyed with it, so nothing is left
//!   orphaned when the app closes. Progress windows are the exception (see
//!   [`owned_by_main`]); the shell destroys them itself when the app exits.
//! * **Centred on the owner**, clamped to the owner's monitor, so a tool window
//!   never opens on a screen the user is not looking at. Progress windows
//!   cascade from there, so several are never stacked exactly on each other.
//! * **One per download** for Properties and Progress: the label carries the
//!   download id, so asking again focuses the window that is already open.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, Runtime, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::bridge::BridgeError;

/// The WebView2 arguments every VoltGet window is made with. WebView2 takes
/// one set per profile: a window asking for others fails to open, so the main
/// window (`tauri.conf.json`), the tool windows and the notice use this one.
///
/// `--process-per-site`: every VoltGet window is the same site
/// (`tauri.localhost`), so they share one renderer process instead of a
/// whole one each (measured on c6: a download's window cost a renderer of
/// 70-110 MB working set and 35-60 MB private; shared, the tree stays at seven
/// processes, 79-145 MB less, and the main window still answers in under
/// 10 ms while a download runs). Nothing of another site is ever loaded, so no
/// isolation between sites is given up. The rest is wry's own default, which
/// setting any arguments replaces.
pub const BROWSER_ARGS: &str = "--process-per-site --disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection";

/// Label of the window the app starts with.
pub const MAIN: &str = "main";
/// The Torrent window: one at a time, fed from launches (see `launch`).
pub const TORRENT: &str = "torrent";

/// Event a running window receives when it is asked to open again with new
/// arguments.
pub const EV_WINDOW_ARGS: &str = "voltget://window_args";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    Add,
    Batch,
    Options,
    Scheduler,
    Queues,
    Browser,
    /// Adapters, live links and the engine's network policy.
    Network,
    Properties,
    About,
    /// A download's live progress, which becomes its completion window.
    Progress,
    /// A torrent before it is added: its files, and which of them to take.
    Torrent,
    /// Watched addresses: what each found, its versions, add and remove.
    Watch,
    /// The dashboard, analytics, the Security Center and the journal.
    Insights,
    /// The VoltGet Guide: getting started, how it works, troubleshooting.
    Help,
    /// RSS and Atom feeds, their rules and what they found.
    Rss,
    /// The Torrent Creator.
    Creator,
    /// The Cloud File Explorer: a connected Nextcloud or WebDAV account's
    /// files, managed in VoltGet.
    CloudExplorer,
}

impl WindowKind {
    /// Every kind, so tests over "all windows" cannot miss a new one.
    pub const ALL: [WindowKind; 17] = [
        WindowKind::Add,
        WindowKind::Batch,
        WindowKind::Options,
        WindowKind::Scheduler,
        WindowKind::Queues,
        WindowKind::Browser,
        WindowKind::Network,
        WindowKind::Properties,
        WindowKind::About,
        WindowKind::Progress,
        WindowKind::Torrent,
        WindowKind::Watch,
        WindowKind::Insights,
        WindowKind::Help,
        WindowKind::Rss,
        WindowKind::Creator,
        WindowKind::CloudExplorer,
    ];

    /// One of it at a time, rather than one per download.
    pub fn is_singleton(self) -> bool {
        !matches!(self, WindowKind::Properties | WindowKind::Progress)
    }
}

/// Label prefix of the per-download Progress windows.
pub const PROGRESS_PREFIX: &str = "progress-";

/// What a progress window becomes once its download has finished: a
/// confirmation, not a dialog, and smaller than the Progress window. The
/// progress view needs room for the networks, a graph and four figures; the
/// completion view needs the file, its source and timing, the scan's
/// verdict, the saved path and four buttons (owner addendum: ultra compact,
/// about 500 × 285 — the same structure in less space).
///
/// Width and height floor, in logical pixels. The height is a floor rather
/// than a fixed size because a long language, an expanded Details or a
/// large display scale still has to fit; `fit_window` grows past it and
/// never below it.
pub const COMPLETION: (f64, f64) = (508.0, 285.0);

/// The smallest a Progress window may be made while it shows progress: the
/// hero, the graph, the range bar, the four figures and the buttons still
/// fit, at every supported display scale. Logical pixels.
pub const PROGRESS_MIN: (f64, f64) = (708.0, 368.0);

/// The download a Progress window created for it shows, from its label. A
/// former spare shows the download it was given ([`window_download`]).
pub fn progress_download(label: &str) -> Option<u64> {
    label.strip_prefix(PROGRESS_PREFIX)?.parse().ok()
}

/// Whether a window is a Progress window (or a spare one, or the completion
/// window one became, or an Add Download window that became one: GUI-018).
pub fn is_progress(label: &str) -> bool {
    label.starts_with(PROGRESS_PREFIX) || became().lock().unwrap().contains(label)
}

// ── the Unified Smart Download Window (GUI-018) ────────────────────────────

/// Label of the first Add Download window; later ones are `add-<n>`.
pub const ADD: &str = "add";
/// The Options window: its Cloud page starts sign-ins.
pub const OPTIONS: &str = "options";

/// Whether a window that closes ends the Core's cloud sign-ins (GUI-106): the
/// page that showed them is gone with it, and a destroyed page runs none of
/// its own clean-up.
pub fn ends_cloud_sign_ins(label: &str) -> bool {
    label == OPTIONS
}

/// Add Download windows that became a download's Progress window, by label.
/// A window keeps its label for life, so the label alone no longer says what
/// the window is: these are Progress windows now ([`is_progress`]), and the
/// next Add Download is made under a new label ([`add_label`]).
fn became() -> &'static Mutex<std::collections::HashSet<String>> {
    static B: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    B.get_or_init(Default::default)
}

/// The label the Add Download window has now, or gets when it is made.
fn add_current() -> &'static Mutex<(String, u32)> {
    static A: std::sync::OnceLock<Mutex<(String, u32)>> = std::sync::OnceLock::new();
    A.get_or_init(|| Mutex::new((ADD.to_string(), 1)))
}

/// Whether `label` is an Add Download window (and has not become a download's
/// Progress window).
pub fn is_add(label: &str) -> bool {
    (label == ADD || label.strip_prefix("add-").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
        && !became().lock().unwrap().contains(label)
}

/// The label for Add Download: the one it has, or, once that window became a
/// Progress window, the next free `add-<n>`. `taken` says whether a window
/// with a label exists.
pub fn add_label(taken: impl Fn(&str) -> bool) -> String {
    let mut a = add_current().lock().unwrap();
    let (current, seq) = &mut *a;
    *current = next_add_label(current, seq, |l| became().lock().unwrap().contains(l), taken);
    current.clone()
}

/// The Add label after `current`: `current` itself while it is still Add
/// Download's, else the next `add-<n>` (counting on from `seq`) that is
/// neither a window nor a former Add window.
pub fn next_add_label(current: &str, seq: &mut u32, became: impl Fn(&str) -> bool, taken: impl Fn(&str) -> bool) -> String {
    if !became(current) {
        return current.to_string();
    }
    loop {
        *seq += 1;
        let next = format!("add-{seq}");
        if !taken(&next) && !became(&next) {
            return next;
        }
    }
}

/// Download Now in Add Download: the Add window becomes download `id`'s
/// Progress window — the same native window, its label kept the way a former
/// spare's is (`Pool.adopted`) — rather than giving way to another window.
///
/// The window leaves the main window (a Progress window is not owned: it has
/// its own life, its own taskbar button, and does not go to the tray with the
/// main window), takes the Progress window's size and floor at the place it
/// is, and can be maximised. What its probe of the link kept for the download
/// (the warm connection, the prefetched first bytes: ENG-017, PB-9) is handed
/// to the download instead of being let go with the Add window's role: the
/// download takes it as it starts, and whatever it did not take is let go
/// once it is past its start ([`crate::DialogProbes::hand_over`]).
///
/// False, and nothing changed, when the caller is not the Add window, or the
/// download already has a window of its own: then Add closes as before.
#[tauri::command]
pub fn add_becomes_progress<R: Runtime>(window: WebviewWindow<R>, id: u64) -> bool {
    let app = window.app_handle().clone();
    let label = window.label().to_string();
    if !is_add(&label) || progress_window(&app, id).is_some() {
        return false;
    }
    let Some(pool) = app.try_state::<ProgressPool>() else { return false };
    {
        let mut p = pool.0.lock().unwrap();
        p.adopted.insert(id, label.clone());
        p.touch(Instant::now());
    }
    became().lock().unwrap().insert(label.clone());
    if let Some(a) = app.try_state::<crate::lifecycle::AppAdoptions>() {
        a.0.lock().unwrap().taken(id);
    }
    if let Some(probes) = app.try_state::<crate::DialogProbes>() {
        probes.hand_over(&label, id);
    }
    crate::settle_handed_probes_later(&app, id);
    trace::stamp(&label, "became-progress");
    into_progress_window(&app, &window, id);
    true
}

/// The native side of [`add_becomes_progress`]: ownership, taskbar button,
/// maximise, the Progress window's size and floor, kept where it is and on
/// its monitor (as a Progress window handed Add's place is: [`place`]).
fn into_progress_window<R: Runtime>(app: &AppHandle<R>, window: &WebviewWindow<R>, id: u64) {
    // Add's centre, before it grows: the Progress window it becomes is
    // centred there (GUI-063: Add opened over a minimised main is centred on
    // main's restored rectangle, and so is the first Progress window).
    let centre = centre_of(window);
    unown(window);
    taskbar_button(window);
    let _ = window.set_maximizable(true);
    let z = crate::dev_zoom_factor();
    if let Ok(s) = spec(WindowKind::Progress, Some(id)) {
        let _ = window.set_min_size(Some(tauri::LogicalSize::new(s.min_width * z, s.min_height * z)));
        let _ = window.set_size(tauri::LogicalSize::new(s.width * z, s.height * z));
    }
    // Where it is now: its centre stays, the whole window on its monitor,
    // and its floor lowered to a small display's room (GUI-062).
    if let Some(c) = centre {
        handovers().lock().unwrap().insert(id, (c, Instant::now()));
    }
    place(app, window, WindowKind::Progress, Some(id));
}

/// A window that is no longer owned by the main window (`GWLP_HWNDPARENT` is
/// the owner of a top-level window). Called on the UI thread.
fn unown<R: Runtime>(window: &WebviewWindow<R>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_HWNDPARENT};
        let Ok(hwnd) = window.hwnd() else { return };
        // SAFETY: a live top-level window handle of this process; a zero
        // owner is what an unowned window has.
        unsafe {
            SetWindowLongPtrW(hwnd.0 as _, GWLP_HWNDPARENT, 0);
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}

// ── pre-warmed Progress windows ────────────────────────────────────────────

/// Event a spare Progress window receives when it is given a download.
pub const EV_PROGRESS_TARGET: &str = "voltget://progress_target";
/// Label prefix of a spare Progress window.
const SPARE_PREFIX: &str = "progress-s";
/// How long a spare is kept with nothing that might need it: no transfer
/// without a window of its own reporting progress. A minute, not the five it
/// was: the spare is a whole renderer (about 70 MB) and it hears every
/// download's events.
pub const SPARE_IDLE: Duration = Duration::from_secs(60);
/// After a spare is used, how long before the next one is made: off the
/// path of the window just shown and whatever the user does next.
const SPARE_AGAIN: Duration = Duration::from_millis(1500);

/// A Progress window made before it is asked for.
///
/// Almost all of the time between a double-click and a new Progress window
/// is making a web view and starting its page (measured on a debug build:
/// the window on screen after ~106 ms, still empty; its first frame at
/// ~237 ms). A spare has done all of that already, hidden: its page is
/// running and subscribed to the Core like any window's. Opening a
/// download's window gives the spare that download — an event its page
/// re-renders from, with the state it already holds — and shows it; the
/// next spare is made in the background.
///
/// It costs a web view process (about 70 MB), so one exists only while
/// something may want it — a transfer reporting progress that has no window
/// of its own — and goes after [`SPARE_IDLE`] without one. A download added in
/// Add Download never wants it: that window becomes its Progress window
/// (GUI-018). With no spare ready, a window is made the ordinary way.
#[derive(Debug, Default)]
pub struct Pool {
    seq: u64,
    /// The spare's label, and whether its page has said it is ready.
    spare: Option<(String, bool)>,
    /// Downloads shown by former spares, with their labels.
    adopted: BTreeMap<u64, String>,
    /// The last time something that may want a spare happened.
    wanted: Option<Instant>,
    /// Downloads that reported a transfer with no window of their own since
    /// a spare was last decided on.
    wanting: std::collections::BTreeSet<u64>,
}

impl Pool {
    /// A label for a new spare, unless there is one already.
    pub fn next_spare(&mut self) -> Option<String> {
        if self.spare.is_some() {
            return None;
        }
        self.seq += 1;
        let label = format!("{SPARE_PREFIX}{}", self.seq);
        self.spare = Some((label.clone(), false));
        Some(label)
    }

    /// The spare's page is up. False for a window that is not the spare.
    pub fn ready(&mut self, label: &str) -> bool {
        match &mut self.spare {
            Some((l, ready)) if l == label => {
                *ready = true;
                true
            }
            _ => false,
        }
    }

    /// Give the spare, if it is ready, to download `id`.
    pub fn adopt(&mut self, id: u64) -> Option<String> {
        match self.spare.take() {
            Some((label, true)) => {
                self.adopted.insert(id, label.clone());
                Some(label)
            }
            other => {
                self.spare = other;
                None
            }
        }
    }

    /// The label of the former spare showing `id`.
    pub fn label_of(&self, id: u64) -> Option<&str> {
        self.adopted.get(&id).map(String::as_str)
    }

    /// The download a former spare shows.
    pub fn download_of(&self, label: &str) -> Option<u64> {
        self.adopted.iter().find(|(_, l)| *l == label).map(|(id, _)| *id)
    }

    /// The spare's label, while it has no download.
    pub fn spare(&self) -> Option<&str> {
        self.spare.as_ref().map(|(l, _)| l.as_str())
    }

    /// A window went away.
    pub fn gone(&mut self, label: &str) {
        if self.spare.as_ref().is_some_and(|(l, _)| l == label) {
            self.spare = None;
        }
        self.adopted.retain(|_, l| l != label);
    }

    /// Something that may want a spare happened now.
    pub fn touch(&mut self, now: Instant) {
        self.wanted = Some(now);
    }

    /// Download `id` is transferring with no window of its own.
    pub fn want_for(&mut self, id: u64, now: Instant) {
        self.touch(now);
        self.wanting.insert(id);
    }

    /// The downloads that wanted a spare since the last decision. Taking them
    /// settles it: the next decision counts only the downloads that report
    /// again.
    pub fn take_wanting(&mut self) -> std::collections::BTreeSet<u64> {
        std::mem::take(&mut self.wanting)
    }

    /// Whether the spare has gone unwanted long enough to let it go.
    pub fn idle(&self, now: Instant) -> bool {
        self.spare.is_some() && self.wanted.is_none_or(|t| now.duration_since(t) >= SPARE_IDLE)
    }
}

/// The pool, as Tauri managed state.
#[derive(Default)]
pub struct ProgressPool(pub Mutex<Pool>);

/// The label of the window showing download `id`'s progress, open or not.
pub fn progress_label<R: Runtime>(app: &AppHandle<R>, id: u64) -> String {
    app.try_state::<ProgressPool>()
        .and_then(|p| p.0.lock().unwrap().label_of(id).map(str::to_string))
        .unwrap_or_else(|| format!("{PROGRESS_PREFIX}{id}"))
}

/// Download `id`'s Progress (or completion) window, if one is open.
pub fn progress_window<R: Runtime>(app: &AppHandle<R>, id: u64) -> Option<WebviewWindow<R>> {
    app.get_webview_window(&progress_label(app, id))
}

/// The download a Progress window shows; `None` for a spare or another window.
pub fn window_download<R: Runtime>(app: &AppHandle<R>, label: &str) -> Option<u64> {
    progress_download(label).or_else(|| app.try_state::<ProgressPool>()?.0.lock().unwrap().download_of(label))
}

/// A window was destroyed: forget it if it was one of the pool's (a spare, a
/// former spare, or an Add window that became a Progress window).
pub fn window_gone<R: Runtime>(app: &AppHandle<R>, label: &str) {
    if let Some(p) = app.try_state::<ProgressPool>() {
        p.0.lock().unwrap().gone(label);
    }
    became().lock().unwrap().remove(label);
    pushed_up().lock().unwrap().remove(label);
}

/// Download `id` reported a transfer: if it has no window of its own, one may
/// be asked for soon, so keep a spare, making one if there is none. A
/// download with its window (an Add window that became it, GUI-018) wants
/// none.
pub fn want_spare<R: Runtime>(app: &AppHandle<R>, id: u64) {
    if progress_window(app, id).is_some() {
        return;
    }
    let Some(pool) = app.try_state::<ProgressPool>() else { return };
    let missing = {
        let mut p = pool.0.lock().unwrap();
        p.want_for(id, Instant::now());
        p.spare().is_none()
    };
    if missing {
        spare_later(app, Duration::from_millis(600));
    }
}

/// Reserve the next spare's label now (so asking again meanwhile makes no
/// second one) and make it after `after`, if a download without a window
/// still wants it then: an Add window that started a download becomes its
/// window within that time.
fn spare_later<R: Runtime>(app: &AppHandle<R>, after: Duration) {
    if !spares_on() {
        return;
    }
    let Some(pool) = app.try_state::<ProgressPool>() else { return };
    let Some(label) = pool.0.lock().unwrap().next_spare() else { return };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(after).await;
        let Some(pool) = app.try_state::<ProgressPool>() else { return };
        let wanting = pool.0.lock().unwrap().take_wanting();
        // Outside the pool's lock: finding a download's window takes it.
        if wanting.into_iter().any(|id| progress_window(&app, id).is_none()) {
            make_spare(&app, label);
        } else {
            pool.0.lock().unwrap().gone(&label);
        }
    });
}

/// Reserve a spare and make it now, on this thread: what [`spare_later`]
/// does after its delay. The label, once its window exists. For tests, which
/// follow a spare's whole life without waiting on a timer.
pub fn spare_now<R: Runtime>(app: &AppHandle<R>) -> Option<String> {
    if !spares_on() {
        return None;
    }
    // The one already reserved (after a spare is taken the next is reserved
    // at once and made later), or a new one.
    let pool = app.try_state::<ProgressPool>()?;
    let label = {
        let mut p = pool.0.lock().unwrap();
        match p.spare().map(str::to_string) {
            Some(l) => l,
            None => p.next_spare()?,
        }
    };
    make_spare(app, label.clone());
    app.get_webview_window(&label).map(|_| label)
}

/// Whether spares are made at all. A development build can turn them off
/// (`VOLTGET_DEV_NO_SPARE`) to measure the ordinary path.
fn spares_on() -> bool {
    !(cfg!(debug_assertions) && std::env::var_os("VOLTGET_DEV_NO_SPARE").is_some())
}

/// Make the spare reserved as `label`, hidden.
fn make_spare<R: Runtime>(app: &AppHandle<R>, label: String) {
    let Some(pool) = app.try_state::<ProgressPool>() else { return };
    if pool.0.lock().unwrap().spare() != Some(label.as_str()) {
        return;
    }
    // Made already (by `spare_now`): building it twice would fail, and the
    // failure path would drop a live spare from the pool.
    if app.get_webview_window(&label).is_some() {
        return;
    }
    if app.get_webview_window(MAIN).is_none() {
        pool.0.lock().unwrap().gone(&label);
        return;
    }
    let spec = WindowSpec { label: label.clone(), ..spec(WindowKind::Progress, Some(0)).expect("a progress spec") };
    let descriptor = serde_json::json!({ "kind": WindowKind::Progress, "download": null, "args": null, "spare": true });
    match build(app, &spec, "VoltGet", &descriptor, false, WindowKind::Progress) {
        Ok(window) => {
            crate::dev_zoom(&window);
            trace::stamp(&label, "spare");
        }
        Err(e) => {
            pool.0.lock().unwrap().gone(&label);
            tracing::debug!(error = %e.message, "could not make a spare progress window");
        }
    }
}

/// Let the spare go once nothing has wanted it for [`SPARE_IDLE`]. Checked
/// once a minute for the life of the app.
pub fn watch_spare<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let Some(pool) = app.try_state::<ProgressPool>() else { return };
            let idle = {
                let p = pool.0.lock().unwrap();
                p.idle(Instant::now()).then(|| p.spare().map(str::to_string)).flatten()
            };
            if let Some(label) = idle {
                pool.0.lock().unwrap().gone(&label);
                if let Some(w) = app.get_webview_window(&label) {
                    let _ = w.destroy();
                }
            }
        }
    });
}

/// The spare's page is running and can take a download (called by it).
///
/// Returns the download when the window was already given one: a former
/// spare's page that started again (a reload) still has the spare's
/// descriptor, which names no download, and would otherwise show an empty
/// frame for the rest of its life.
#[tauri::command]
pub fn progress_spare_ready<R: Runtime>(window: WebviewWindow<R>) -> Option<u64> {
    let pool = window.try_state::<ProgressPool>()?;
    let mut p = pool.0.lock().unwrap();
    if p.ready(window.label()) {
        trace::stamp(window.label(), "ready");
        return None;
    }
    p.download_of(window.label())
}

/// Give the spare to download `id` and show it. `None` when there is no
/// spare ready, or it has gone.
fn adopt_spare<R: Runtime>(app: &AppHandle<R>, id: u64, title: &str) -> Option<()> {
    if !spares_on() {
        return None;
    }
    let pool = app.try_state::<ProgressPool>()?;
    let label = pool.0.lock().unwrap().adopt(id)?;
    let Some(window) = app.get_webview_window(&label) else {
        pool.0.lock().unwrap().gone(&label);
        return None;
    };
    trace::stamp(&label, "open");
    // The download first, so the page is re-rendering it as the window
    // appears; what it shows until then is the same layout, empty.
    let _ = window.emit_to(window.label(), EV_PROGRESS_TARGET, serde_json::json!({ "download": id }));
    let _ = window.set_title(title);
    place(app, &window, WindowKind::Progress, Some(id));
    let _ = window.show();
    bring_forward(&window);
    trace::stamp(&label, "adopted");
    pool.0.lock().unwrap().touch(Instant::now());
    spare_later(app, SPARE_AGAIN);
    Some(())
}

/// Size and identity of one kind of window, in logical pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowSpec {
    pub label: String,
    pub width: f64,
    pub height: f64,
    pub min_width: f64,
    pub min_height: f64,
    pub resizable: bool,
}

/// VoltGet's own title bar over a tool window's page (`TitleBar`, the main
/// window's: tokens.css `--titlebar-h`). A tool window has no system caption
/// (Owner Override 04: one chrome for every VoltGet window), so its window is
/// this much taller than its page's own sizes below, and its page keeps the
/// room it had under the system caption.
pub const TITLE_BAR_H: f64 = 34.0;

/// The label decides singleton behaviour: one label, one window. Properties
/// windows are one per download.
pub fn spec(kind: WindowKind, download: Option<u64>) -> Result<WindowSpec, String> {
    let mut spec = page_spec(kind, download)?;
    // The Progress window's header is its title bar, inside its own sizes.
    if kind != WindowKind::Progress {
        spec.height += TITLE_BAR_H;
        spec.min_height += TITLE_BAR_H;
    }
    Ok(spec)
}

/// Each window's page: its size and floor, below any title bar.
fn page_spec(kind: WindowKind, download: Option<u64>) -> Result<WindowSpec, String> {
    let s = |label: &str, w: f64, h: f64, mw: f64, mh: f64, resizable: bool| WindowSpec {
        label: label.to_string(),
        width: w,
        height: h,
        min_width: mw,
        min_height: mh,
        resizable,
    };
    Ok(match kind {
        // Simple task → small; management → medium; list-heavy → larger.
        // Each window grows to fit its content when a language or the
        // display scale needs more room (`fit_window`), so these are the
        // English, 100% sizes, not limits.
        // The compact form's own height (W2, owner finding on C1): the URL
        // field, the link's line and Show Details, 198 logical px under the
        // title bar at every display scale. The page keeps the link's line
        // at its height before anything is known, so the window opens at
        // this size and nothing moves while the link is checked; Show
        // Details and the link's facts grow it (`fit_window`), and it comes
        // back to this floor. Made 372 before, it opened with 170 px of
        // nothing between the form and its buttons.
        WindowKind::Add => s("add", 544.0, 198.0, 480.0, 198.0, true),
        WindowKind::Batch => s("batch", 680.0, 484.0, 560.0, 400.0, true),
        WindowKind::Options => s(OPTIONS, 736.0, 520.0, 660.0, 440.0, true),
        WindowKind::Scheduler => s("scheduler", 620.0, 424.0, 560.0, 360.0, true),
        WindowKind::Queues => s("queues", 700.0, 464.0, 600.0, 380.0, true),
        WindowKind::Browser => s("browser", 660.0, 504.0, 560.0, 420.0, true),
        WindowKind::Network => s("network", 796.0, 540.0, 640.0, 420.0, true),
        WindowKind::Watch => s("watch", 756.0, 504.0, 620.0, 400.0, true),
        WindowKind::Insights => s("insights", 834.0, 580.0, 680.0, 460.0, true),
        WindowKind::Rss => s("rss", 796.0, 540.0, 640.0, 420.0, true),
        WindowKind::Creator => s("creator", 600.0, 600.0, 520.0, 480.0, true),
        // A file manager: a toolbar, a list wide enough for its columns, and
        // the transfers below it.
        WindowKind::CloudExplorer => s("cloud-explorer", 980.0, 620.0, 720.0, 460.0, true),
        // Articles beside their list: room to read a paragraph.
        WindowKind::Help => s("help", 834.0, 580.0, 640.0, 440.0, true),
        // A file list with room to read the longest name in it.
        WindowKind::Torrent => s(TORRENT, 680.0, 524.0, 560.0, 420.0, true),
        WindowKind::About => s("about", 420.0, 360.0, 420.0, 360.0, false),
        WindowKind::Properties => {
            let id = download.ok_or("a properties window needs a download")?;
            WindowSpec {
                label: format!("props-{id}"),
                ..s("", 640.0, 484.0, 540.0, 400.0, true)
            }
        }
        // A download window with a desktop download manager's footprint:
        // wider than tall (1.81 : 1), everything in view without scrolling,
        // compact enough to leave open beside another app; made taller it
        // gains breathing room, made larger still its page returns to the
        // roomier presentation. Its page lays itself out in whatever it is
        // given rather than growing the window, down to [`PROGRESS_MIN`] (a
        // little narrower and shorter); the completion view it turns into is
        // smaller still, and lowers that floor itself (`fit_window`).
        WindowKind::Progress => {
            let id = download.ok_or("a progress window needs a download")?;
            WindowSpec {
                label: format!("{PROGRESS_PREFIX}{id}"),
                ..s("", 724.0, 384.0, PROGRESS_MIN.0, PROGRESS_MIN.1, true)
            }
        }
    })
}

/// Whether a window of this kind can be maximized. Resizable windows can,
/// but Add Download: a form whose height follows its content (`fit_window`),
/// resized in width for a long link, with nothing to gain from the whole
/// screen — like a Windows dialog, it has no maximize button, and neither a
/// double-click on its title bar nor Win+Up maximizes it.
pub fn maximizable(kind: WindowKind) -> bool {
    kind != WindowKind::Add && page_spec(kind, Some(0)).is_ok_and(|s| s.resizable)
}

/// Whether the user is in VoltGet now: the window in front is one of this
/// process's (GUI-065). A window opening for something the user did not just
/// do here shows without taking the keyboard from what they are doing.
pub fn voltget_in_front() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
        // SAFETY: no pointers but the out parameter, a live local; a null
        // foreground window (none, or a secure desktop) is checked first.
        unsafe {
            let fg = GetForegroundWindow();
            if fg.is_null() {
                return false;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(fg, &mut pid);
            pid == GetCurrentProcessId()
        }
    }
    #[cfg(not(windows))]
    true
}

/// Whether a kind of window is owned by the main window. A tool window is: it
/// belongs to what the user is doing in the main window. A Progress window is
/// not. It lives as long as its download, often while the main window is in
/// the notification area, and an owned window always stays above its owner:
/// several of them would cover the main window and the questions it asks
/// (Cancel All's confirmation, say) with no way to bring those forward.
pub fn owned_by_main(kind: WindowKind) -> bool {
    kind != WindowKind::Progress
}

/// Whether the window with this label hides to the tray with the main window
/// and comes back with it. Tool windows do: they are owned by the main window
/// and belong to what the user was doing there (an owned window left showing
/// with its owner hidden floats with nothing under it). A Progress or
/// completion window does not: it has its own life, bound to its download
/// and its own buttons, so sending the main window to the tray leaves it
/// where it is, and restoring the main window never shows, raises or
/// recreates it.
/// A desktop notice is excluded too, and for the opposite reason to a
/// Progress window: it exists *because* the main window is not on screen,
/// so hiding it with the main window would hide the only thing left to see.
pub fn follows_main(label: &str) -> bool {
    label != MAIN && label != crate::notice::NOTICE && !is_progress(label)
}

/// Where the `index`-th Progress window goes: `step` physical pixels down and
/// along from `base` for each window already open, starting again after
/// eight, and always inside `area`. Physical pixels throughout.
pub fn cascaded(base: (i32, i32), index: usize, step: i32, size: (u32, u32), area: (i32, i32, u32, u32)) -> (i32, i32) {
    let n = (index % 8) as i32;
    let (ax, ay, aw, ah) = area;
    let (w, h) = (size.0 as i32, size.1 as i32);
    let x = (base.0 + n * step).min(ax + aw as i32 - w).max(ax);
    let y = (base.1 + n * step).min(ay + ah as i32 - h).max(ay);
    (x, y)
}

/// Centre a `size` rectangle on `owner`, then keep it inside `area` (the
/// owner's monitor). Physical pixels throughout.
pub fn centred(owner: (i32, i32, u32, u32), size: (u32, u32), area: (i32, i32, u32, u32)) -> (i32, i32) {
    let (ox, oy, ow, oh) = owner;
    let (w, h) = (size.0 as i32, size.1 as i32);
    let mut x = ox + (ow as i32 - w) / 2;
    let mut y = oy + (oh as i32 - h) / 2;
    let (ax, ay, aw, ah) = area;
    x = x.min(ax + aw as i32 - w).max(ax);
    y = y.min(ay + ah as i32 - h).max(ay);
    (x, y)
}

/// A window title from the frontend: localised by it, bounded and stripped
/// of control characters here.
pub fn clean_title(title: &str) -> String {
    let t: String = title.chars().filter(|c| !c.is_control()).take(120).collect();
    if t.trim().is_empty() {
        "VoltGet".to_string()
    } else {
        t
    }
}

#[derive(Debug, Deserialize)]
pub struct OpenWindow {
    pub kind: WindowKind,
    #[serde(default)]
    pub download: Option<u64>,
    /// Localised by the frontend, e.g. `Options — VoltGet`.
    pub title: String,
    /// Whatever the window needs to start with: a URL to add, an Options
    /// section. Delivered to an already-open window as an event.
    #[serde(default)]
    pub args: Option<serde_json::Value>,
}

/// Development only: with `VOLTGET_DEV_TRACE` set, a debug build stamps each
/// step of opening a window in Unix milliseconds — the request arriving, the
/// web view built, the window shown or brought forward — so the latency
/// harness can line them up with the page's own marks (`app/trace.ts`) on one
/// clock. A release build records nothing and answers nothing.
pub mod trace {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    pub fn on() -> bool {
        cfg!(debug_assertions) && std::env::var_os("VOLTGET_DEV_TRACE").is_some()
    }

    fn store() -> &'static Mutex<HashMap<String, serde_json::Map<String, serde_json::Value>>> {
        static S: OnceLock<Mutex<HashMap<String, serde_json::Map<String, serde_json::Value>>>> = OnceLock::new();
        S.get_or_init(Default::default)
    }

    pub fn now_ms() -> f64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
    }

    /// Record `what` for the window `label`, replacing an earlier stamp.
    pub fn stamp(label: &str, what: &str) {
        if on() {
            store().lock().unwrap().entry(label.to_string()).or_default().insert(what.to_string(), now_ms().into());
        }
    }

    /// Everything stamped for `label` since it was last taken.
    pub fn take(label: &str) -> Option<serde_json::Value> {
        on().then(|| store().lock().unwrap().remove(label).map(serde_json::Value::Object)).flatten()
    }
}

/// The shell's stamps for one window (see [`trace`]); `None` unless tracing.
#[tauri::command]
pub fn dev_window_trace(label: String) -> Option<serde_json::Value> {
    trace::take(&label)
}

/// Largest argument payload accepted, serialised. A batch import can carry a
/// list of URLs; anything bigger than this is not a window argument.
const MAX_ARGS: usize = 2 * 1024 * 1024;

/// Whether a download's own window (its Progress or completion window) is
/// open. That window already shows what happened to the download, so a
/// notification about it would say the same thing twice.
#[tauri::command]
pub fn download_window_open<R: Runtime>(app: AppHandle<R>, id: u64) -> bool {
    progress_window(&app, id).is_some()
}

#[tauri::command]
pub async fn open_window<R: Runtime>(app: AppHandle<R>, request: OpenWindow) -> Result<(), BridgeError> {
    open(&app, request.kind, request.download, &request.title, request.args, true)
}

/// Open a window, or bring the one already open forward. `focus` false shows
/// a new window without taking the keyboard from what the user is doing; an
/// existing one is then left where it is.
pub fn open<R: Runtime>(
    app: &AppHandle<R>,
    kind: WindowKind,
    download: Option<u64>,
    title: &str,
    args: Option<serde_json::Value>,
    focus: bool,
) -> Result<(), BridgeError> {
    let spec = spec(kind, download).map_err(|m| BridgeError { kind: "invalid_request", message: m })?;
    let args = args.unwrap_or(serde_json::Value::Null);
    let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "null".into());
    if args_json.len() > MAX_ARGS {
        return Err(BridgeError { kind: "invalid_request", message: "window arguments are too large".into() });
    }
    let title = clean_title(title);
    trace::stamp(&spec.label, "open");

    // A download's window may be a former spare, under the spare's label; Add
    // Download is under a new label once the last one became a Progress
    // window (GUI-018).
    let label = match (kind, download) {
        (WindowKind::Progress, Some(id)) => progress_label(app, id),
        (WindowKind::Add, _) => add_label(|l| app.get_webview_window(l).is_some()),
        _ => spec.label.clone(),
    };
    // A new window is made under its kind's label, Add Download under its own.
    let spec = if kind == WindowKind::Add { WindowSpec { label: label.clone(), ..spec } } else { spec };
    if let Some(existing) = app.get_webview_window(&label) {
        if !args.is_null() {
            let _ = existing.emit_to(existing.label(), EV_WINDOW_ARGS, &args);
        }
        if focus {
            let _ = existing.unminimize();
            let _ = existing.show();
            bring_forward(&existing);
            if follows_main(&label) {
                taskbar_button(&existing);
            }
        }
        trace::stamp(&label, "focused");
        return Ok(());
    }
    // Add Download wants no spare: the window becomes its download's Progress
    // window (GUI-018).
    // A spare can only be shown by activating it, so a window that must not
    // take the keyboard is made the ordinary way.
    if let (WindowKind::Progress, Some(id), true) = (kind, download, focus) {
        if adopt_spare(app, id, &title).is_some() {
            return Ok(());
        }
    }

    let descriptor = serde_json::json!({
        "kind": kind,
        "download": download,
        "args": args,
    });
    let window = build(app, &spec, &title, &descriptor, focus, kind)?;
    trace::stamp(&spec.label, "built");
    place(app, &window, kind, download);
    crate::dev_zoom(&window);
    let _ = window.show();
    if owned_by_main(kind) {
        taskbar_button(&window);
    }
    if focus {
        bring_forward(&window);
    }
    trace::stamp(&spec.label, "shown");
    Ok(())
}

/// What a window's page shows before its stylesheet has loaded: the
/// window's own background in the theme it opens in, so a new window never
/// flashes white in dark mode (or black in light).
fn background<R: Runtime>(app: &AppHandle<R>) -> tauri::window::Color {
    let dark = match crate::theme::current(app) {
        Some(tauri::Theme::Dark) => true,
        Some(_) => false,
        None => app.get_webview_window(MAIN).and_then(|m| m.theme().ok()).is_some_and(|t| t == tauri::Theme::Dark),
    };
    // tokens.css: --bg in each theme.
    if dark {
        tauri::window::Color(0x07, 0x0d, 0x10, 0xff)
    } else {
        tauri::window::Color(0xf5, 0xf8, 0xfe, 0xff)
    }
}

/// A window, hidden, with its descriptor, theme, icon and owner.
fn build<R: Runtime>(
    app: &AppHandle<R>,
    spec: &WindowSpec,
    title: &str,
    descriptor: &serde_json::Value,
    focus: bool,
    kind: WindowKind,
) -> Result<WebviewWindow<R>, BridgeError> {
    let init = format!("window.__VOLTGET_WINDOW__ = {};", descriptor);
    let z = crate::dev_zoom_factor();
    // Every VoltGet window draws its own title bar (Owner Override 04): a
    // tool window VoltGet's (`TitleBar`, the main window's), the Progress
    // window its header — the file, its source, its state — so none has a
    // system caption. Windows still gives each its shadow, its resize
    // borders and rounded corners ([`own_frame`]).
    let mut builder = WebviewWindowBuilder::new(app, &spec.label, WebviewUrl::App("index.html".into()))
        .title(title)
        .decorations(false)
        .shadow(true)
        .inner_size(spec.width * z, spec.height * z)
        .min_inner_size(spec.min_width * z, spec.min_height * z)
        .resizable(spec.resizable)
        .maximizable(maximizable(kind))
        .minimizable(true)
        .visible(false)
        .focused(focus)
        // Its title bar in VoltGet's theme from the first frame, while it is
        // still hidden: no white bar flashes before it turns dark.
        .theme(crate::theme::current(app))
        .background_color(background(app))
        .additional_browser_args(BROWSER_ARGS)
        .initialization_script(&init);
    if let Some(icon) = crate::brand::small_icon() {
        builder = builder.icon(icon).map_err(|e| BridgeError { kind: "window", message: e.to_string() })?;
    }
    if let (Some(main), true) = (app.get_webview_window(MAIN), owned_by_main(kind)) {
        builder = builder.parent(&main).map_err(|e| BridgeError { kind: "window", message: e.to_string() })?;
    }
    let window = builder.build().map_err(|e| BridgeError { kind: "window", message: e.to_string() })?;
    crate::brand::apply(&window);
    own_frame(&window);
    // Files dropped on the explorer come to the shell from Windows, never
    // as paths from the page (`explorer`).
    if kind == WindowKind::CloudExplorer {
        crate::explorer::watch_drops(&window);
    }

    // Snap Layouts on the maximize button of a window that has one (a tool
    // window that keeps its size, or Add Download, has none; the Progress
    // window's header is the approved one and shows its buttons as it always
    // has).
    // On the UI thread, as the main window's: the hit window is a child of
    // this one, and must belong to the thread that pumps its messages.
    if maximizable(kind) && kind != WindowKind::Progress {
        let w = window.clone();
        let _ = window.run_on_main_thread(move || crate::caption::install(&w));
    }
    Ok(window)
}

/// Give an owned window its own taskbar button (`WS_EX_APPWINDOW`), so that
/// minimised it is still one click away (GUI-064). After it is shown: the
/// windowing layer writes the extended style again when it shows a window,
/// so a bit set while it was still hidden did not survive (seen in the real
/// app). Each show of a tool window calls this again.
pub(crate) fn taskbar_button<R: Runtime>(window: &WebviewWindow<R>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_APPWINDOW};
        let Ok(hwnd) = window.hwnd() else { return };
        // SAFETY: a live window handle; the extended style is read and
        // written back with one more bit, as SetWindowLongPtrW documents.
        unsafe {
            let ex = GetWindowLongPtrW(hwnd.0 as _, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd.0 as _, GWL_EXSTYLE, ex | WS_EX_APPWINDOW as isize);
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}

/// Bring a window to the front the way Windows allows it, instead of
/// `set_focus` (W2-F7). When Windows refuses `SetForegroundWindow` (the user
/// is working in another program), tao's `set_focus` presses and releases
/// Alt through `SendInput` to take the foreground anyway: a synthetic
/// keystroke delivered to whatever program the user is in (a lone Alt opens
/// its menu bar), seen in the real app as an injected extended VK_LMENU down
/// and up as the main window appeared, 3 of 3 launches. Here the window comes
/// forward when Windows lets it, and otherwise its taskbar button flashes,
/// as Windows intends. Queued behind the `show` before it on the main thread,
/// so it never acts on a window that is not shown yet.
pub(crate) fn bring_forward<R: Runtime>(window: &WebviewWindow<R>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsIconic, IsWindowVisible, SetForegroundWindow};
        let w = window.clone();
        let _ = window.run_on_main_thread(move || {
            let Ok(hwnd) = w.hwnd() else { return };
            let h = hwnd.0 as _;
            // SAFETY: plain queries and one activation request on this
            // window's own live handle; nothing is sent to another program.
            let (shown, front) = unsafe { (IsWindowVisible(h) != 0 && IsIconic(h) == 0, GetForegroundWindow() == h) };
            if !shown || front {
                return;
            }
            // SAFETY: as above.
            if unsafe { SetForegroundWindow(h) } == 0 {
                let _ = w.request_user_attention(Some(tauri::UserAttentionType::Informational));
            }
        });
    }
    #[cfg(not(windows))]
    let _ = window.set_focus();
}

/// A window drawing its own title bar: Windows 11's rounded corners, and no
/// system edge line, because the page draws the window's edge itself (a
/// slate line with the Volt yellow at its corners) and two would show.
/// Earlier Windows ignores both attributes and keeps its square frame.
pub(crate) fn own_frame<R: Runtime>(window: &WebviewWindow<R>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
        /// `DWMWA_COLOR_NONE`: no border at all.
        const COLOR_NONE: u32 = 0xFFFF_FFFE;
        let Ok(hwnd) = window.hwnd() else { return };
        let round: i32 = DWMWCP_ROUND;
        // SAFETY: a live window handle, and each attribute given a value of
        // the size and type DWM documents for it (a DWM_WINDOW_CORNER_PREFERENCE
        // and a COLORREF, both four bytes).
        unsafe {
            DwmSetWindowAttribute(hwnd.0 as _, DWMWA_WINDOW_CORNER_PREFERENCE as u32, (&round as *const i32).cast(), 4);
            DwmSetWindowAttribute(hwnd.0 as _, DWMWA_BORDER_COLOR as u32, (&COLOR_NONE as *const u32).cast(), 4);
        }
    }
    #[cfg(not(windows))]
    let _ = window;
}

/// Where the Add Download window was when the user pressed Download Now: the
/// download's Progress window opens centred where Add's centre was, so one
/// window gives way to the next in the same place rather than another
/// appearing somewhere else (GUI-018), and stays centred on what Add was
/// centred on (GUI-063; W2 L-6x: kept by its top-left, the larger Progress
/// window was 96 x 86 px off main's centre at 100 %). Physical pixels; a hint
/// not used within [`HANDOVER_FOR`] is dropped.
type Handovers = Mutex<HashMap<u64, ((i32, i32), Instant)>>;

fn handovers() -> &'static Handovers {
    static H: std::sync::OnceLock<Handovers> = std::sync::OnceLock::new();
    H.get_or_init(Default::default)
}

/// How long a handover waits for its download's Progress window.
pub const HANDOVER_FOR: Duration = Duration::from_secs(30);

/// The Add Download window hands its place to download `id`'s Progress
/// window. Only the Add window may: its own position is what is kept.
#[tauri::command]
pub fn progress_handover<R: Runtime>(window: WebviewWindow<R>, id: u64) {
    if !is_add(window.label()) {
        return;
    }
    if let Some(c) = centre_of(&window) {
        let now = Instant::now();
        let mut h = handovers().lock().unwrap();
        h.retain(|_, (_, at)| now.duration_since(*at) < HANDOVER_FOR);
        h.insert(id, (c, now));
    }
}

/// Add Download windows that had to move up to stay whole on their monitor as
/// they grew downwards (Show Details near the bottom of the screen), with the
/// top each had before. W2 L-6x / unified at 150 %: Show Details moved Add up
/// 136 px, Hide Details kept it there, and the Progress window that took its
/// place was then centred 136 px above main's centre (GUI-063).
fn pushed_up() -> &'static Mutex<HashMap<String, i32>> {
    static P: std::sync::OnceLock<Mutex<HashMap<String, i32>>> = std::sync::OnceLock::new();
    P.get_or_init(Default::default)
}

/// Where a window that grows downwards goes as its height changes by `grown`:
/// down from its top, moved up only as far as staying whole needs; the top it
/// had before being moved up is remembered, and it goes back there as it
/// shrinks, as far as the monitor allows. Returns the top and what is still
/// remembered (nothing once it is back).
pub fn add_top(remembered: Option<i32>, top: i32, grown: i32, area_top: i32, area_bottom: i32, height: i32) -> (i32, Option<i32>) {
    if grown < 0 {
        if let Some(t) = remembered {
            let y = fitted_top(t, 0, true, area_top, area_bottom, height);
            return (y, (y != t).then_some(t));
        }
    }
    let y = fitted_top(top, grown, true, area_top, area_bottom, height);
    let remembered = if y < top { remembered.or(Some(top)) } else { remembered };
    (y, remembered)
}

/// Whether a fit keeps the window's top (Add Download grows downwards under the
/// link being typed) or changes about its centre. A Progress window - an Add
/// window that became one included - always changes about its centre: the
/// Add page's last fit, landing as it became the Progress window, kept its top
/// and moved it off main's centre (W2 L-6x at 150 % and 200 %: 136 and 108 px
/// high, GUI-063).
pub fn keeps_top(label: &str, asked: bool) -> bool {
    asked && !is_progress(label)
}

/// A window's centre, in physical pixels.
fn centre_of<R: Runtime>(window: &WebviewWindow<R>) -> Option<(i32, i32)> {
    let (p, s) = (window.outer_position().ok()?, window.outer_size().ok()?);
    Some((p.x + s.width as i32 / 2, p.y + s.height as i32 / 2))
}

/// The top-left of a window of `size` centred on `centre`.
pub fn around(centre: (i32, i32), size: (u32, u32)) -> (i32, i32) {
    (centre.0 - size.0 as i32 / 2, centre.1 - size.1 as i32 / 2)
}

/// Take the handover for `id`, if one is still fresh.
fn take_handover(id: u64) -> Option<(i32, i32)> {
    let mut h = handovers().lock().unwrap();
    h.remove(&id).filter(|(_, at)| at.elapsed() < HANDOVER_FOR).map(|(p, _)| p)
}

/// A window of `size` with its top-left at `at`, kept whole inside `area`.
pub fn anchored(at: (i32, i32), size: (u32, u32), area: (i32, i32, u32, u32)) -> (i32, i32) {
    let (ax, ay, aw, ah) = area;
    let x = at.0.min(ax + aw as i32 - size.0 as i32).max(ax);
    let y = at.1.min(ay + ah as i32 - size.1 as i32).max(ay);
    (x, y)
}

/// The rectangle a window opens over: the main window as the user last saw
/// it. Minimised, its position is Windows' parking spot off the screen, so the
/// restored rectangle it was saved with stands in (GUI-063).
pub fn owner_rect(minimized: bool, saved: Option<(i32, i32, u32, u32)>, now: Option<(i32, i32, u32, u32)>) -> Option<(i32, i32, u32, u32)> {
    if minimized {
        saved.or(now)
    } else {
        now.or(saved)
    }
}

/// The rectangle a minimised main window is restored to: its monitor's work
/// area when it was maximised (it comes back filling it), else `owner`. The
/// remembered normal size alone put a window opened meanwhile up to 4 px off
/// centre (L-6 at 175 % in gate g1, main maximised before it was minimised).
pub fn restored_rect(owner: (i32, i32, u32, u32), area: (i32, i32, u32, u32), minimized: bool, restores_maximized: bool) -> (i32, i32, u32, u32) {
    if minimized && restores_maximized {
        area
    } else {
        owner
    }
}

/// The monitor work area a rectangle is mostly on, of `areas`.
pub fn area_for(rect: (i32, i32, u32, u32), areas: &[(i32, i32, u32, u32)]) -> Option<(i32, i32, u32, u32)> {
    let overlap = |a: &(i32, i32, u32, u32)| {
        let w = (rect.0 + rect.2 as i32).min(a.0 + a.2 as i32) - rect.0.max(a.0);
        let h = (rect.1 + rect.3 as i32).min(a.1 + a.3 as i32) - rect.1.max(a.1);
        w.max(0) as i64 * h.max(0) as i64
    };
    areas.iter().copied().filter(|a| overlap(a) > 0).max_by_key(overlap)
}

/// The least a window may be made, within a work area of `area` logical
/// pixels: its own minimum, lowered to the room there is, so a small display
/// at a large scale never holds its buttons off the screen (GUI-062).
pub fn min_within(min: (f64, f64), area: (f64, f64)) -> Option<(f64, f64)> {
    (min.0 > area.0 || min.1 > area.1).then(|| (min.0.min(area.0).floor(), min.1.min(area.1).floor()))
}

/// Where a window opens: centred on the main window, on its monitor;
/// Progress windows cascade from there past the ones already showing.
fn place<R: Runtime>(app: &AppHandle<R>, window: &WebviewWindow<R>, kind: WindowKind, download: Option<u64>) {
    // Download Now from Add: the Progress window takes Add's place (GUI-018).
    let handover = match (kind, download) {
        (WindowKind::Progress, Some(id)) => take_handover(id),
        _ => None,
    };
    let Some(main) = app.get_webview_window(MAIN) else { return };
    let Ok(mut size) = window.outer_size() else { return };
    let minimized = main.is_minimized().unwrap_or(false);
    let saved = app.try_state::<crate::window_state::WindowState>().and_then(|s| s.saved().map(|b| crate::window_state::outer_rect(b, s.frame())));
    let now = match (main.outer_position(), main.outer_size()) {
        (Ok(p), Ok(s)) => Some((p.x, p.y, s.width, s.height)),
        _ => None,
    };
    let Some(owner) = owner_rect(minimized, saved, now) else { return };
    let monitors = main.available_monitors().unwrap_or_default();
    let areas: Vec<(i32, i32, u32, u32)> = monitors
        .iter()
        .map(|m| {
            let a = m.work_area();
            (a.position.x, a.position.y, a.size.width, a.size.height)
        })
        .collect();
    let area = area_for(owner, &areas).unwrap_or(owner);
    let restores_maximized = app.try_state::<crate::window_state::WindowState>().is_some_and(|s| s.restores_maximized());
    let owner = restored_rect(owner, area, minimized, restores_maximized);
    let scale = monitors
        .iter()
        .find(|m| {
            let a = m.work_area();
            (a.position.x, a.position.y, a.size.width, a.size.height) == area
        })
        .map(|m| m.scale_factor())
        .unwrap_or_else(|| window.scale_factor().unwrap_or(1.0));
    // Its floor, within the room this monitor has.
    if let Ok(s) = spec(kind, Some(0)) {
        let z = crate::dev_zoom_factor();
        if let Some((w, h)) = min_within((s.min_width * z, s.min_height * z), (area.2 as f64 / scale, area.3 as f64 / scale)) {
            let _ = window.set_min_size(Some(tauri::LogicalSize::new(w, h)));
        }
    }
    // Never larger than the screen it opens on: a small display at a large
    // scale (1366 × 768 at 150 %) gets the window at the room there is, and
    // its page lays itself out in that (down to its minimum).
    if size.width > area.2 || size.height > area.3 {
        let (w, h) = (size.width.min(area.2), size.height.min(area.3));
        let chrome = window.inner_size().map(|i| (size.width.saturating_sub(i.width), size.height.saturating_sub(i.height))).unwrap_or((0, 0));
        let _ = window.set_size(tauri::PhysicalSize::new(w.saturating_sub(chrome.0), h.saturating_sub(chrome.1)));
        size = window.outer_size().unwrap_or(size);
    }
    let target = |size: tauri::PhysicalSize<u32>| -> (i32, i32) {
        if let Some(centre) = handover {
            let at = around(centre, (size.width, size.height));
            let here = area_for((at.0, at.1, size.width, size.height), &areas).unwrap_or(area);
            return anchored(at, (size.width, size.height), here);
        }
        let (x, y) = centred(owner, (size.width, size.height), area);
        if kind != WindowKind::Progress {
            return (x, y);
        }
        // Past the others on screen; a hidden spare is not one of them.
        let showing = app
            .webview_windows()
            .iter()
            .filter(|(l, w)| is_progress(l) && l.as_str() != window.label() && w.is_visible().unwrap_or(false))
            .count();
        let step = (28.0 * scale).round() as i32;
        cascaded((x, y), showing, step, (size.width, size.height), area)
    };
    let (x, y) = target(size);
    let _ = window.set_position(PhysicalPosition::new(x, y));
    // Moved onto a monitor at another scale, Windows has resized it: centred
    // again at the size it has there, not the one measured before the move
    // (GUI-118).
    if let Ok(after) = window.outer_size() {
        if after != size {
            let (x, y) = target(after);
            let _ = window.set_position(PhysicalPosition::new(x, y));
        }
    }
}

/// The height a form window should take for `wanted` logical pixels of
/// content: at least its default height (`floor`), at most the monitor's room
/// (`most`). `None` when the current height is already right.
pub fn fitted_height(current: f64, wanted: f64, floor: f64, most: f64) -> Option<f64> {
    let target = wanted.max(floor).min(most.max(floor)).ceil();
    ((target - current).abs() > 1.0).then_some(target)
}

/// Where a window's top goes once its height has changed by `grown` (physical
/// pixels): about its centre, or — `keep_top`, a Progress window's More
/// Details — downwards from where its top is; either way the whole window
/// (`height` tall) stays inside the work area from `area_top` to `area_bottom`.
pub fn fitted_top(top: i32, grown: i32, keep_top: bool, area_top: i32, area_bottom: i32, height: i32) -> i32 {
    let y = if keep_top { top } else { top - grown / 2 };
    y.clamp(area_top, (area_bottom - height).max(area_top))
}

/// Size the calling form window to its content: `content` CSS pixels are
/// needed where `viewport` are shown now (page units, so page zoom does not
/// matter). It grows for a longer language, a larger display scale or an
/// expanded section, and shrinks back — never below its default height, never
/// beyond the monitor's work area, and it stays on that monitor. It changes
/// about its centre, or downwards from its top with `keep_top`; with `top`
/// (physical pixels), its top goes back to that row where the monitor allows.
/// Only the
/// calling window: a page cannot resize another window.
#[tauri::command]
pub fn fit_window<R: Runtime>(
    window: tauri::WebviewWindow<R>,
    content: f64,
    viewport: f64,
    compact: Option<bool>,
    keep_top: Option<bool>,
    top: Option<i32>,
) -> Result<(), BridgeError> {
    if !content.is_finite() || !viewport.is_finite() || viewport <= 0.0 || content <= 0.0 || window.is_maximized().unwrap_or(false) {
        return Ok(());
    }
    // What the window is now: an Add window that became a Progress window
    // fits as a Progress window (GUI-018).
    let floor = match window.label() {
        l if is_progress(l) => spec(WindowKind::Progress, Some(0)),
        l if is_add(l) => spec(WindowKind::Add, None),
        "about" => spec(WindowKind::About, None),
        // Only form windows fit their content; lists scroll.
        _ => return Ok(()),
    }
    .map(|s| s.height * crate::dev_zoom_factor())
    .unwrap_or(0.0);
    // A window showing a finished download is the completion window, and
    // takes the completion window's floor instead of the progress one's,
    // scaled as every other floor is under an emulated display scale (W2: at
    // VOLTGET_DEV_ZOOM 2 it kept 508 px and cut its buttons off; always 1 in a
    // release build).
    let z = crate::dev_zoom_factor();
    let compact = compact.unwrap_or(false) && is_progress(window.label());
    let floor = if compact { COMPLETION.1 * z } else { floor };
    let err = |e: tauri::Error| BridgeError { kind: "window", message: e.to_string() };
    if compact {
        // The completion view is smaller than a Progress window may be made:
        // lower the floor before shrinking to it.
        window.set_min_size(Some(tauri::LogicalSize::new((COMPLETION.0 - 60.0) * z, (COMPLETION.1 - 20.0) * z))).map_err(err)?;
    }
    let scale = window.scale_factor().map_err(err)?;
    let inner = window.inner_size().map_err(err)?.to_logical::<f64>(scale);
    let Some(monitor) = window.current_monitor().map_err(err)? else { return Ok(()) };
    let area = monitor.work_area();
    let outer = window.outer_size().map_err(err)?;
    // Window chrome (title bar, borders), in logical pixels.
    let chrome = (outer.height as f64 / scale - inner.height).max(0.0);
    let most = area.size.height as f64 / scale - chrome;
    // The completion view is also narrower, and the user may have widened
    // the window while it was downloading, so this only ever narrows it.
    let width = if compact { inner.width.min(COMPLETION.0 * z) } else { inner.width };
    let Some(target) = fitted_height(inner.height, inner.height * content / viewport, floor, most) else {
        if (width - inner.width).abs() > 1.0 {
            window.set_size(tauri::LogicalSize::new(width, inner.height)).map_err(err)?;
        }
        return Ok(());
    };
    window.set_size(tauri::LogicalSize::new(width, target)).map_err(err)?;
    // Change about the centre (or from the top), then keep the whole window on its monitor.
    if let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) {
        let grown = size.height as i32 - outer.height as i32;
        // `top`: where the window's top was before it grew (Less Details puts
        // it back there, if that still fits the monitor).
        let (from, grown) = match top { Some(t) => (t, 0), None => (pos.y, grown) };
        let (area_top, area_bottom) = (area.position.y, area.position.y + area.size.height as i32);
        let keep = keeps_top(window.label(), keep_top.unwrap_or(false));
        let y = if keep && top.is_none() {
            // Add Download: moved up to stay whole as it grew, it goes back to
            // where its top was as it shrinks again (Less Details).
            let mut tops = pushed_up().lock().unwrap();
            let (y, remembered) = add_top(tops.get(window.label()).copied(), pos.y, grown, area_top, area_bottom, size.height as i32);
            match remembered {
                Some(t) => tops.insert(window.label().to_string(), t),
                None => tops.remove(window.label()),
            };
            y
        } else {
            fitted_top(from, grown, keep || top.is_some(), area_top, area_bottom, size.height as i32)
        };
        let _ = window.set_position(PhysicalPosition::new(pos.x, y));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W2-F7: tao's `set_focus` presses Alt in the program the user is in
    /// when Windows refuses the foreground. Only a real desktop shows that,
    /// so the rule is checked where it is written: the shell brings windows
    /// forward through `bring_forward` (its one `set_focus` is the fallback
    /// off Windows) and never synthesises input itself.
    #[test]
    fn no_window_is_brought_forward_with_a_synthetic_keystroke() {
        let focus = [".set_", "focus()"].concat();
        let injects = [["Send", "Input("].concat(), ["keybd_", "event("].concat(), ["mouse_", "event("].concat()];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut seen = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let calls = text.matches(focus.as_str()).count();
            let allowed = usize::from(name == "windows.rs");
            assert_eq!(calls, allowed, "{name}: windows come forward through bring_forward, not set_focus");
            for call in &injects {
                assert!(!text.contains(call.as_str()), "{name} synthesises input ({call})");
            }
            seen += 1;
        }
        assert!(seen > 10, "the shell's sources were read ({seen} files)");
    }

    /// Every window's label is one the capabilities grant IPC and events to:
    /// a kind missing there opens, but its page cannot listen to anything
    /// (found in the real app with the Cloud File Explorer).
    #[test]
    fn every_window_kind_is_granted_its_capabilities() {
        for file in ["capabilities/default.json", "capabilities/progress.json"] {
            let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file)).unwrap();
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            let granted: Vec<String> = v["windows"].as_array().unwrap().iter().filter_map(|w| w.as_str().map(str::to_string)).collect();
            let covers = |label: &str| granted.iter().any(|g| g == label || g.strip_suffix('*').is_some_and(|p| label.starts_with(p)));
            for kind in WindowKind::ALL {
                let label = spec(kind, Some(7)).unwrap().label;
                assert!(covers(&label), "{file} does not grant the window {label:?} ({kind:?})");
            }
        }
    }

    #[test]
    fn a_window_opened_while_main_is_minimised_centres_on_its_restored_rectangle() {
        let saved = Some((200, 150, 1100, 660));
        // Minimised: Windows parks it at -32000; the saved rectangle stands in (GUI-063).
        assert_eq!(owner_rect(true, saved, Some((-32000, -32000, 160, 28))), saved);
        // Shown: where it is now.
        assert_eq!(owner_rect(false, saved, Some((10, 10, 900, 600))), Some((10, 10, 900, 600)));
        // Never saved yet: what there is.
        assert_eq!(owner_rect(true, None, Some((-32000, -32000, 160, 28))), Some((-32000, -32000, 160, 28)));
        let area = area_for((200, 150, 1100, 660), &[(0, 0, 1920, 1040), (1920, 0, 1280, 1000)]).unwrap();
        assert_eq!(area, (0, 0, 1920, 1040));
        let (x, y) = centred((200, 150, 1100, 660), (544, 402), area);
        assert_eq!((x, y), (478, 279));
        // Nowhere on any monitor (the parking spot): none.
        assert_eq!(area_for((-32000, -32000, 160, 28), &[(0, 0, 1920, 1040)]), None);
        // On the second monitor, mostly.
        assert_eq!(area_for((1800, 100, 900, 600), &[(0, 0, 1920, 1040), (1920, 0, 1280, 1000)]), Some((1920, 0, 1280, 1000)));
    }

    /// Gate g1, L-6 at 175 %: main maximised, then minimised; About was centred
    /// on the remembered normal size (7,0 1906 x 1025, centre y 512.5) while
    /// main comes back filling the work area (0,0 1920 x 1032, centre y 516):
    /// 4 px off. A main that restores maximised is centred on its work area.
    #[test]
    fn a_window_opened_while_a_maximised_main_is_minimised_centres_on_its_work_area() {
        let normal = (7, 0, 1906, 1025);
        let area = (0, 0, 1920, 1032);
        assert_eq!(restored_rect(normal, area, true, true), area);
        let (_, y) = centred(restored_rect(normal, area, true, true), (737, 696), area);
        assert_eq!(y, 168, "centred on the work area it comes back filling");
        // Not maximised, or not minimised: the rectangle as before.
        assert_eq!(restored_rect(normal, area, true, false), normal);
        assert_eq!(restored_rect(normal, area, false, true), normal);
        let s = crate::window_state::WindowState::load(&std::env::temp_dir().join(format!("voltget-l6-{}", std::process::id())));
        assert!(!s.restores_maximized());
        s.set_maximized(true);
        assert!(s.restores_maximized(), "kept while minimised: only a resize seen not minimised changes it");
    }

    #[test]
    fn add_moved_up_to_stay_whole_goes_back_to_its_top_when_it_shrinks() {
        // W2 at 150 %: Add at y 337, 350 tall, in a work area 0..1025. Show Details: 824 tall would end at 1161, so it
        // is moved up to 201, and 337 is remembered.
        assert_eq!(add_top(None, 337, 474, 0, 1025, 824), (201, Some(337)));
        // Hide Details: back to 350 tall, back at 337; nothing remembered any more.
        assert_eq!(add_top(Some(337), 201, -474, 0, 1025, 350), (337, None));
        // Shrunk only part of the way: as near 337 as staying whole allows, still remembered.
        assert_eq!(add_top(Some(337), 201, -100, 0, 1025, 724), (301, Some(337)));
        // Growing with room below: it stays where it is and nothing is remembered.
        assert_eq!(add_top(None, 100, 200, 0, 1025, 550), (100, None));
        // Shrinking without having been moved: its top stays.
        assert_eq!(add_top(None, 100, -200, 0, 1025, 350), (100, None));
    }

    #[test]
    fn a_progress_window_changes_about_its_centre_even_when_the_add_page_asked_to_keep_its_top() {
        // Add Download keeps its top when asked.
        assert!(keeps_top("add-41", true));
        assert!(!keeps_top("add-41", false));
        // A Progress window never does; nor does an Add window once it became one (GUI-018 / GUI-063).
        assert!(!keeps_top(&format!("{PROGRESS_PREFIX}7"), true));
        became().lock().unwrap().insert("add-42".into());
        assert!(!keeps_top("add-42", true));
        became().lock().unwrap().remove("add-42");
    }

    #[test]
    fn a_progress_window_handed_add_s_place_is_centred_where_add_was() {
        // W2 L-6x at 100 %: Add 546 x 234 at (687, 395), centred on main's restored rectangle; its Progress window
        // (738 x 406) keeps that centre (GUI-063), not Add's top-left.
        let area = (0, 0, 1920, 1040);
        let centre = (687 + 546 / 2, 395 + 234 / 2);
        let at = around(centre, (738, 406));
        assert_eq!(at, (591, 309));
        assert_eq!(anchored(at, (738, 406), area), (591, 309));
        assert_eq!((at.0 + 738 / 2, at.1 + 406 / 2), centre);
        // Near an edge: kept whole on the screen, as before.
        assert_eq!(anchored(around((1900, 1030), (738, 406)), (738, 406), area), (1182, 634));
    }

    #[test]
    fn a_progress_window_handed_add_s_place_opens_there_whole_on_screen() {
        let area = (0, 0, 1920, 1040);
        // Add's top-left, the Progress window's size: exactly there (GUI-018).
        assert_eq!(anchored((400, 300), (736, 438), area), (400, 300));
        // Near the right or bottom edge: moved in just enough to be whole.
        assert_eq!(anchored((1600, 900), (736, 438), area), (1184, 602));
        assert_eq!(anchored((-50, -20), (736, 438), area), (0, 0));
    }

    #[test]
    fn a_window_floor_is_lowered_to_the_room_a_small_high_dpi_screen_has() {
        // 1366 x 768 at 175 %: about 780 x 410 logical pixels of work area.
        let options = spec(WindowKind::Options, None).unwrap();
        let room = (1366.0 / 1.75, (768.0 - 48.0) / 1.75);
        let lowered = min_within((options.min_width, options.min_height), room).unwrap();
        assert!(lowered.0 <= room.0 && lowered.1 <= room.1, "{lowered:?} within {room:?}");
        // Room enough: the window's own floor stands (GUI-062).
        assert_eq!(min_within((options.min_width, options.min_height), (1920.0, 1040.0)), None);
    }

    #[test]
    fn a_form_window_fits_its_content_between_its_default_and_the_screen() {
        // Content needs more: grow to it.
        assert_eq!(fitted_height(380.0, 452.4, 380.0, 1000.0), Some(453.0));
        // Content shrank again: back down, but not below the default.
        assert_eq!(fitted_height(453.0, 300.0, 380.0, 1000.0), Some(380.0));
        // Already right.
        assert_eq!(fitted_height(380.0, 380.5, 380.0, 1000.0), None);
        // A small screen caps it; the page scrolls the rest.
        assert_eq!(fitted_height(380.0, 900.0, 380.0, 600.0), Some(600.0));
    }

    #[test]
    fn more_details_grows_down_from_the_top_and_stays_on_the_monitor() {
        // About the centre: 200 more, the top rises by 100.
        assert_eq!(fitted_top(300, 200, false, 0, 1040, 620), 200);
        // From the top: it stays where it is.
        assert_eq!(fitted_top(300, 200, true, 0, 1040, 620), 300);
        // Near the bottom: it rises only as far as the work area needs.
        assert_eq!(fitted_top(600, 200, true, 0, 1040, 620), 420);
        // Taller than the work area: its top at the area's top.
        assert_eq!(fitted_top(600, 900, true, 0, 1040, 1200), 0);
        // Shrinking back keeps the top too.
        assert_eq!(fitted_top(300, -200, true, 0, 1040, 420), 300);
    }

    #[test]
    fn add_download_resizes_but_does_not_maximize() {
        // Resizable (a long link), but a form that fits its content: no maximize.
        assert!(spec(WindowKind::Add, None).unwrap().resizable);
        assert!(!maximizable(WindowKind::Add));
        // About keeps its size; the others can fill the screen.
        assert!(!maximizable(WindowKind::About));
        for kind in [WindowKind::Options, WindowKind::Help, WindowKind::Network, WindowKind::Batch, WindowKind::Properties, WindowKind::Progress] {
            assert!(maximizable(kind), "{kind:?}");
        }
    }

    #[test]
    fn tool_windows_are_singletons_and_properties_are_per_download() {
        assert_eq!(spec(WindowKind::Options, None).unwrap().label, "options");
        // Closing it ends the sign-ins it started; no other window does (GUI-106).
        assert!(ends_cloud_sign_ins(&spec(WindowKind::Options, None).unwrap().label));
        for other in [MAIN, ADD, TORRENT, "props-3", "progress-1", "batch"] {
            assert!(!ends_cloud_sign_ins(other), "{other}");
        }
        // The download id does not make a second Options window.
        assert_eq!(spec(WindowKind::Options, Some(4)).unwrap().label, "options");
        assert_eq!(spec(WindowKind::Properties, Some(4)).unwrap().label, "props-4");
        assert_ne!(spec(WindowKind::Properties, Some(5)).unwrap().label, "props-4");
        assert!(spec(WindowKind::Properties, None).is_err());
        let singletons: Vec<WindowKind> = WindowKind::ALL.into_iter().filter(|k| k.is_singleton()).collect();
        let labels: std::collections::BTreeSet<String> = singletons.iter().map(|k| spec(*k, None).unwrap().label).collect();
        assert_eq!(labels.len(), singletons.len(), "every tool window has its own label");
        assert!(!labels.contains(MAIN));
    }

    #[test]
    fn a_spare_is_made_once_given_to_one_download_when_ready_and_forgotten_when_it_goes() {
        let mut p = Pool::default();
        let first = p.next_spare().expect("a label for the first spare");
        assert!(is_progress(&first) && progress_download(&first).is_none(), "a spare is a Progress window showing no download");
        assert_eq!(p.next_spare(), None, "one spare at a time");
        // Not ready: nothing to give, and it stays the spare.
        assert_eq!(p.adopt(7), None);
        assert_eq!(p.spare(), Some(first.as_str()));
        assert!(!p.ready("progress-s99"), "only the spare's own page can say it is ready");
        assert!(p.ready(&first));
        // Ready: download 7 gets it, under its own label.
        assert_eq!(p.adopt(7).as_deref(), Some(first.as_str()));
        assert_eq!(p.label_of(7), Some(first.as_str()));
        assert_eq!(p.download_of(&first), Some(7));
        assert_eq!(p.spare(), None);
        // Its page starting again is not a spare ready again: it keeps
        // download 7 (`progress_spare_ready` gives the page that back).
        assert!(!p.ready(&first));
        assert_eq!(p.download_of(&first), Some(7));
        assert_eq!(p.adopt(8), None, "a former spare is never given another download");
        // The next spare is a different window.
        let second = p.next_spare().unwrap();
        assert_ne!(second, first);
        // Closing the adopted window forgets it; the spare is untouched.
        p.gone(&first);
        assert_eq!(p.label_of(7), None);
        assert_eq!(p.spare(), Some(second.as_str()));
    }

    #[test]
    fn the_downloads_wanting_a_spare_are_counted_once_per_decision() {
        let mut p = Pool::default();
        let t0 = Instant::now();
        assert!(p.take_wanting().is_empty());
        p.want_for(7, t0);
        p.want_for(7, t0);
        p.want_for(9, t0);
        assert_eq!(p.take_wanting().into_iter().collect::<Vec<_>>(), vec![7, 9]);
        assert!(p.take_wanting().is_empty(), "taking them settles it");
        assert!(!p.idle(t0), "no spare yet, nothing to let go");
    }

    #[test]
    fn a_spare_nothing_wants_goes_after_the_idle_time() {
        let mut p = Pool::default();
        let t0 = Instant::now();
        assert!(!p.idle(t0), "no spare, nothing to let go");
        let _ = p.next_spare();
        p.touch(t0);
        assert!(!p.idle(t0 + SPARE_IDLE / 2));
        assert!(p.idle(t0 + SPARE_IDLE));
        // A transfer reporting again keeps it.
        p.touch(t0 + SPARE_IDLE);
        assert!(!p.idle(t0 + SPARE_IDLE + Duration::from_secs(1)));
    }

    /// WebView2 opens every window of a profile with one set of arguments: the
    /// main window's (from `tauri.conf.json`) must be the ones the tool
    /// windows and the notice are made with, or they fail to open.
    #[test]
    fn every_window_is_made_with_the_main_windows_browser_arguments() {
        let conf: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let main = &conf["app"]["windows"][0];
        assert_eq!(main["label"], MAIN);
        assert_eq!(main["additionalBrowserArgs"].as_str(), Some(BROWSER_ARGS));
        assert!(include_str!("notice.rs").contains(".additional_browser_args(crate::windows::BROWSER_ARGS)"));
        assert!(BROWSER_ARGS.contains("--process-per-site"));
    }

    #[test]
    fn progress_windows_are_one_per_download_and_compact() {
        let a = spec(WindowKind::Progress, Some(7)).unwrap();
        assert_eq!(a.label, "progress-7");
        assert_eq!(spec(WindowKind::Progress, Some(7)).unwrap().label, a.label, "asking again names the same window");
        assert_ne!(spec(WindowKind::Progress, Some(8)).unwrap().label, a.label);
        assert_ne!(a.label, spec(WindowKind::Properties, Some(7)).unwrap().label, "Progress and Properties are different windows");
        assert!(spec(WindowKind::Progress, None).is_err());
        // A compact desktop download window: 724 × 384 (the owner's compact
        // Progress window, from 736 × 404), clearly wider than tall
        // (1.75–1.89 : 1), small enough to leave open beside another app; its
        // minimum a little smaller. The owner's ~704 × 384 was the design
        // reference: measured, 704 wraps the button row onto two lines in six
        // more languages (cs, de, es, fr, pt-BR, ro; de and fr still at 720)
        // and 724 in none, with the same graph (-39 %) and V (+34 %), so 724
        // and a ratio of up to 1.89 (61-s3-final-closure/b12/s1/t1-*).
        assert_eq!((a.width, a.height), (724.0, 384.0));
        assert_eq!(PROGRESS_MIN, (708.0, 368.0));
        assert!(a.width >= PROGRESS_MIN.0 && a.height > PROGRESS_MIN.1);
        let ratio = a.width / a.height;
        assert!((1.75..=1.89).contains(&ratio), "proportion {ratio}");
        // It cannot be dragged smaller than its content fits, and that floor
        // still fits a 1366 × 768 display at 150 % (about 910 × 480 of work
        // area)...
        assert_eq!((a.min_width, a.min_height), PROGRESS_MIN);
        assert!(PROGRESS_MIN.0 <= 910.0 && PROGRESS_MIN.1 <= 480.0, "{PROGRESS_MIN:?}");
        // ...while the completion view it becomes is smaller still: it
        // lowers the floor to get there (`fit_window`), below COMPLETION.
        assert!(COMPLETION.0 < PROGRESS_MIN.0 && COMPLETION.1 < PROGRESS_MIN.1);
        // And the completion size is the owner's ultra-compact one: about
        // 500–520 wide and 275–300 tall.
        assert!((500.0..=520.0).contains(&COMPLETION.0), "{COMPLETION:?}");
        assert!((275.0..=300.0).contains(&COMPLETION.1), "{COMPLETION:?}");
        assert!(COMPLETION.0 < a.width && COMPLETION.1 < a.height, "the completion window is the smaller one");
        assert_eq!(progress_download("progress-7"), Some(7));
        assert_eq!(progress_download("progress-x"), None);
        assert_eq!(progress_download("props-7"), None);
        assert_eq!(progress_download(MAIN), None);
        // Independent of the main window, so they never cover its dialogs.
        assert!(!owned_by_main(WindowKind::Progress));
        assert!(owned_by_main(WindowKind::Properties) && owned_by_main(WindowKind::Add) && owned_by_main(WindowKind::Options));
    }

    #[test]
    fn only_owned_tool_windows_follow_the_main_window_to_the_tray() {
        for kind in WindowKind::ALL {
            let label = spec(kind, Some(42)).unwrap().label;
            // The same rule as ownership, so the two can never disagree.
            assert_eq!(follows_main(&label), owned_by_main(kind), "{label}");
        }
        assert!(!follows_main(MAIN));
        assert!(!follows_main("progress-7"));
    }

    /// A window the manager can open but the capability file does not list
    /// gets no IPC at all: its page cannot reach the Core. That is how a new
    /// kind of window fails, so every label is checked here.
    #[test]
    fn every_window_the_manager_opens_may_use_ipc() {
        let caps: serde_json::Value = serde_json::from_str(include_str!("../capabilities/default.json")).unwrap();
        let allowed: Vec<String> = caps["windows"].as_array().unwrap().iter().map(|w| w.as_str().unwrap().to_string()).collect();
        let covered = |label: &str| {
            allowed.iter().any(|p| match p.strip_suffix('*') {
                Some(prefix) => label.starts_with(prefix),
                None => p == label,
            })
        };
        for kind in WindowKind::ALL {
            let label = spec(kind, Some(42)).unwrap().label;
            assert!(covered(&label), "{label} is not in capabilities/default.json");
        }
        assert!(covered(MAIN));
        // A later Add Download, once the first became a Progress window (GUI-018).
        assert!(covered("add-2"), "add-<n> is not in capabilities/default.json");
        // The notice is built by `notice.rs`, not by the manager, and was
        // once missed here: its page could not listen for its own contents.
        assert!(covered(crate::notice::NOTICE), "the notice window is not in capabilities/default.json");
    }

    #[test]
    fn add_download_gets_a_new_label_once_its_window_became_a_progress_window() {
        let mut seq = 1;
        let none = |_: &str| false;
        // Still Add Download's: kept.
        assert_eq!(next_add_label("add", &mut seq, none, none), "add");
        // It became download 7's Progress window: the next free add-<n>.
        let became = |l: &str| l == "add";
        assert_eq!(next_add_label("add", &mut seq, became, none), "add-2");
        // add-3 is a window already, add-4 a former Add window: both skipped.
        let became = |l: &str| l == "add-2" || l == "add-4";
        assert_eq!(next_add_label("add-2", &mut seq, became, |l| l == "add-3"), "add-5");
        // What an Add window's label looks like, and what it does not.
        for l in ["add", "add-2", "add-15"] {
            assert!(is_add(l), "{l}");
        }
        for l in ["add-", "add-x", "adder", "progress-3", "progress-s1", MAIN] {
            assert!(!is_add(l), "{l}");
        }
    }

    #[test]
    fn progress_windows_cascade_and_stay_on_screen() {
        let screen = (0, 0, 1920, 1040);
        assert_eq!(cascaded((600, 300), 0, 28, (560, 340), screen), (600, 300));
        assert_eq!(cascaded((600, 300), 2, 28, (560, 340), screen), (656, 356));
        // Eight on, the cascade starts over rather than walking off screen.
        assert_eq!(cascaded((600, 300), 8, 28, (560, 340), screen), (600, 300));
        // Near the corner it is clamped inside the work area.
        assert_eq!(cascaded((1300, 650), 7, 28, (560, 340), screen), (1360, 700));
        // On a monitor to the left.
        assert_eq!(cascaded((-1500, 100), 1, 28, (560, 340), (-1920, 0, 1920, 1040)), (-1472, 128));
    }

    #[test]
    fn a_tool_window_opens_centred_on_its_owner_and_on_its_screen() {
        let screen = (0, 0, 1920, 1040);
        assert_eq!(centred((100, 100, 1200, 800), (600, 400), screen), (400, 300));
        // Owner hanging off the right edge: the tool window stays on screen.
        assert_eq!(centred((1700, 100, 1200, 800), (600, 400), screen), (1320, 300));
        // Owner on a second monitor to the left (negative coordinates).
        assert_eq!(centred((-1800, 50, 1200, 800), (600, 400), (-1920, 0, 1920, 1040)), (-1500, 250));
    }

    #[test]
    fn titles_are_bounded_and_never_empty() {
        assert_eq!(clean_title("Options — VoltGet"), "Options — VoltGet");
        assert_eq!(clean_title("  \n\t"), "VoltGet");
        assert_eq!(clean_title(&"x".repeat(500)).chars().count(), 120);
        assert_eq!(clean_title("a\u{7}b"), "ab");
    }

    #[test]
    fn add_is_made_at_the_compact_size_with_a_link_or_without() {
        // GUI-001: since Smart Quick Add, the page with one link lays out in
        // the compact form's height. Made taller for it (527 + the title
        // bar), Add shrank to 406 as the probe answered and Download Now
        // moved 105-155 px at 100-200 % (real-app L-1, 57-v1-w1-closure/
        // c7-gui001/run1). One size: the first fit has nothing to change.
        // W2: that one size is the compact form's own, 198 px under the
        // title bar, measured in the real app at 100, 150 and 200 % with
        // the link's line kept (60-v1-w2-complete/01-realapp/addm2-*).
        let add = spec(WindowKind::Add, None).unwrap();
        assert_eq!(add.height, 198.0 + TITLE_BAR_H);
        assert_eq!(add.min_height, 198.0 + TITLE_BAR_H);
    }
}
