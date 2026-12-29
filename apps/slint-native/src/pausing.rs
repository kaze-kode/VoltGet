// SPDX-License-Identifier: AGPL-3.0-only
//! "Pausing": a Pause the user asked for that the Core has not finished yet
//! (RC2 issue 11 stop latency). A pause ends with the final durable sync of
//! what Windows has not yet written, so on a slow disk the download reads
//! Downloading for several seconds after the click (4-7 s on a 5,400 rpm
//! disk, `89-v1-rc2-fixes/issue11/STOP-LATENCY.md` Round 2). app-api keeps
//! its stop intent to itself, so the app keeps the ask here: marked at the
//! click (before the call, so a Paused that arrives first cannot leave a
//! stale mark), forgotten when the call fails and on the download's next
//! state change, whatever it is. A mark shows only while the Core still runs
//! the download ([`shows`]).

use std::cell::RefCell;
use std::collections::BTreeSet;

use voltget_app_api::{CoreEvent, DownloadId, DownloadState};

/// The downloads whose Pause was asked and not yet seen through.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Asked(BTreeSet<u64>);

impl Asked {
    /// The user pressed Pause for `id`.
    pub fn ask(&mut self, id: u64) {
        self.0.insert(id);
    }

    /// The pause call failed, the Core changed the download's state, or the
    /// download went: the mark goes.
    pub fn forget(&mut self, id: u64) {
        self.0.remove(&id);
    }

    pub fn contains(&self, id: u64) -> bool {
        self.0.contains(&id)
    }
}

/// Whether a download shows as Pausing: its Pause was asked, and the Core
/// still runs it. A paused, queued or finished one never does, whatever is
/// left of a mark.
pub fn shows(asked: bool, state: DownloadState) -> bool {
    asked && state.is_active()
}

thread_local! {
    static ASKED: RefCell<Asked> = RefCell::new(Asked::default());
}

/// UI thread: Pause was pressed for `id`.
pub fn ask(id: u64) {
    ASKED.with(|a| a.borrow_mut().ask(id));
}

/// UI thread: forget `id`'s mark.
pub fn forget(id: u64) {
    ASKED.with(|a| a.borrow_mut().forget(id));
}

/// UI thread: whether Pause was asked for `id` and not yet seen through.
pub fn is_asked(id: u64) -> bool {
    ASKED.with(|a| a.borrow().contains(id))
}

/// The download whose Pause mark a Core event ends: any state change of it
/// (Paused, as asked, or anything the Core decided instead: a cancel that
/// outranked it, Completed because its last byte was already in, Failed),
/// and its removal.
pub fn ended_by(ev: &CoreEvent) -> Option<u64> {
    match ev {
        CoreEvent::DownloadStateChanged { id, .. } | CoreEvent::DownloadRemoved { id } | CoreEvent::DownloadCompleted { id, .. } | CoreEvent::DownloadFailed { id, .. } => Some(id.0),
        _ => None,
    }
}

/// Pause `id`: shown as Pausing at once, before the Core is asked, and
/// back as it was if the Core refuses.
pub fn pause(id: u64) {
    ask(id);
    shown(&[id]);
    let core = crate::app::core();
    crate::app::spawn(async move { core.pause(DownloadId(id)).await }, move |r| {
        if let Err(e) = r {
            forget(id);
            shown(&[id]);
            crate::tools::command_failed(&e.into());
        }
    });
}

/// Round 97: whether Resume is the Core's start, not its resume. A download
/// waiting in its queue (Download Later, a queue not yet run) has never been
/// started, and the Core's `resume` takes only Paused and Failed: it refused
/// these, so their Resume did nothing but warn (the WebView2 build's
/// `resumeItem` starts them).
pub fn resume_starts(state: DownloadState) -> bool {
    state == DownloadState::Queued
}

/// Resume (or start, [`resume_starts`]) one download.
pub fn resume(id: u64, state: DownloadState) {
    let core = crate::app::core();
    if resume_starts(state) {
        crate::app::run("resume", async move { core.start_download(DownloadId(id)).await });
    } else {
        crate::app::run("resume", async move { core.resume(DownloadId(id)).await });
    }
}

/// Pause All: each download the Core runs now (`running`) shows Pausing at
/// once; one waiting in its queue becomes Paused straight away.
pub fn pause_all(running: Vec<u64>) {
    for id in &running {
        ask(*id);
    }
    shown(&running);
    let core = crate::app::core();
    crate::app::spawn(async move { core.pause_all().await }, move |r| {
        if let Err(e) = r {
            for id in &running {
                forget(*id);
            }
            shown(&running);
            crate::tools::command_failed(&e.into());
        }
    });
}

/// Exit confirmed with downloads running: the Core's shutdown pauses each
/// (`app::shut_down_then_exit`); they show Pausing until it has.
pub fn shutting_down(running: Vec<u64>) {
    for id in &running {
        ask(*id);
    }
    shown(&running);
}

/// Every window showing these downloads takes in their mark now.
fn shown(ids: &[u64]) {
    if let Some(m) = crate::windows::main() {
        m.pausing_changed(ids);
    }
    crate::progress::refresh_all();
    crate::props::refresh_all();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round 97 (G1): Resume on a queued download starts it; the list's and
    /// the Progress window's Resume both go through `resume`.
    #[test]
    fn resume_on_a_queued_download_starts_it() {
        use crate::model::Status;
        assert!(resume_starts(DownloadState::Queued));
        for s in [DownloadState::Paused, DownloadState::Failed] {
            assert!(!resume_starts(s), "{s:?}: the Core's resume takes it");
        }
        // every status Resume is offered for reaches a call the Core accepts
        for (state, st) in [(DownloadState::Queued, Status::Queued), (DownloadState::Paused, Status::Paused), (DownloadState::Failed, Status::Failed)] {
            assert!(st.can_resume());
            assert!(resume_starts(state) || matches!(state, DownloadState::Paused | DownloadState::Failed), "{state:?}");
        }
        let code = |s: &str| s.replace("\r\n", "\n")[..s.replace("\r\n", "\n").find("#[cfg(test)]").unwrap()].to_string();
        for (file, src) in [("mainwin.rs", code(include_str!("mainwin.rs"))), ("progress.rs", code(include_str!("progress.rs")))] {
            assert!(!src.contains(".resume(d.id)") && !src.contains(".resume(DownloadId(id))"), "{file}: a raw Core resume");
            assert!(src.contains("crate::pausing::resume("), "{file}");
        }
    }

    #[test]
    fn a_pause_asked_shows_until_the_core_stops_running_the_download() {
        for s in [DownloadState::Probing, DownloadState::Downloading, DownloadState::Verifying] {
            assert!(shows(true, s), "{s:?}: the Core still runs it");
            assert!(!shows(false, s), "{s:?}: not asked");
        }
        for s in [DownloadState::Paused, DownloadState::Queued, DownloadState::Completed, DownloadState::Failed, DownloadState::Cancelled] {
            assert!(!shows(true, s), "{s:?}: a mark left over never shows");
        }
    }

    #[test]
    fn a_mark_is_kept_per_download_and_forgotten_alone() {
        let mut a = Asked::default();
        a.ask(4);
        a.ask(9);
        a.ask(4);
        assert!(a.contains(4) && a.contains(9) && !a.contains(5));
        a.forget(4);
        assert!(!a.contains(4) && a.contains(9));
        a.forget(4);
        assert!(a.contains(9));
    }

    #[test]
    fn any_later_state_change_or_removal_ends_the_mark() {
        let id = DownloadId(7);
        for state in [DownloadState::Paused, DownloadState::Cancelled, DownloadState::Completed, DownloadState::Downloading, DownloadState::Verifying] {
            assert_eq!(ended_by(&CoreEvent::DownloadStateChanged { id, state, reason: None }), Some(7), "{state:?}");
        }
        assert_eq!(ended_by(&CoreEvent::DownloadRemoved { id }), Some(7));
        assert_eq!(ended_by(&CoreEvent::ConfigurationChanged), None);
    }

    #[test]
    fn a_pausing_download_offers_cancel_and_its_window_only() {
        use crate::commands::status_allows;
        use crate::model::Status;
        for cmd in ["pause", "resume", "retryNow", "setPriority", "setLimit", "queueOrder", "recheck", "open"] {
            assert!(!status_allows(Status::Pausing, cmd), "{cmd}");
        }
        assert!(status_allows(Status::Pausing, "cancel"));
        assert!(status_allows(Status::Pausing, "showProgress"));
    }

    #[test]
    fn every_pause_the_user_presses_goes_through_the_mark() {
        // The list's Pause (toolbar, menus, Space), Pause All (menu, toolbar,
        // tray) and the Progress window's Pause (round 94: its Stop is gone): marked at the press.
        let main = include_str!("mainwin.rs");
        let arm = &main[main.find("\"pause\" => {").expect("the pause arm")..];
        assert!(arm[..400].contains("crate::pausing::pause("), "the list's Pause");
        assert!(!arm[..400].contains("c.pause("), "no pause around the mark");
        assert!(main.contains("crate::pausing::pause_all("), "Pause All in the main window");
        assert!(include_str!("tray.rs").contains("crate::pausing::pause_all("), "the tray's Pause All");
        let pw = include_str!("progress.rs");
        assert_eq!(pw.matches("crate::pausing::pause(").count(), 1, "the Progress window's Pause");
        assert!(!pw.contains("core.pause("), "no pause around the mark");
    }
}
