// SPDX-License-Identifier: AGPL-3.0-only
//! Not asking twice about the same thing.
//!
//! Two different repeats have to be absorbed, and they are not the same
//! problem:
//!
//! * **Windows fires more than once.** A single Ctrl+C can produce several
//!   `WM_CLIPBOARDUPDATE` messages, because an application may put its text
//!   on the clipboard in several formats, one delayed-render at a time. One
//!   copy must be one prompt.
//! * **VoltGet copies too.** "Copy URL" and "Copy path" write the selected
//!   downloads' own URLs to the clipboard. Without suppression, copying a
//!   download's link offers to download it again, which is absurd and also
//!   the first thing anyone tries.
//!
//! What is remembered is a hash and a time, never the text. That is enough to
//! answer "have I just seen this" and useless for anything else, which is the
//! point: this file must not become a clipboard history by accident.
//!
//! Nothing is remembered for long. A link copied again an hour later is a new
//! intention and gets a new prompt; the spec is explicit that a URL is never
//! permanently blacklisted for having appeared once.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

/// How long a repeat counts as the same copy rather than a new one.
pub const WINDOW: Duration = Duration::from_secs(20);

/// How long VoltGet's own write stays suppressed. Shorter than [`WINDOW`]:
/// it only has to outlive the clipboard messages the write itself causes.
pub const SELF_WINDOW: Duration = Duration::from_secs(5);

/// The most entries kept. Small on purpose — this is a short memory, not a log.
const CAPACITY: usize = 32;

fn digest(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    hash: u64,
    at: Instant,
    /// Written by VoltGet itself, rather than merely seen before.
    ours: bool,
}

/// A short memory of what has just been on the clipboard.
#[derive(Debug, Default)]
pub struct Recent {
    entries: VecDeque<Entry>,
}

impl Recent {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this text is worth offering, and record that it was seen.
    ///
    /// `false` when the same text was offered a moment ago, or when VoltGet
    /// put it there itself.
    pub fn accept(&mut self, text: &str, now: Instant) -> bool {
        self.expire(now);
        let hash = digest(text);
        if let Some(e) = self.entries.iter().find(|e| e.hash == hash) {
            // A repeat inside the window is the same copy, whoever caused it.
            let _ = e;
            return false;
        }
        self.push(Entry { hash, at: now, ours: false });
        true
    }

    /// Record that VoltGet is about to put `text` on the clipboard, so the
    /// notification it causes is not mistaken for the user copying a link.
    pub fn ours(&mut self, text: &str, now: Instant) {
        self.expire(now);
        let hash = digest(text);
        self.entries.retain(|e| e.hash != hash);
        self.push(Entry { hash, at: now, ours: true });
    }

    fn push(&mut self, e: Entry) {
        if self.entries.len() >= CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(e);
    }

    fn expire(&mut self, now: Instant) {
        self.entries.retain(|e| {
            let window = if e.ours { SELF_WINDOW } else { WINDOW };
            now.duration_since(e.at) < window
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://example.com/file.zip";

    #[test]
    fn one_copy_is_one_prompt_however_many_times_windows_says_so() {
        let mut r = Recent::new();
        let t = Instant::now();
        assert!(r.accept(URL, t), "the first notification offers");
        assert!(!r.accept(URL, t), "and the duplicates that follow do not");
        assert!(!r.accept(URL, t + Duration::from_millis(50)));
        assert!(!r.accept(URL, t + WINDOW - Duration::from_millis(1)));
    }

    #[test]
    fn the_same_link_copied_again_later_is_a_new_intention() {
        let mut r = Recent::new();
        let t = Instant::now();
        assert!(r.accept(URL, t));
        // Not blacklisted: past the window it is offered again.
        assert!(r.accept(URL, t + WINDOW + Duration::from_secs(1)));
    }

    #[test]
    fn voltgets_own_copy_does_not_come_back_as_a_prompt() {
        let mut r = Recent::new();
        let t = Instant::now();
        // "Copy URL" on a download writes exactly this text.
        r.ours(URL, t);
        assert!(!r.accept(URL, t), "the notification our own write caused");
        assert!(!r.accept(URL, t + Duration::from_millis(200)));
        // And once that has passed, the user copying it themselves works.
        assert!(r.accept(URL, t + SELF_WINDOW + Duration::from_millis(1)));
    }

    #[test]
    fn different_text_is_never_confused_for_the_same_copy() {
        let mut r = Recent::new();
        let t = Instant::now();
        assert!(r.accept("https://a.example/1.zip", t));
        assert!(r.accept("https://b.example/2.zip", t));
        assert!(!r.accept("https://a.example/1.zip", t));
    }

    #[test]
    fn the_memory_is_short_and_bounded() {
        let mut r = Recent::new();
        let t = Instant::now();
        for i in 0..(CAPACITY * 3) {
            r.accept(&format!("https://example.com/{i}.zip"), t);
        }
        assert!(r.len() <= CAPACITY, "a clipboard monitor is not a clipboard history");

        // And everything falls out once it is old.
        let mut r = Recent::new();
        r.accept(URL, t);
        assert_eq!(r.len(), 1);
        r.accept("https://other.example/x.zip", t + WINDOW + Duration::from_secs(1));
        assert_eq!(r.len(), 1, "the stale entry went, it did not accumulate");
    }
}
