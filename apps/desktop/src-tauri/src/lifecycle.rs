// SPDX-License-Identifier: AGPL-3.0-only
//! Download lifecycle windows: when a download's Progress window opens, and
//! when a completion window appears for a download whose Progress window was
//! closed.
//!
//! A Progress window is a view of one Core download, never a second copy of
//! it: it reads the same snapshot and events as the main window, and closing
//! it closes only the view. When the download completes, the open window turns
//! itself into the completion window; nothing here replaces it.
//!
//! The policy:
//!
//! * **A download the user starts by itself** (Download Now in Add Download,
//!   Start or Resume on one download, a browser hand-off) is *watched*. Its
//!   Progress window opens when the Core reports it transferring, not before:
//!   a download waiting for its queue gets no window until it runs.
//! * **Bulk starts are not watched**: Resume All, a multi-selection, a queue
//!   or the scheduler starting downloads, a batch. They run in the main
//!   window; the user can open any one's Progress window from there.
//! * **A completion window** opens for a download that finishes while its
//!   Progress window is closed, when "Show completion window" is on. The
//!   first of a burst takes focus; the others within [`QUIET_AFTER`] appear
//!   without taking the keyboard. No more than [`MAX_AUTO_COMPLETIONS`] of
//!   them are open at once: past that, the main window counts the rest in
//!   one notice ([`EV_COMPLETION_OVERFLOW`]) rather than open a window storm.
//! * **A download an Add Download window is taking** (Download Now, GUI-018:
//!   that window becomes its Progress window) gets no window of its own, even
//!   when it completes before the Add window has taken it, as a file the dialog
//!   already fetched whole does ([`Adoptions`], W2-F8). Its window waits until
//!   the Add window took it, went away, or [`HOLD`] passed.
//!
//! The settings are presentation preferences (`prefs`), both on by default.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

use voltget_app_api::{CoreEvent, DownloadId, DownloadState};

use crate::bridge::BridgeError;
use crate::windows::{self, WindowKind};

/// Sent to the main window with a download id: it finished, a completion
/// window would have opened, and too many already are. The main window
/// includes it in its completion notice instead.
pub const EV_COMPLETION_OVERFLOW: &str = "voltget://completion_overflow";

/// Completion windows opened automatically that may be open at once.
pub const MAX_AUTO_COMPLETIONS: usize = 4;

/// After one completion window opens, others opening within this time do not
/// take focus.
pub const QUIET_AFTER: Duration = Duration::from_secs(3);

/// The longest a download's own window waits for the Add window taking it.
pub const HOLD: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub show_progress: bool,
    pub show_completion: bool,
}

impl Settings {
    /// From the presentation preferences. Absent means on.
    pub fn from_prefs(prefs: &Map<String, Value>) -> Self {
        let on = |k: &str| prefs.get(k).and_then(Value::as_bool).unwrap_or(true);
        Self {
            show_progress: on("showProgressWindow"),
            show_completion: on("showCompletionWindow"),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self { show_progress: true, show_completion: true }
    }
}

/// What to do about a download's window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// Open its window (Progress, or completion once it has finished).
    Open { focus: bool },
    /// Tell the main window instead of opening another window.
    Overflow,
}

/// The decisions, with no windows in them, so they can be tested.
#[derive(Debug, Default)]
pub struct Policy {
    /// Watched downloads whose Progress window opens when they transfer.
    pending: HashSet<u64>,
    /// Completion windows this opened, while they are open.
    auto_opened: HashSet<u64>,
    last_auto: Option<Instant>,
}

impl Policy {
    /// The user started this one download. Returns whether it is now watched.
    pub fn watch(&mut self, id: u64, s: Settings) -> bool {
        s.show_progress && self.pending.insert(id)
    }

    /// Take the watch on a download that is transferring: true exactly once,
    /// so a state change and the command that watched it never both open it.
    pub fn claim(&mut self, id: u64) -> bool {
        self.pending.remove(&id)
    }

    /// The Core reported a state for a download.
    pub fn state_changed(&mut self, id: u64, state: DownloadState, s: Settings) -> Action {
        if state.is_active() {
            if self.claim(id) && s.show_progress {
                return Action::Open { focus: true };
            }
        } else if state != DownloadState::Queued {
            // Paused, failed or cancelled before it ever ran: the start the
            // user asked for is over. Queued means it is still waiting.
            self.pending.remove(&id);
        }
        Action::Nothing
    }

    pub fn removed(&mut self, id: u64) {
        self.pending.remove(&id);
        self.auto_opened.remove(&id);
    }

    /// A download completed. `window_open`: its Progress window is open, and
    /// becomes the completion window itself.
    pub fn completed(&mut self, id: u64, window_open: bool, now: Instant, s: Settings) -> Action {
        self.pending.remove(&id);
        if window_open || !s.show_completion {
            return Action::Nothing;
        }
        if self.auto_opened.len() >= MAX_AUTO_COMPLETIONS {
            return Action::Overflow;
        }
        let focus = self.last_auto.is_none_or(|t| now.duration_since(t) >= QUIET_AFTER);
        self.last_auto = Some(now);
        self.auto_opened.insert(id);
        Action::Open { focus }
    }

    /// Forget completion windows the user has closed.
    pub fn forget_closed(&mut self, still_open: impl Fn(u64) -> bool) {
        self.auto_opened.retain(|id| still_open(*id));
    }
}

/// The policy, as Tauri managed state.
#[derive(Default)]
pub struct AppLifecycle(pub Mutex<Policy>);

/// Downloads that Add Download windows are taking (GUI-018): Download Now
/// creates the download, then the Add window becomes its Progress window. A
/// download can complete in between (W2-F8: the dialog's probe had already
/// fetched the whole file, so it needs no request), and a completion window
/// of its own would then open beside the Add window, which closes: two
/// windows where there is one. Such a download's window waits here instead.
#[derive(Debug, Default)]
pub struct Adoptions {
    /// Add windows whose Download Now is being created, by label (no id yet).
    creating: HashMap<String, usize>,
    /// Downloads created from an Add window and not taken yet: its label, and when.
    pending: HashMap<u64, (String, Instant)>,
}

impl Adoptions {
    /// An Add window's Download Now is being created.
    pub fn begin(&mut self, label: &str) {
        *self.creating.entry(label.to_string()).or_default() += 1;
    }

    /// It was created as `id` (or failed: `None`).
    pub fn end(&mut self, label: &str, id: Option<u64>, now: Instant) {
        if let Some(n) = self.creating.get_mut(label) {
            *n -= 1;
            if *n == 0 {
                self.creating.remove(label);
            }
        }
        if let Some(id) = id {
            self.pending.insert(id, (label.to_string(), now));
        }
    }

    /// The Add window became download `id`'s window.
    pub fn taken(&mut self, id: u64) {
        self.pending.remove(&id);
    }

    /// A window went away: what it was taking is no longer waited for.
    pub fn window_gone(&mut self, label: &str) {
        self.creating.remove(label);
        self.pending.retain(|_, (l, _)| l != label);
    }

    /// Whether download `id`'s own window waits: an Add window is taking it
    /// (for at most [`HOLD`]), or an Add window is creating a download whose
    /// id is not known yet (it may be this one).
    pub fn holds(&mut self, id: u64, now: Instant) -> bool {
        self.pending.retain(|_, (_, at)| now.duration_since(*at) < HOLD);
        self.pending.contains_key(&id) || !self.creating.is_empty()
    }
}

/// The Add windows' downloads, as Tauri managed state.
#[derive(Default)]
pub struct AppAdoptions(pub Mutex<Adoptions>);

fn held<R: Runtime>(app: &AppHandle<R>, id: u64) -> bool {
    app.try_state::<AppAdoptions>().is_some_and(|a| a.0.lock().unwrap().holds(id, Instant::now()))
}

/// What [`Policy::completed`] decides for download `id`, once no Add window
/// is taking it any more (or [`HOLD`] passed): by then the Add window that
/// took it is its window, and nothing else opens.
fn completed_later<R: Runtime>(app: &AppHandle<R>, id: u64) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let until = Instant::now() + HOLD;
        while Instant::now() < until && !is_open(&app, id) && held(&app, id) {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let Some(state) = app.try_state::<AppLifecycle>() else { return };
        let s = settings(&app);
        let open = is_open(&app, id);
        let action = {
            let mut policy = state.0.lock().unwrap();
            policy.forget_closed(|i| is_open(&app, i));
            policy.completed(id, open, Instant::now(), s)
        };
        act(&app, id, action);
    });
}

fn settings<R: Runtime>(app: &AppHandle<R>) -> Settings {
    app.try_state::<crate::prefs::AppPrefs>()
        .map(|p| Settings::from_prefs(&p.0.get()))
        .unwrap_or_default()
}

fn label(id: u64) -> String {
    format!("{}{id}", windows::PROGRESS_PREFIX)
}

/// The windows that show one download and nothing else: its Progress window
/// (and the completion view that one turns into) and its Properties.
pub fn views_of(id: u64) -> [String; 2] {
    [label(id), format!("props-{id}")]
}

fn is_open<R: Runtime>(app: &AppHandle<R>, id: u64) -> bool {
    windows::progress_window(app, id).is_some()
}

fn act<R: Runtime>(app: &AppHandle<R>, id: u64, action: Action) {
    match action {
        Action::Nothing => {}
        // The window names itself once its page knows the download and the
        // language; until then it is just VoltGet.
        // It takes the keyboard only from someone already in VoltGet: a
        // download the browser handed over, or one that finished while the
        // user works in another app, shows without taking it (GUI-065).
        Action::Open { focus } => {
            let focus = focus && windows::voltget_in_front();
            if let Err(e) = windows::open(app, WindowKind::Progress, Some(id), "VoltGet", None, focus) {
                tracing::warn!(id, error = %e.message, "could not open a download's window");
            }
        }
        Action::Overflow => {
            let _ = app.emit_to(windows::MAIN, EV_COMPLETION_OVERFLOW, id);
        }
    }
}

/// Called from the event pump for every Core event.
pub fn on_core_event<R: Runtime>(app: &AppHandle<R>, event: &CoreEvent) {
    settle_handed(app, event);
    let Some(state) = app.try_state::<AppLifecycle>() else { return };
    let (id, action) = match event {
        CoreEvent::DownloadStateChanged { id, state: st, .. } => {
            if st.is_active() {
                windows::want_spare(app, id.0);
            }
            let s = settings(app);
            (id.0, state.0.lock().unwrap().state_changed(id.0, *st, s))
        }
        // Downloading is reported through progress, not as a state change.
        // Progress events are frequent and almost never about a watched
        // download, so the preferences are read only for one that is.
        CoreEvent::DownloadProgress(p) => {
            // A transfer someone may want to look at: keep a Progress window
            // ready for it, unless it has its own. Only while it transfers:
            // a finished download whose window was closed still reports (its
            // summary moving on), and made a spare nobody would ask for.
            if p.state.is_active() {
                windows::want_spare(app, p.id.0);
            }
            let mut policy = state.0.lock().unwrap();
            if !policy.pending.contains(&p.id.0) {
                return;
            }
            let s = settings(app);
            (p.id.0, policy.state_changed(p.id.0, p.state, s))
        }
        CoreEvent::DownloadCompleted { id, .. } => {
            if !is_open(app, id.0) && held(app, id.0) {
                completed_later(app, id.0);
                return;
            }
            let s = settings(app);
            let open = is_open(app, id.0);
            let mut policy = state.0.lock().unwrap();
            policy.forget_closed(|i| is_open(app, i));
            (id.0, policy.completed(id.0, open, Instant::now(), s))
        }
        CoreEvent::DownloadRemoved { id } => {
            state.0.lock().unwrap().removed(id.0);
            // A view of a download that no longer exists closes. Its page
            // does this itself; the shell does it too, so a window whose
            // page never loaded, or stopped answering, cannot outlive its
            // download. Long-run QA found such windows piling up.
            let [_, props] = views_of(id.0);
            for l in [windows::progress_label(app, id.0), props] {
                if let Some(w) = app.get_webview_window(&l) {
                    let _ = w.close();
                }
            }
            return;
        }
        _ => return,
    };
    act(app, id, action);
}

/// A download whose Add window became its Progress window (GUI-018) holds
/// that window's probes until it is past its start; then what it did not
/// take is let go (`crate::settle_handed_probes`).
fn settle_handed<R: Runtime>(app: &AppHandle<R>, event: &CoreEvent) {
    let Some(probes) = app.try_state::<crate::DialogProbes>() else { return };
    if !probes.any_handed() {
        return;
    }
    let id = match event {
        CoreEvent::DownloadStateChanged { id, state, .. } if crate::past_start(*state) => id.0,
        CoreEvent::DownloadProgress(p) if crate::past_start(p.state) => p.id.0,
        CoreEvent::DownloadCompleted { id, .. } | CoreEvent::DownloadFailed { id, .. } | CoreEvent::DownloadRemoved { id } => id.0,
        _ => return,
    };
    crate::settle_handed_probes(app, id);
}

/// Watch a download the user started by itself: its Progress window opens
/// once it transfers, if "Show progress window" is on. Safe to call for one
/// that is already transferring (it opens now) or already watched.
pub async fn watch<R: Runtime>(app: &AppHandle<R>, core: &voltget_app_api::VoltGetCore, id: u64) -> Result<(), BridgeError> {
    let Some(state) = app.try_state::<AppLifecycle>() else { return Ok(()) };
    // Watch first, then look: a transfer that starts in between is claimed
    // by exactly one of the event pump and this.
    if !state.0.lock().unwrap().watch(id, settings(app)) {
        return Ok(());
    }
    let Some(d) = core.get_download(DownloadId(id)).await else {
        state.0.lock().unwrap().removed(id);
        return Err(BridgeError { kind: "unknown_download", message: format!("no download with id {id}") });
    };
    if d.summary.state.is_active() && state.0.lock().unwrap().claim(id) {
        act(app, id, Action::Open { focus: true });
    } else {
        let action = state.0.lock().unwrap().state_changed(id, d.summary.state, settings(app));
        act(app, id, action);
    }
    Ok(())
}

#[tauri::command]
pub async fn lifecycle_watch<R: Runtime>(app: AppHandle<R>, core: State<'_, crate::AppCore>, id: u64) -> Result<(), BridgeError> {
    watch(&app, &core.0, id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ON: Settings = Settings { show_progress: true, show_completion: true };

    #[test]
    fn the_views_closed_on_removal_are_the_windows_opened_for_the_download() {
        let progress = windows::spec(WindowKind::Progress, Some(42)).unwrap().label;
        let props = windows::spec(WindowKind::Properties, Some(42)).unwrap().label;
        assert_eq!(views_of(42), [progress, props]);
    }

    #[test]
    fn both_windows_are_on_unless_turned_off() {
        assert_eq!(Settings::from_prefs(&Map::new()), ON);
        let off = json!({ "showProgressWindow": false, "showCompletionWindow": false });
        assert_eq!(Settings::from_prefs(off.as_object().unwrap()), Settings { show_progress: false, show_completion: false });
    }

    #[test]
    fn a_watched_download_opens_once_when_it_starts_transferring() {
        let mut p = Policy::default();
        assert!(p.watch(1, ON));
        // Waiting for its queue: no window yet.
        assert_eq!(p.state_changed(1, DownloadState::Queued, ON), Action::Nothing);
        assert_eq!(p.state_changed(1, DownloadState::Probing, ON), Action::Open { focus: true });
        // Every later progress event is not another open.
        assert_eq!(p.state_changed(1, DownloadState::Downloading, ON), Action::Nothing);
        // Another download's start opens nothing.
        assert_eq!(p.state_changed(2, DownloadState::Downloading, ON), Action::Nothing);
    }

    #[test]
    fn download_later_and_bulk_starts_open_nothing() {
        let mut p = Policy::default();
        // Never watched: a queue or Resume All starting it opens nothing.
        for s in [DownloadState::Probing, DownloadState::Downloading] {
            assert_eq!(p.state_changed(9, s, ON), Action::Nothing);
        }
    }

    #[test]
    fn the_progress_setting_off_watches_nothing() {
        let mut p = Policy::default();
        let off = Settings { show_progress: false, ..ON };
        assert!(!p.watch(1, off));
        assert_eq!(p.state_changed(1, DownloadState::Downloading, off), Action::Nothing);
        // Turned off after watching: still nothing.
        assert!(p.watch(2, ON));
        assert_eq!(p.state_changed(2, DownloadState::Downloading, off), Action::Nothing);
    }

    #[test]
    fn a_watch_ends_if_the_download_stops_before_it_runs() {
        let mut p = Policy::default();
        for end in [DownloadState::Paused, DownloadState::Cancelled, DownloadState::Failed] {
            assert!(p.watch(1, ON));
            assert_eq!(p.state_changed(1, end, ON), Action::Nothing);
            assert_eq!(p.state_changed(1, DownloadState::Downloading, ON), Action::Nothing, "{end:?}");
        }
        assert!(p.watch(1, ON));
        p.removed(1);
        assert!(!p.claim(1));
    }

    #[test]
    fn a_claim_is_granted_once() {
        let mut p = Policy::default();
        assert!(p.watch(1, ON));
        assert!(!p.watch(1, ON), "already watched");
        assert!(p.claim(1));
        assert!(!p.claim(1));
        assert_eq!(p.state_changed(1, DownloadState::Downloading, ON), Action::Nothing);
    }

    #[test]
    fn an_open_progress_window_becomes_the_completion_window_itself() {
        let mut p = Policy::default();
        assert_eq!(p.completed(1, true, Instant::now(), ON), Action::Nothing);
    }

    #[test]
    fn a_closed_progress_window_comes_back_as_a_completion_window_if_wanted() {
        let mut p = Policy::default();
        assert_eq!(p.completed(1, false, Instant::now(), ON), Action::Open { focus: true });
        let off = Settings { show_completion: false, ..ON };
        assert_eq!(p.completed(2, false, Instant::now(), off), Action::Nothing);
    }

    #[test]
    fn a_burst_of_completions_takes_focus_once_and_never_storms() {
        let mut p = Policy::default();
        let t = Instant::now();
        assert_eq!(p.completed(1, false, t, ON), Action::Open { focus: true });
        assert_eq!(p.completed(2, false, t + Duration::from_millis(200), ON), Action::Open { focus: false });
        assert_eq!(p.completed(3, false, t + Duration::from_millis(400), ON), Action::Open { focus: false });
        assert_eq!(p.completed(4, false, t + Duration::from_millis(600), ON), Action::Open { focus: false });
        // Four open: the rest are counted by the main window.
        assert_eq!(p.completed(5, false, t + Duration::from_millis(800), ON), Action::Overflow);
        assert_eq!(p.completed(6, false, t + Duration::from_millis(900), ON), Action::Overflow);
        // The user closes two: room again, and after a quiet spell the next
        // one may take focus.
        p.forget_closed(|id| id > 2);
        assert_eq!(p.completed(7, false, t + Duration::from_secs(10), ON), Action::Open { focus: true });
        assert_eq!(p.completed(8, false, t + Duration::from_secs(10), ON), Action::Open { focus: false });
        assert_eq!(p.completed(9, false, t + Duration::from_secs(10), ON), Action::Overflow);
    }

    // W2-F8: a download an Add window is taking gets no window of its own
    // until the Add window took it (GUI-018), even when it completes first.
    #[test]
    fn a_download_an_add_window_creates_waits_until_that_window_takes_it() {
        let mut a = Adoptions::default();
        let t = Instant::now();
        a.begin("add-3");
        // Being created, id not known yet: any download that completes now waits.
        assert!(a.holds(7, t));
        a.end("add-3", Some(7), t);
        assert!(a.holds(7, t));
        // Another download, nothing being created: not held.
        assert!(!a.holds(8, t));
        // Taken by the Add window: no longer held (its window is the Add window).
        a.taken(7);
        assert!(!a.holds(7, t));
    }

    #[test]
    fn the_wait_ends_when_the_add_window_goes_or_after_the_hold() {
        let mut a = Adoptions::default();
        let t = Instant::now();
        a.begin("add-2");
        a.end("add-2", Some(4), t);
        a.window_gone("add-2");
        assert!(!a.holds(4, t));
        a.begin("add-5");
        a.end("add-5", Some(5), t);
        assert!(a.holds(5, t + HOLD - Duration::from_millis(1)));
        assert!(!a.holds(5, t + HOLD));
        // A create that failed leaves nothing waiting.
        a.begin("add-6");
        a.end("add-6", None, t);
        assert!(!a.holds(9, t));
        // An Add window that went away mid-create holds nothing either.
        a.begin("add-7");
        a.window_gone("add-7");
        assert!(!a.holds(10, t));
    }

    #[test]
    fn a_completion_once_the_add_window_took_it_opens_nothing_else() {
        // What the deferred decision sees once the Add window is the download's window.
        let mut p = Policy::default();
        assert_eq!(p.completed(7, true, Instant::now(), ON), Action::Nothing);
        // And, had no Add window taken it, the usual completion window.
        assert_eq!(p.completed(8, false, Instant::now(), ON), Action::Open { focus: true });
    }
}
