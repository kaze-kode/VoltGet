// SPDX-License-Identifier: AGPL-3.0-only
//! When a download's Progress window opens by itself: one rule for every way a
//! download can start (owner requirement, 2026-12-28).
//!
//! A new download that starts gets its window once: restored, in front of the
//! other programs and staying there until the person minimises or closes it,
//! and never taking the keyboard (`crate::windows::keep_on_top`). It follows
//! the Core's own events, so the browser, the video button, a batch, a
//! torrent, `voltget-cli`, an agent and a queue all come through here. What
//! was minimised or closed is not opened again: not by progress, a pause and
//! resume, or a retry.
//!
//! Many at once: the first [`TOGETHER`] of downloads made together get a
//! window, the others run in the list, and no more than [`AT_ONCE`] are up at
//! a time. Options › Downloads turns all of it off (`showProgressWindow`).
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use voltget_app_api::{CoreEvent, DownloadState};

use crate::app::{self, UiEvent};

/// Windows for downloads made together (as many as completion windows).
const TOGETHER: usize = 4;
/// Windows up at once, not counting minimised ones.
const AT_ONCE: usize = 8;
/// Downloads made within this of the one before belong together.
const BURST: Duration = Duration::from_secs(2);
/// A window that opens a download's own (Add, Add Torrent) goes first, in its place.
const SETTLE: Duration = Duration::from_millis(80);

#[derive(Default)]
struct Policy {
    /// New downloads that have not started: how many were made together before each.
    waiting: HashMap<u64, usize>,
    /// Decided, whether a window opened or not.
    done: HashSet<u64>,
    last: Option<(Instant, usize)>,
}

impl Policy {
    fn made(&mut self, id: u64, now: Instant) {
        if self.done.contains(&id) || self.waiting.contains_key(&id) {
            return;
        }
        let place = match self.last {
            Some((at, n)) if now.saturating_duration_since(at) <= BURST => n + 1,
            _ => 0,
        };
        self.last = Some((now, place));
        self.waiting.insert(id, place);
    }

    /// Whether `id`, which has started, gets a window now, `up` being up.
    fn decide(&mut self, id: u64, up: usize) -> bool {
        let place = self.waiting.remove(&id).unwrap_or(0);
        self.done.insert(id) && place < TOGETHER && up < AT_ONCE
    }
}

thread_local! {
    static POLICY: RefCell<Policy> = RefCell::default();
}

/// Its window was opened by the person's own hand (Add's becomes it).
pub fn opened(id: u64) {
    POLICY.with(|p| {
        let mut p = p.borrow_mut();
        p.waiting.remove(&id);
        p.done.insert(id);
    });
}

/// Download `id` started, or was sent by the browser (it may wait in the
/// queue, and its window says so).
pub fn started(id: u64) {
    if POLICY.with(|p| p.borrow().done.contains(&id)) {
        return;
    }
    slint::Timer::single_shot(SETTLE, move || {
        if !app::pref_bool("showProgressWindow", true) {
            return opened(id);
        }
        let up = crate::progress::up();
        if POLICY.with(|p| p.borrow_mut().decide(id, up)) {
            crate::progress::open_by_itself(id);
        }
    });
}

pub fn on_events(batch: &[UiEvent]) {
    for ev in batch {
        let UiEvent::Core(e) = ev else { continue };
        let begun = match e {
            // one taken back into the list, with what it had, is not new
            CoreEvent::DownloadCreated(d) if d.downloaded_bytes == 0 || d.state.is_active() => {
                POLICY.with(|p| p.borrow_mut().made(d.id.0, Instant::now()));
                d.state.is_active().then_some(d.id.0)
            }
            CoreEvent::DownloadStateChanged { id, state, .. } => matches!(state, DownloadState::Probing | DownloadState::Downloading).then_some(id.0),
            CoreEvent::DownloadProgress(p) => (p.state == DownloadState::Downloading).then_some(p.id.0),
            CoreEvent::DownloadRemoved { id } => {
                POLICY.with(|p| p.borrow_mut().waiting.remove(&id.0));
                None
            }
            _ => None,
        };
        // only one made while VoltGet runs: what a start of VoltGet goes on with is not new
        if let Some(id) = begun.filter(|id| POLICY.with(|p| p.borrow().waiting.contains_key(id))) {
            started(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_download_gets_one_window_and_only_once() {
        let (mut p, t) = (Policy::default(), Instant::now());
        p.made(1, t);
        assert!(p.decide(1, 0));
        // progress, a resume, a retry, the browser's own word for the same one: closed or minimised stays so
        assert!(!p.decide(1, 0));
        p.made(1, t);
        assert!(p.waiting.is_empty());
        assert!(!p.decide(1, 0));
        // the browser's word before the Core's
        assert!(p.decide(2, 0));
    }

    #[test]
    fn many_together_get_a_few_windows() {
        let (mut p, t) = (Policy::default(), Instant::now());
        (0..100).for_each(|id| p.made(id, t + Duration::from_millis(id)));
        // started by the queue over time, each when the one before is done
        assert_eq!((0..100).filter(|id| p.decide(*id, 0)).count(), TOGETHER);
        // made on its own later: shown, unless the screen is full of them
        p.made(200, t + Duration::from_secs(10));
        p.made(201, t + Duration::from_secs(20));
        assert!(p.decide(200, 5));
        assert!(!p.decide(201, AT_ONCE));
    }

    /// Every way in goes through the events or `started`; none opens a window itself.
    #[test]
    fn one_policy_for_every_way_in() {
        let code = |s: &str| s.replace("\r\n", "\n").split("#[cfg(test)]").next().unwrap().to_string();
        assert!(code(include_str!("windows.rs")).contains("crate::present::on_events(&batch);"));
        for s in [include_str!("bridge.rs"), include_str!("batch.rs"), include_str!("launch.rs"), include_str!("mainwin.rs")] {
            assert!(!code(s).contains("progress::open"));
        }
    }
}
