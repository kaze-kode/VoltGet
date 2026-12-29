// SPDX-License-Identifier: AGPL-3.0-only
//! Watching the Windows clipboard for download links, and nothing else.
//!
//! # What this is not
//!
//! It is not clipboard history. Nothing copied is stored, written to a log,
//! sent anywhere, or readable back out of this crate. A clipboard holds
//! passwords, API keys and recovery phrases all day; a download manager that
//! kept any of it would be a liability, so this keeps none of it. What
//! survives a clipboard change is a 64-bit hash, for long enough to not ask
//! the same question twice (see [`recent`]), and the links themselves if
//! there were any — those go straight to the prompt and are dropped when it
//! closes.
//!
//! # The shape
//!
//! ```text
//! Windows  ──WM_CLIPBOARDUPDATE──▶  windows::Listener   (a message-only window)
//!                                        │ text
//!                                        ▼
//!                                   Recent::accept      (seen it? did we write it?)
//!                                        │
//!                                        ▼
//!                                   candidate::scan     (pure: text in, links out)
//!                                        │ Candidate
//!                                        ▼
//!                                     on_candidate      (the shell: emit an event)
//! ```
//!
//! The boundary is deliberate and runs both ways. This crate does not know
//! what a download is — it has no idea VoltGet has an engine, a queue, a
//! torrent session or a debrid account, and it never creates anything. It
//! hands over links. Equally, nothing downstream knows what a clipboard is:
//! the shell turns a candidate into an ordinary "open the Add window with
//! this URL", which is the same path a user typing the URL takes.
//!
//! # Off means off
//!
//! [`Monitor::set_enabled`] with `false` unregisters the listener and joins
//! its thread. There is no paused-but-listening state and nothing left
//! running: a user who turns this off is not still being watched.

pub mod candidate;
pub mod recent;

#[cfg(windows)]
mod windows;

use std::sync::{Arc, Mutex};
use std::time::Instant;

pub use candidate::{Candidate, Kind, Link, Policy};

/// Called when copied text turns out to hold links. Never called for
/// anything else, and never called with the surrounding text.
pub type OnCandidate = Arc<dyn Fn(Candidate) + Send + Sync>;

struct Inner {
    policy: Policy,
    recent: recent::Recent,
}

/// The clipboard monitor: off until told otherwise, and genuinely off when
/// it is.
pub struct Monitor {
    inner: Arc<Mutex<Inner>>,
    on_candidate: OnCandidate,
    #[cfg(windows)]
    listener: Option<windows::Listener>,
}

impl Monitor {
    pub fn new(policy: Policy, on_candidate: OnCandidate) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner { policy, recent: recent::Recent::new() })),
            on_candidate,
            #[cfg(windows)]
            listener: None,
        }
    }

    /// Whether the listener is registered right now.
    pub fn enabled(&self) -> bool {
        #[cfg(windows)]
        {
            self.listener.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Replace the filtering rules. Takes effect on the next copy.
    pub fn set_policy(&self, policy: Policy) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.policy = policy;
        }
    }

    /// What the clipboard holds right now, scanned under the policy: for an
    /// explicit request only (Add Download opened by hand), never from the
    /// monitor's notifications. Nothing is remembered or suppressed.
    pub fn scan_now(&self) -> Option<Candidate> {
        #[cfg(windows)]
        {
            let text = windows::read_text_now()?;
            let inner = self.inner.lock().ok()?;
            candidate::scan(&text, &inner.policy)
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// Note that VoltGet itself is about to put `text` on the clipboard, so
    /// the notification that causes is not mistaken for the user copying a
    /// link. Only a hash of it is kept.
    pub fn note_own_copy(&self, text: &str) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.recent.ours(text, Instant::now());
        }
    }

    /// Turn monitoring on or off. Turning it off unregisters the listener and
    /// joins its thread before returning.
    ///
    /// On a platform without a clipboard listener this is a no-op that
    /// reports success: the setting exists, nothing watches, nothing breaks.
    pub fn set_enabled(&mut self, on: bool) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            match (on, self.listener.take()) {
                (true, Some(live)) => {
                    self.listener = Some(live);
                }
                (true, None) => {
                    let inner = self.inner.clone();
                    let out = self.on_candidate.clone();
                    self.listener = Some(windows::Listener::start(Arc::new(move |text: String| {
                        let found = {
                            let Ok(mut inner) = inner.lock() else { return };
                            if !inner.recent.accept(&text, Instant::now()) {
                                return;
                            }
                            candidate::scan(&text, &inner.policy)
                        };
                        // Deliberately outside the lock: the callback reaches
                        // into the shell, and holding a clipboard lock across
                        // that is how a copy comes to block a UI.
                        if let Some(c) = found {
                            tracing::debug!(links = c.links.len(), "clipboard candidate detected");
                            (out)(c);
                        }
                    }))?);
                }
                (false, Some(live)) => live.stop(),
                (false, None) => {}
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = on;
            Ok(())
        }
    }
}

impl std::fmt::Debug for Monitor {
    /// Hand-written, and it prints nothing about what has been copied.
    /// A `derive` here would be one refactor away from putting clipboard
    /// text in a log line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Monitor").field("enabled", &self.enabled()).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor() -> Monitor {
        Monitor::new(Policy::default(), Arc::new(|_| {}))
    }

    #[test]
    fn a_fresh_monitor_is_not_watching() {
        assert!(!monitor().enabled());
    }

    #[test]
    fn turning_it_off_is_idempotent_and_leaves_nothing_running() {
        let mut m = monitor();
        m.set_enabled(false).unwrap();
        assert!(!m.enabled());
        m.set_enabled(false).unwrap();
        assert!(!m.enabled());
    }

    #[test]
    fn debug_says_whether_it_is_on_and_nothing_about_the_clipboard() {
        let m = monitor();
        m.note_own_copy("https://secret.example/token?k=hunter2");
        let s = format!("{m:?}");
        assert!(s.contains("enabled"));
        assert!(!s.contains("hunter2"), "a Debug impl must not be a way to read the clipboard: {s}");
        assert!(!s.contains("secret.example"), "{s}");
    }

    #[test]
    fn a_policy_change_does_not_disturb_what_has_been_seen() {
        let m = monitor();
        m.note_own_copy("https://example.com/a.zip");
        m.set_policy(Policy { max_links: 4, ..Policy::default() });
        // Still suppressed: the policy is about filtering, not about memory.
        assert!(!m.inner.lock().unwrap().recent.accept("https://example.com/a.zip", Instant::now()));
    }
}
