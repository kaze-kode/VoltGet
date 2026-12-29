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
use tauri::{AppHandle, Emitter, Manager, Runtime, State};
use voltget_clipboard::{Candidate, Kind, Monitor, Policy};

use crate::bridge::BridgeError;
use crate::prefs::AppPrefs;

/// Emitted when copied text held links. Carries the links and nothing else.
pub const EV_CANDIDATE: &str = "voltget://clipboard_candidate";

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

pub struct AppClipboard(pub Mutex<Monitor>);

/// Whether the stored preferences say to watch.
fn wanted(values: &Map<String, Value>) -> bool {
    values.get(KEY).and_then(Value::as_bool).unwrap_or(DEFAULT_ENABLED)
}

/// Build the monitor and start it if the stored preference says so.
pub fn install<R: Runtime>(app: &AppHandle<R>) {
    let handle = app.clone();
    let monitor = Monitor::new(
        policy_from(&app.state::<AppPrefs>().0.get()),
        std::sync::Arc::new(move |c: Candidate| {
            if let Err(e) = handle.emit(EV_CANDIDATE, &c) {
                tracing::debug!(error = %e, "could not deliver a clipboard candidate");
            }
        }),
    );
    app.manage(AppClipboard(Mutex::new(monitor)));
    let values = app.state::<AppPrefs>().0.get();
    apply(app, &values);
}

/// Follow the stored preference: watching, or not.
///
/// Called at startup and again whenever preferences change, so the setting
/// and the listener cannot drift apart. Turning it off unregisters and joins
/// the listener thread before returning, and turning it back on registers a
/// new one: there is no dormant-but-listening state in between.
pub fn apply<R: Runtime>(app: &AppHandle<R>, values: &Map<String, Value>) {
    let Some(state) = app.try_state::<AppClipboard>() else { return };
    let Ok(mut monitor) = state.0.lock() else { return };

    // Exclusions apply to the next copy, whether or not watching changes.
    monitor.set_policy(policy_from(values));
    let want = wanted(values);
    if want == monitor.enabled() {
        return;
    }
    if let Err(e) = monitor.set_enabled(want) {
        // A listener that will not register is not a reason to fail a
        // launch, or to fail saving an unrelated preference. Downloads work
        // exactly as before; this one feature does not.
        tracing::warn!(error = %e, "the clipboard monitor could not be started");
    }
}

/// Stop watching, before the process ends.
///
/// Leaving this to the drop of managed state would be a guess: an exit can
/// tear a process down without unwinding, and one that leaves a registered
/// listener behind leaves Windows posting to a window nobody owns any more.
/// Unregistering explicitly costs one call and removes the question.
pub fn shutdown<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<AppClipboard>() else { return };
    let Ok(mut monitor) = state.0.lock() else { return };
    let _ = monitor.set_enabled(false);
}

/// The one direct link the clipboard holds right now, under the user's
/// exclusions, for Add Download opened by hand (W2): read once, on that
/// request only, never started, and never over a link the opener supplied.
/// Several links, a magnet, a copy marked private or no link: `None`.
#[tauri::command]
pub fn clipboard_link_now(state: State<'_, AppClipboard>) -> Option<String> {
    let monitor = state.0.lock().ok()?;
    let candidate = monitor.scan_now()?;
    candidate.only().filter(|l| l.kind == Kind::Direct).map(|l| l.url.clone())
}

/// Tell the monitor that VoltGet itself is about to put `text` on the
/// clipboard, so the notification that causes is not offered back as a
/// download. Only a hash of it is kept, and only for a few seconds.
///
/// Every VoltGet clipboard write goes through one renderer helper
/// (`tauri/clipboard.ts`), which calls this first. "Copy URL" on a selected
/// download writes exactly the URL that download came from; without this,
/// using it offers to download it again.
#[tauri::command]
pub fn clipboard_self_copy(state: State<'_, AppClipboard>, text: String) -> Result<(), BridgeError> {
    if let Ok(monitor) = state.0.lock() {
        monitor.note_own_copy(&text);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusions_come_from_the_stored_lists_trimmed_and_bounded() {
        let mut m = Map::new();
        m.insert(EXCLUDE_HOSTS.into(), serde_json::json!(["  example.com ", "", "=files.test", ".ads.test"]));
        m.insert(EXCLUDE_EXTENSIONS.into(), serde_json::json!([".html", "exe"]));
        m.insert(EXCLUDE_PATTERNS.into(), serde_json::json!((0..100).map(|i| format!("*/p{i}/*")).collect::<Vec<_>>()));
        let p = policy_from(&m);
        assert_eq!(p.excluded_hosts, vec!["example.com", "=files.test", "ads.test"]);
        assert_eq!(p.excluded_extensions, vec!["html", "exe"]);
        assert_eq!(p.excluded_patterns.len(), 64, "capped");
        // Nothing stored: no exclusions, the defaults otherwise.
        let p = policy_from(&Map::new());
        assert!(p.excluded_hosts.is_empty() && p.excluded_patterns.is_empty());
        assert_eq!(p.max_links, Policy::default().max_links);
    }

    fn stored(on: bool) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(KEY.to_string(), Value::Bool(on));
        m
    }

    /// What an absent key means, and what a stored one means.
    ///
    /// The default being on is only defensible while the prompt is a toast
    /// that takes no focus. If that ever becomes a window, this decision has
    /// to change with it: they are the same decision.
    #[test]
    fn an_absent_setting_takes_the_default_and_a_stored_one_wins() {
        assert_eq!(wanted(&Map::new()), DEFAULT_ENABLED, "an absent key is the default");
        assert!(!wanted(&stored(false)), "and off stays off");
        assert!(wanted(&stored(true)));
    }

    /// A value of the wrong type is not a reason to behave unpredictably.
    /// `prefs` rejects it on the way in; this is the second half of that.
    #[test]
    fn a_setting_of_the_wrong_shape_reads_as_the_default() {
        let mut m = Map::new();
        m.insert(KEY.to_string(), Value::String("yes".into()));
        assert_eq!(wanted(&m), DEFAULT_ENABLED);
    }

    /// The monitor the shell builds starts unregistered, whatever the
    /// setting says: `apply` is the only thing that starts it, so a failure
    /// to call it shows up as "not watching" rather than as a listener
    /// nothing is tracking.
    #[test]
    fn a_monitor_watches_nothing_until_the_setting_is_applied() {
        let m = Monitor::new(Policy::default(), std::sync::Arc::new(|_| {}));
        assert!(!m.enabled());
    }
}
