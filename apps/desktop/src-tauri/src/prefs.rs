// SPDX-License-Identifier: AGPL-3.0-only
//! Presentation preferences: theme, language, first-run state, list style.
//!
//! Only choices about how the window looks live here. Anything that changes
//! what a download does (limits, queues, proxy, folders) is owned by the Core
//! and set through its own commands, so there is one source of truth for it.
//!
//! The store is a flat JSON object with a fixed set of keys and value shapes.
//! A key the shell does not know, or a value of the wrong shape, is refused
//! rather than stored, so the file cannot grow into a second settings system.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value};
use tauri::State;

use crate::bridge::BridgeError;

/// The keys this store accepts, and what each may hold.
const KEYS: &[(&str, Shape)] = &[
    ("theme", Shape::OneOf(&["dark", "light", "green", "system"])),
    // `system` follows Windows on every launch; a locale code is the user's
    // explicit choice. Must match the frontend's `SUPPORTED_LOCALES`.
    ("language", Shape::OneOf(LANGUAGES)),
    // Desktop notifications: the master switch, and one per kind of event.
    // Absent means on. `notifyOnDone` predates the rest and keeps its name.
    ("notifications", Shape::Bool),
    ("notifyOnDone", Shape::Bool),
    ("notifyOnFail", Shape::Bool),
    ("notifyOnClipboard", Shape::Bool),
    ("notifyOnExtract", Shape::Bool),
    ("notifyOnExtractFail", Shape::Bool),
    ("notifyOnThreat", Shape::Bool),
    ("notifyOnScanFail", Shape::Bool),
    ("notifyOnUpdate", Shape::Bool),
    // Quiet hours: no desktop notification between two times of day, in
    // minutes after midnight. Absent means off.
    ("quietHours", Shape::Bool),
    ("quietFrom", Shape::Int(0, 1439)),
    ("quietTo", Shape::Int(0, 1439)),
    ("soundOnDone", Shape::Bool),
    // Desktop layout.
    ("sidebarCollapsed", Shape::Bool),
    ("showToolbar", Shape::Bool),
    ("showStatusBar", Shape::Bool),
    ("density", Shape::OneOf(&["normal", "compact"])),
    ("showInspector", Shape::Bool),
    // X hides to the notification area (default) or exits.
    ("closeAction", Shape::OneOf(&["tray", "exit"])),
    ("minimizeToTray", Shape::Bool),
    // Download lifecycle windows; see `lifecycle`. Absent means on.
    ("showProgressWindow", Shape::Bool),
    ("showCompletionWindow", Shape::Bool),
    ("completionClose", Shape::OneOf(&["stay", "auto"])),
    (
        "completionCloseSeconds",
        Shape::Int(COMPLETION_CLOSE_SECONDS.0, COMPLETION_CLOSE_SECONDS.1),
    ),
    // Watching the clipboard for download links. Absent means on; see
    // `clipboard::DEFAULT_ENABLED` for why that is defensible.
    ("clipboardMonitor", Shape::Bool),
    // Copies never offered: domains and hosts, extensions, link patterns.
    // Bounded, so the lists can never push the file past its size cap.
    ("clipboardExcludeHosts", Shape::StringList(64, 128)),
    ("clipboardExcludeExtensions", Shape::StringList(64, 128)),
    ("clipboardExcludePatterns", Shape::StringList(64, 128)),
    // Sites whose browser downloads start without the Add window (GUI-019):
    // https hosts the user chose, revocable in Options › Browser.
    ("quickDownloadSites", Shape::StringList(64, 128)),
    // Whether the close button has already explained where the window went.
    ("closeToTrayNoticeShown", Shape::Bool),
    // A sign-in launch starts in the tray. Absent means on. Whether VoltGet
    // starts at sign-in at all is not stored here: it is the registry value
    // itself (see `autostart`).
    ("startMinimized", Shape::Bool),
    // Keep the PC from sleeping while downloads run (absent: on), and wake it
    // for a scheduled Start or Resume (absent: off); see `automation`.
    ("keepAwake", Shape::Bool),
    ("wakeForSchedule", Shape::Bool),
    // How much the UI shows (B14): the same product underneath; switching
    // never changes a download or a setting. Absent means advanced.
    ("detailLevel", Shape::OneOf(&["simple", "advanced", "expert"])),
    // Browsers the user removed from Browser Integration: VoltGet does not
    // set them up again by itself (see `browser::provision_on_start`).
    ("browsersRemoved", Shape::StringList(8, 16)),
    // The first-launch browser card: "Remind me later" until then (Unix
    // seconds). Absent: shown whenever a browser is not connected.
    ("browserCardSnoozedUntil", Shape::Int(0, 4_102_444_800)),
];

/// How long a completion window may stay before closing itself, when set to:
/// long enough to read and reach a button, short enough to still be "auto".
pub const COMPLETION_CLOSE_SECONDS: (i64, i64) = (3, 60);

/// `system` plus every application locale.
pub const LANGUAGES: &[&str] = &[
    "system", "en", "ar-EG", "ar", "fr", "de", "es", "pt-BR", "it", "tr", "ru", "uk", "pl", "nl", "cs", "ro",
    "el", "fa", "hi", "id", "vi", "th", "ja", "ko", "zh-CN", "zh-TW",
];

/// Sent to every window after a change, with the whole store, so a language
/// or theme change applies everywhere at once.
pub const EV_PREFS: &str = "voltget://ui_prefs_changed";

#[derive(Clone, Copy)]
enum Shape {
    Bool,
    OneOf(&'static [&'static str]),
    /// A whole number within the bounds, inclusive.
    Int(i64, i64),
    /// At most this many strings, each at most this many bytes, no control
    /// characters.
    StringList(usize, usize),
}

impl Shape {
    fn accepts(self, v: &Value) -> bool {
        match self {
            Shape::Bool => v.is_boolean(),
            Shape::OneOf(allowed) => v.as_str().is_some_and(|s| allowed.contains(&s)),
            Shape::Int(lo, hi) => v.as_i64().is_some_and(|n| (lo..=hi).contains(&n)),
            Shape::StringList(items, len) => v.as_array().is_some_and(|a| {
                a.len() <= items
                    && a.iter().all(|x| x.as_str().is_some_and(|s| s.len() <= len && !s.chars().any(char::is_control)))
            }),
        }
    }
}

pub struct Prefs {
    path: PathBuf,
    values: Mutex<Map<String, Value>>,
}

impl Prefs {
    /// Load from `dir`. A missing, unreadable or malformed file starts empty,
    /// and any stored key or value that is no longer valid is dropped.
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("ui-preferences.json");
        let values = std::fs::read(&path)
            .ok()
            // Big enough for three full exclusion lists beside everything else.
            .filter(|b| b.len() <= 64 * 1024)
            .and_then(|b| serde_json::from_slice::<Map<String, Value>>(&b).ok())
            .map(|m| m.into_iter().filter(|(k, v)| valid(k, v)).collect())
            .unwrap_or_default();
        Self {
            path,
            values: Mutex::new(values),
        }
    }

    pub fn get(&self) -> Map<String, Value> {
        self.values.lock().unwrap().clone()
    }

    /// The UI settings a restored backup carried (`ui-restored.json`, left
    /// by the Core when it applied the restore): every one this build still
    /// knows and accepts is taken, the rest dropped, and the file removed.
    pub fn apply_restored(&self, file: &Path) {
        let Ok(bytes) = std::fs::read(file) else { return };
        let _ = std::fs::remove_file(file);
        let Some(map) = (bytes.len() <= 64 * 1024).then(|| serde_json::from_slice::<Map<String, Value>>(&bytes).ok()).flatten() else {
            return;
        };
        let patch: Map<String, Value> = map.into_iter().filter(|(k, v)| valid(k, v)).collect();
        if !patch.is_empty() {
            let _ = self.set(patch);
        }
    }

    /// Apply `patch` as a whole: if any entry is invalid nothing changes.
    pub fn set(&self, patch: Map<String, Value>) -> Result<Map<String, Value>, BridgeError> {
        if let Some((k, _)) = patch.iter().find(|(k, v)| !valid(k, v)) {
            return Err(BridgeError {
                kind: "invalid_request",
                message: format!("not a preference this window can store: {}", truncate(k)),
            });
        }
        let mut values = self.values.lock().unwrap();
        let mut next = values.clone();
        next.extend(patch);
        let json = serde_json::to_vec_pretty(&next).expect("a map of strings, numbers and booleans serialises");
        write_atomically(&self.path, &json).map_err(|e| BridgeError {
            kind: "store",
            message: format!("could not save preferences: {e}"),
        })?;
        *values = next;
        Ok(values.clone())
    }
}

fn valid(key: &str, value: &Value) -> bool {
    KEYS.iter().any(|(k, shape)| *k == key && shape.accepts(value))
}

fn truncate(s: &str) -> String {
    s.chars().take(40).filter(|c| !c.is_control()).collect()
}

fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

pub struct AppPrefs(pub Prefs);

#[tauri::command]
pub fn ui_prefs_get(state: State<'_, AppPrefs>) -> Map<String, Value> {
    state.0.get()
}

#[tauri::command]
pub fn ui_prefs_set<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppPrefs>,
    patch: Map<String, Value>,
) -> Result<Map<String, Value>, BridgeError> {
    use tauri::Emitter;
    let patch_has_theme = patch.contains_key("theme");
    let values = state.0.set(patch)?;
    // The monitor follows the setting from here, so the two cannot drift:
    // there is no other way to turn it on or off.
    crate::clipboard::apply(&app, &values);
    // Every open window's title bar follows a theme change at once.
    if patch_has_theme {
        crate::theme::apply_all(&app, crate::theme::from_prefs(&values));
    }
    let _ = app.emit(EV_PREFS, &values);
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A preferences directory the test owns; it goes when the test ends,
    /// whether it passed or panicked. Bind it — a temporary would be
    /// removed before the `Prefs` under test had written anything.
    struct Scratch(PathBuf);

    impl std::ops::Deref for Scratch {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for Scratch {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir(tag: &str) -> Scratch {
        let d = std::env::temp_dir().join(format!("voltget-prefs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Scratch(d)
    }

    #[test]
    fn known_keys_persist_and_everything_else_is_refused_as_a_whole() {
        let d = dir("persist");
        let p = Prefs::load(&d);
        p.set(json!({ "theme": "light", "sidebarCollapsed": true }).as_object().unwrap().clone()).unwrap();
        for bad in [
            json!({ "theme": "neon" }),
            json!({ "downloadDir": "C:\\" }),
            json!({ "language": "en", "proxy": "http://x" }),
            json!({ "sidebarCollapsed": "yes" }),
        ] {
            assert!(p.set(bad.as_object().unwrap().clone()).is_err(), "{bad}");
        }
        let reloaded = Prefs::load(&d).get();
        assert_eq!(Value::Object(reloaded), json!({ "theme": "light", "sidebarCollapsed": true }));
    }

    #[test]
    fn clipboard_exclusion_lists_are_kept_and_bounded() {
        let d = dir("exclusions");
        let p = Prefs::load(&d);
        let full: Vec<String> = (0..64).map(|i| format!("{}.example", "h".repeat(100 + i % 10))).collect();
        p.set(json!({ "clipboardExcludeHosts": full, "clipboardExcludeExtensions": ["html", "exe"], "clipboardExcludePatterns": ["*/login*"] }).as_object().unwrap().clone())
            .unwrap();
        for bad in [
            json!({ "clipboardExcludeHosts": (0..65).map(|i| format!("h{i}.test")).collect::<Vec<_>>() }),
            json!({ "clipboardExcludePatterns": ["x".repeat(129)] }),
            json!({ "clipboardExcludeExtensions": ["ok", 7] }),
            json!({ "clipboardExcludeHosts": ["line\nbreak"] }),
        ] {
            assert!(p.set(bad.as_object().unwrap().clone()).is_err(), "{bad}");
        }
        // Three full lists still load back: the file stays under its cap.
        let reloaded = Prefs::load(&d).get();
        assert_eq!(reloaded["clipboardExcludeHosts"].as_array().unwrap().len(), 64);
        assert_eq!(reloaded["clipboardExcludePatterns"], json!(["*/login*"]));
    }

    /// GUI-077: the bound is bytes (UTF-8), as the Options window counts it:
    /// 70 Cyrillic letters are 140 bytes and refused, 64 are 128 and kept.
    #[test]
    fn exclusion_entries_are_bounded_in_bytes_like_the_window_counts() {
        let d = dir("exclusions-bytes");
        let p = Prefs::load(&d);
        let seventy = "ж".repeat(70);
        let sixty_four = "ж".repeat(64);
        assert_eq!((seventy.len(), sixty_four.len()), (140, 128));
        for list in ["clipboardExcludeHosts", "clipboardExcludeExtensions", "clipboardExcludePatterns"] {
            assert!(p.set(json!({ list: [seventy.clone()] }).as_object().unwrap().clone()).is_err(), "{list}: 140 bytes kept");
            p.set(json!({ list: [sixty_four.clone()] }).as_object().unwrap().clone()).unwrap();
        }
        let reloaded = Prefs::load(&d).get();
        assert_eq!(reloaded["clipboardExcludePatterns"], json!([sixty_four]));
    }

    #[test]
    fn the_completion_close_delay_is_bounded() {
        let d = dir("seconds");
        let p = Prefs::load(&d);
        p.set(json!({ "completionClose": "auto", "completionCloseSeconds": 5 }).as_object().unwrap().clone()).unwrap();
        // No instant close, no hour-long "auto", no fractions or strings.
        for bad in [0, 1, 2, 61, 3600, -5] {
            assert!(p.set(json!({ "completionCloseSeconds": bad }).as_object().unwrap().clone()).is_err(), "{bad}");
        }
        for bad in [json!(4.5), json!("5"), json!(null)] {
            assert!(p.set(json!({ "completionCloseSeconds": bad }).as_object().unwrap().clone()).is_err());
        }
        assert!(p.set(json!({ "completionClose": "never" }).as_object().unwrap().clone()).is_err());
        assert!(p.set(json!({ "completionCloseSeconds": 3 }).as_object().unwrap().clone()).is_ok());
        // Quiet hours are times of day, in minutes.
        assert!(p.set(json!({ "quietHours": true, "quietFrom": 1320, "quietTo": 420 }).as_object().unwrap().clone()).is_ok());
        for bad in [json!(-1), json!(1440), json!("22:00"), json!(1.5)] {
            assert!(p.set(json!({ "quietFrom": bad }).as_object().unwrap().clone()).is_err(), "{bad}");
        }
        assert!(p.set(json!({ "completionCloseSeconds": 60 }).as_object().unwrap().clone()).is_ok());
        assert_eq!(Prefs::load(&d).get()["completionCloseSeconds"], json!(60));
    }

    #[test]
    fn a_tampered_file_keeps_only_valid_entries() {
        let d = dir("tampered");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("ui-preferences.json"),
            br#"{"theme":"dark","language":"xx","virusTotalKey":"secret","onboarded":1}"#,
        )
        .unwrap();
        assert_eq!(Value::Object(Prefs::load(&d).get()), json!({ "theme": "dark" }));
        std::fs::write(d.join("ui-preferences.json"), b"not json").unwrap();
        assert!(Prefs::load(&d).get().is_empty());
    }
}
