// SPDX-License-Identifier: AGPL-3.0-only
//! The clipboard monitor, joined to the app.
//!
//! This file is the whole of the seam. Above it, [`voltget_clipboard`] knows
//! about Win32 and about what a link looks like, and nothing about VoltGet.
//! Below it, the renderer knows about VoltGet and nothing about clipboards:
//! it receives a list of links and opens the ordinary Add window with one,
//! which is the same path a user typing a URL takes. Neither side has to
//! learn the other's vocabulary, and the Core never hears the word clipboard
//! at all.
//!
//! What crosses the boundary is only ever the links. The text they were found
//! in — the email, the chat message, the password manager's export — stays in
//! the listener thread and is dropped when the scan returns. It is not
//! emitted, not persisted, and not logged; the one diagnostic line this path
//! can produce says how many links were found and nothing about them.
//!
//! The listener's life is the setting's life, and nothing else's:
//! [`install`] starts it if the stored preference says so, [`apply`] follows
//! every change to that preference, and [`shutdown`] unregisters before the
//! process ends.

use std::sync::Mutex;

use serde_json::{Map, Value};
use voltget_clipboard::{Candidate, Kind, Monitor, Policy};


/// Emitted when copied text held links. Carries the links and nothing else.

/// The preference that decides whether anything is watching.
pub const KEY: &str = "clipboardMonitor";
/// Exclusions, one list each, as the user typed them: domains and hosts
/// (`=host` for one exact host), file extensions, and link patterns.
pub const EXCLUDE_HOSTS: &str = "clipboardExcludeHosts";
pub const EXCLUDE_EXTENSIONS: &str = "clipboardExcludeExtensions";
pub const EXCLUDE_PATTERNS: &str = "clipboardExcludePatterns";

/// The policy the stored preferences describe. Entries are trimmed, empty
/// ones dropped, and each list is capped, so a pasted essay cannot become
/// a thousand patterns checked against every copy.
fn policy_from(values: &Map<String, Value>) -> Policy {
    let list = |key: &str| -> Vec<String> {
        values
            .get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().trim_start_matches('.').to_string())
                    .filter(|s| !s.is_empty() && s.len() <= 128)
                    .take(64)
                    .collect()
            })
            .unwrap_or_default()
    };
    Policy {
        excluded_hosts: list(EXCLUDE_HOSTS),
        excluded_extensions: list(EXCLUDE_EXTENSIONS),
        excluded_patterns: list(EXCLUDE_PATTERNS),
        ..Policy::default()
    }
}

/// Watching is on unless the user says otherwise.
///
/// Defensible only because the prompt is a toast that neither takes focus nor
/// blocks anything: it appears, and ignoring it is a complete response. A
/// default of on with a window that jumped in front of you would not be.
pub const DEFAULT_ENABLED: bool = true;

static MONITOR: std::sync::OnceLock<Mutex<Monitor>> = std::sync::OnceLock::new();

/// Whether the stored preferences say to watch.
fn wanted(values: &Map<String, Value>) -> bool {
    values.get(KEY).and_then(Value::as_bool).unwrap_or(DEFAULT_ENABLED)
}

/// Where a candidate goes: the UI thread, where the main window offers it.
fn offer() -> std::sync::Arc<dyn Fn(Candidate) + Send + Sync> {
    std::sync::Arc::new(move |c: Candidate| {
        let _ = slint::invoke_from_event_loop(move || crate::notify::clipboard(c));
    })
}

/// Build the monitor and start it if the stored preference says so. A
/// candidate goes to the UI thread, where the main window offers it.
pub fn install() {
    let values = crate::app::shared().prefs.get();
    let monitor = Monitor::new(policy_from(&values), offer());
    let _ = MONITOR.set(Mutex::new(monitor));
    apply(&values);
}

/// Follow the stored preference: watching, or not.
pub fn apply(values: &Map<String, Value>) {
    let Some(m) = MONITOR.get() else { return };
    // Linux: no clipboard listener exists there; the clipboard is read once a
    // second while the setting is on (clipwatch_linux.rs), with the same
    // exclusions and the same link filter.
    #[cfg(target_os = "linux")]
    {
        let _ = m;
        crate::clipwatch::set_policy(policy_from(values));
        let want = wanted(values);
        if want != crate::clipwatch::enabled() {
            crate::clipwatch::set_enabled(want, offer());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let Ok(mut monitor) = m.lock() else { return };
        monitor.set_policy(policy_from(values));
        let want = wanted(values);
        if want == monitor.enabled() {
            return;
        }
        if let Err(e) = monitor.set_enabled(want) {
            tracing::warn!(error = %e, "the clipboard monitor could not be started");
        }
    }
}

pub fn shutdown() {
    #[cfg(target_os = "linux")]
    crate::clipwatch::set_enabled(false, offer());
    if let Some(m) = MONITOR.get() {
        if let Ok(mut monitor) = m.lock() {
            let _ = monitor.set_enabled(false);
        }
    }
}

/// VoltGet is about to put `text` on the clipboard itself: the watcher does
/// not offer it back. Linux only; Windows keeps its listener as it was.
pub fn note_own_copy(text: &str) {
    #[cfg(target_os = "linux")]
    crate::clipwatch::note_own_copy(text);
    #[cfg(not(target_os = "linux"))]
    let _ = text;
}

pub fn kind_is_magnet(k: Kind) -> bool {
    matches!(k, Kind::Magnet)
}

// ── the link the monitor just offered (GUI-119, tauri/clipboard.ts) ──

/// How long a copied link stays the one to start with (`RECENT_LINK_MS`).
pub const RECENT_LINK: std::time::Duration = std::time::Duration::from_secs(120);

thread_local! {
    static RECENT: std::cell::RefCell<Option<(String, std::time::Instant)>> = const { std::cell::RefCell::new(None) };
}

/// `rememberCandidate`'s rule: one direct link, and only then.
pub fn recent_of(c: &Candidate) -> Option<String> {
    match c.links.as_slice() {
        [one] if one.kind == Kind::Direct => Some(one.url.clone()),
        _ => None,
    }
}

/// `rememberCandidate`: what the monitor just offered, never the clipboard's text.
pub fn remember(c: &Candidate) {
    let r = recent_of(c).map(|u| (u, std::time::Instant::now()));
    RECENT.with(|x| *x.borrow_mut() = r);
}

/// `takeRecentLink`: the link to start with, once: taken, it is not offered again.
pub fn take_recent() -> Option<String> {
    RECENT.with(|x| x.borrow_mut().take()).filter(|(_, at)| at.elapsed() <= RECENT_LINK).map(|(u, _)| u)
}

#[cfg(test)]
mod tests {
    use super::*;
    use voltget_clipboard::Link;

    #[test]
    fn only_one_direct_link_is_remembered_and_it_is_taken_once() {
        let l = |url: &str, kind| Link { url: url.into(), kind };
        assert_eq!(recent_of(&Candidate { links: vec![l("https://a/x", Kind::Direct)] }), Some("https://a/x".into()));
        assert_eq!(recent_of(&Candidate { links: vec![l("magnet:?xt=1", Kind::Magnet)] }), None);
        assert_eq!(recent_of(&Candidate { links: vec![l("https://a/x", Kind::Direct), l("https://a/y", Kind::Direct)] }), None);
        remember(&Candidate { links: vec![l("https://a/x", Kind::Direct)] });
        assert_eq!(take_recent(), Some("https://a/x".into()));
        assert_eq!(take_recent(), None);
        remember(&Candidate { links: vec![l("https://a/x", Kind::Direct)] });
        remember(&Candidate { links: vec![l("magnet:?xt=1", Kind::Magnet)] });
        assert_eq!(take_recent(), None);
    }
}
