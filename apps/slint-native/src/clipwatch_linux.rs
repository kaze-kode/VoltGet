// SPDX-License-Identifier: AGPL-3.0-only
//! Watching the clipboard on Linux (X11 and Wayland), for download links.
//!
//! Neither X11 nor Wayland tells a program that the clipboard changed
//! without a toolkit's event loop of its own, so this asks once a second,
//! through `arboard` (as the rest of the app reads and writes the
//! clipboard), and only while "Watch the clipboard" is on: turning it off
//! stops the thread before [`set_enabled`] returns. What it does with the
//! text is what the Windows listener does (`voltget-clipboard`): a short
//! memory of hashes ([`Recent`]) so one copy is one offer and VoltGet's own
//! copies are never offered, then the same scan under the same exclusions.
//! Nothing copied is kept, logged or sent anywhere; the text is dropped when
//! the scan returns.
//!
//! What was on the clipboard when watching started is not offered: on
//! Windows only a change is, and the same holds here.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use voltget_clipboard::recent::Recent;
use voltget_clipboard::{Candidate, Policy};

/// How often the clipboard is read while watching.
pub const PERIOD: Duration = Duration::from_secs(1);
/// Characters of the clipboard's text looked at (as the Windows reader).
const MAX_TEXT: usize = 8192;

/// Where links go: the UI thread's offer.
pub type OnCandidate = Arc<dyn Fn(Candidate) + Send + Sync>;

struct Shared {
    policy: Policy,
    recent: Recent,
}

struct Watch {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

static SHARED: Mutex<Option<Shared>> = Mutex::new(None);
static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

fn with_shared<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    let mut g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(|| Shared { policy: Policy::default(), recent: Recent::new() }))
}

fn digest(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Replace the exclusions. Takes effect on the next copy.
pub fn set_policy(policy: Policy) {
    with_shared(|s| s.policy = policy);
}

/// VoltGet itself is about to put `text` on the clipboard: the change that
/// causes is not the user copying a link. Only a hash is kept.
pub fn note_own_copy(text: &str) {
    with_shared(|s| s.recent.ours(text, Instant::now()));
}

/// Whether the watching thread is running.
pub fn enabled() -> bool {
    WATCH.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| !w.thread.is_finished())
}

/// What one changed clipboard text gives: links worth offering, or nothing
/// (seen a moment ago, VoltGet's own copy, or no link).
pub fn consider(text: &str, now: Instant) -> Option<Candidate> {
    with_shared(|s| {
        if !s.recent.accept(text, now) {
            return None;
        }
        voltget_clipboard::candidate::scan(text, &s.policy)
    })
}

/// The change detector the thread runs: `Some(text)` when the clipboard now
/// holds text it did not hold at the last read. The first read only sets the
/// baseline.
#[derive(Default)]
pub struct Changes {
    last: Option<Option<u64>>,
}

impl Changes {
    pub fn new() -> Self {
        Self { last: None }
    }

    pub fn next(&mut self, read: Option<String>) -> Option<String> {
        let now = read.as_deref().map(digest);
        let first = self.last.is_none();
        let changed = self.last != Some(now);
        self.last = Some(now);
        if first || !changed {
            return None;
        }
        read
    }
}

/// Start or stop watching. Stopping joins the thread.
pub fn set_enabled(on: bool, out: OnCandidate) {
    let mut w = WATCH.lock().unwrap_or_else(|e| e.into_inner());
    if on {
        if w.as_ref().is_some_and(|x| !x.thread.is_finished()) {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        match std::thread::Builder::new().name("voltget-clipwatch".into()).spawn(move || run(flag, out)) {
            Ok(thread) => *w = Some(Watch { stop, thread }),
            Err(e) => tracing::warn!(error = %e, "the clipboard watcher could not be started"),
        }
    } else if let Some(x) = w.take() {
        x.stop.store(true, Ordering::SeqCst);
        x.thread.thread().unpark();
        let _ = x.thread.join();
    }
}

fn run(stop: Arc<AtomicBool>, out: OnCandidate) {
    let mut board = match arboard::Clipboard::new() {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(error = %e, "the clipboard is not available; it is not watched");
            return;
        }
    };
    let mut changes = Changes::new();
    while !stop.load(Ordering::SeqCst) {
        let read = board.get_text().ok().map(|t| t.chars().take(MAX_TEXT).collect::<String>());
        if let Some(text) = changes.next(read) {
            let found = consider(&text, Instant::now());
            drop(text);
            if let Some(c) = found {
                tracing::debug!(links = c.links.len(), "clipboard candidate detected");
                (out)(c);
            }
        }
        // Woken early by `set_enabled(false)`.
        std::thread::park_timeout(PERIOD);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_change_after_the_first_read_is_looked_at() {
        let mut c = Changes::new();
        assert_eq!(c.next(Some("https://a.example/x.zip".into())), None, "what was there at the start");
        assert_eq!(c.next(Some("https://a.example/x.zip".into())), None, "unchanged");
        assert_eq!(c.next(Some("https://b.example/y.zip".into())).as_deref(), Some("https://b.example/y.zip"));
        assert_eq!(c.next(None), None, "no text");
        assert_eq!(c.next(Some("https://b.example/y.zip".into())).as_deref(), Some("https://b.example/y.zip"), "copied again after something else");
    }

    #[test]
    fn own_copies_and_repeats_are_not_offered_and_exclusions_hold() {
        set_policy(Policy { excluded_hosts: vec!["skip.example".into()], ..Policy::default() });
        let now = Instant::now();
        let link = "https://clipwatch-test.example/file.zip";
        assert!(consider(link, now).is_some());
        assert!(consider(link, now).is_none(), "the same copy twice is one offer");
        let mine = "https://clipwatch-own.example/file.zip";
        note_own_copy(mine);
        assert!(consider(mine, now).is_none(), "VoltGet's own copy");
        assert!(consider("https://skip.example/file.zip", now).is_none(), "an excluded host");
        assert!(consider("no link here at all", now).is_none());
        set_policy(Policy::default());
    }

    #[test]
    fn off_means_no_thread() {
        set_enabled(false, Arc::new(|_| {}));
        assert!(!enabled());
    }
}
